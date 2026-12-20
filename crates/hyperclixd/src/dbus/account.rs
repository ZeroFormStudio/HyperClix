//! D-Bus account management and environment check handlers.

use super::dbus_err;
use crate::{clipboard::native::NativeMonitor, state::HyperClixDaemon};
use hyperclix_core::{
    Account, AccountRecord, AccountStore, DeviceProfile, QrLogin, ServiceRegion, discovery,
};
use hyperclix_ipc::{AccountSummary, EnvCheckDto, QrLoginInfo};
use zbus::fdo;

impl HyperClixDaemon {
    pub(super) async fn handle_list_accounts(&self) -> fdo::Result<String> {
        let store = AccountStore::default_store();
        let active_id = store.active_id().map_err(dbus_err)?;
        let records = store.list().map_err(dbus_err)?;
        let summaries: Vec<AccountSummary> = records
            .iter()
            .map(|r| record_summary(&store, r, active_id.as_deref()))
            .collect();
        serde_json::to_string(&summaries).map_err(dbus_err)
    }

    pub(super) async fn handle_account_info(&self) -> fdo::Result<String> {
        let st = self.state.lock().await;
        let summary = st.account.as_ref().map(|a| account_summary(a, true));
        serde_json::to_string(&summary).map_err(dbus_err)
    }

    async fn activate_account(&self, account: Account) {
        let new_key = account.account_key();
        let switching = {
            let st = self.state.lock().await;
            st.account
                .as_ref()
                .is_some_and(|cur| cur.account_key() != new_key)
        };
        if switching {
            self.cancel_connect_attempt("").await;
            self.teardown_all_sessions().await;
        }
        self.state.lock().await.account = Some(account);
    }

    pub(super) async fn handle_load_account(&self, selector: &str) -> fdo::Result<String> {
        self.stop_startup_reconnect().await;
        let store = AccountStore::default_store();
        let id = resolve_account_id(&store, selector)?;
        let (_record, account) = store.load(&id).await.map_err(dbus_err)?;
        let summary = account_summary(&account, true);
        self.activate_account(account).await;
        serde_json::to_string(&summary).map_err(dbus_err)
    }

    pub(super) async fn handle_register_account(&self, selector: &str) -> fdo::Result<String> {
        self.stop_startup_reconnect().await;
        let store = AccountStore::default_store();
        let id = resolve_account_id(&store, selector)?;
        let (_record, account) = store.register_existing(&id).await.map_err(dbus_err)?;
        let summary = account_summary(&account, true);
        self.activate_account(account).await;
        serde_json::to_string(&summary).map_err(dbus_err)
    }

    pub(super) async fn handle_remove_account(&self, id: &str) -> fdo::Result<()> {
        self.stop_startup_reconnect().await;
        {
            let st = self.state.lock().await;
            if st.sessions.values().any(|s| s.account_id == id) {
                return Err(fdo::Error::Failed(
                    "disconnect active devices on this account before removing it".into(),
                ));
            }
        }
        let store = AccountStore::default_store();
        store.remove(id).map_err(dbus_err)?;
        let mut st = self.state.lock().await;
        if st.account.as_ref().is_some_and(|a| a.account_key() == id) {
            st.account = None;
        }
        Ok(())
    }

    pub(super) async fn handle_begin_qr_login(
        &self,
        profile: &str,
        region: &str,
        locale: &str,
    ) -> fdo::Result<String> {
        let profile = parse_profile(profile)?;
        let region = parse_region(region)?;
        let store = AccountStore::default_store();
        let staging = store.new_staging_dir().map_err(dbus_err)?;
        let (my_gen, prev_staging) = {
            let mut st = self.state.lock().await;
            st.login_gen = st.login_gen.wrapping_add(1);
            let my_gen = st.login_gen;
            if let Some(prev) = st.login_task.take() {
                prev.abort();
            }
            (my_gen, st.login_staging.take())
        };
        if let Some(dir) = prev_staging {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
        let login = match QrLogin::begin(&staging, "miconnect", region, locale).await {
            Ok(login) => login,
            Err(err) => {
                let _ = tokio::fs::remove_dir_all(&staging).await;
                return Err(dbus_err(err));
            }
        };
        let info = QrLoginInfo {
            image_path: login.image_path.display().to_string(),
            expires_in_secs: login.expires_in.as_secs(),
        };
        let info_json = match serde_json::to_string(&info) {
            Ok(json) => json,
            Err(err) => {
                let _ = tokio::fs::remove_dir_all(&staging).await;
                return Err(dbus_err(err));
            }
        };
        let superseded_staging = {
            let mut st = self.state.lock().await;
            if st.login_gen != my_gen {
                Some(staging)
            } else {
                let daemon = self.clone();
                let staging_for_task = staging.clone();
                let task = tokio::spawn(async move {
                    let (ok, message) = match login.wait().await {
                        Ok(creds) => match store
                            .complete_login(&staging_for_task, &creds, profile)
                            .await
                        {
                            Ok((record, account)) => {
                                if daemon.state.lock().await.login_gen == my_gen {
                                    daemon.activate_account(account).await;
                                }
                                (true, record.display_name())
                            }
                            Err(err) => (
                                false,
                                format!(
                                    "authorization saved, but certificate issuance failed: {err:#}"
                                ),
                            ),
                        },
                        Err(err) => {
                            let _ = tokio::fs::remove_dir_all(&staging_for_task).await;
                            (false, format!("{err:#}"))
                        }
                    };
                    let is_current = {
                        let mut st = daemon.state.lock().await;
                        if st.login_gen == my_gen {
                            st.login_task = None;
                            st.login_staging = None;
                            true
                        } else {
                            false
                        }
                    };
                    if is_current && let Some(em) = daemon.emitter() {
                        let _ = HyperClixDaemon::login_finished(&em, ok, &message).await;
                    }
                });
                st.login_task = Some(task.abort_handle());
                st.login_staging = Some(staging);
                None
            }
        };
        if let Some(dir) = superseded_staging {
            let _ = tokio::fs::remove_dir_all(dir).await;
            return Err(fdo::Error::Failed(
                "login request superseded or cancelled".into(),
            ));
        }
        Ok(info_json)
    }

    pub(super) async fn handle_cancel_qr_login(&self) -> fdo::Result<()> {
        self.cleanup_login().await;
        Ok(())
    }

    pub(super) async fn handle_check_environment(&self) -> fdo::Result<String> {
        let wifi_interfaces = discovery::wireless_interfaces();
        let probe_ifaces = wifi_interfaces.clone();
        let wifi_conc = tokio::task::spawn_blocking(move || {
            hyperclix_core::probe_wifi_concurrency(&probe_ifaces)
        })
        .await
        .unwrap_or_else(|_| hyperclix_core::WifiConcurrencyInfo {
            max_managed_concurrent: 1,
            max_channels: 1,
            supports_concurrent_p2p: false,
            detail: "unable to probe Wi-Fi concurrency; OTHER_PC (21) recommended".into(),
        });
        let system_bus = zbus::Connection::system().await;
        let (bluetooth_ok, bluetooth_detail) = match &system_bus {
            Ok(sys) => {
                match zbus::Proxy::new(sys, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager")
                    .await
                {
                    Ok(proxy) => match proxy.call_method("GetManagedObjects", &()).await {
                        Ok(_) => (true, String::new()),
                        Err(err) => (false, format!("BlueZ not responding: {err}")),
                    },
                    Err(err) => (false, format!("unable to reach BlueZ: {err}")),
                }
            }
            Err(err) => (false, format!("unable to connect to System D-Bus: {err}")),
        };

        let (wifi_concurrent_p2p_ok, p2p_available, wifi_concurrency_detail) =
            resolve_p2p_env_status(
                wifi_conc.supports_concurrent_p2p,
                wifi_conc.detail,
                system_bus.as_ref().ok(),
            )
            .await;

        let (wayland_clipboard_ok, raw_clipboard_detail) =
            tokio::task::spawn_blocking(NativeMonitor::probe_available)
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
                .map_or_else(|err| (false, format!("{err:#}")), |detail| (true, detail));
        let wayland_clipboard_detail =
            annotate_clipboard_env_detail(wayland_clipboard_ok, raw_clipboard_detail);

        let dto = EnvCheckDto {
            daemon_ok: true,
            bluetooth_ok,
            bluetooth_detail,
            wifi_interfaces,
            max_managed_concurrent: wifi_conc.max_managed_concurrent,
            wifi_concurrent_p2p_ok,
            wifi_concurrency_detail,
            p2p_available,
            wayland_clipboard_ok,
            wayland_clipboard_detail,
        };
        serde_json::to_string(&dto).map_err(dbus_err)
    }
}

fn parse_profile(raw: &str) -> fdo::Result<DeviceProfile> {
    DeviceProfile::parse_slug(raw).ok_or_else(|| {
        fdo::Error::InvalidArgs(format!(
            "unknown profile `{raw}` (expected `pc` or `other-pc`)"
        ))
    })
}

fn parse_region(raw: &str) -> fdo::Result<ServiceRegion> {
    ServiceRegion::parse_slug(raw).ok_or_else(|| {
        fdo::Error::InvalidArgs(format!(
            "unknown region `{raw}` (expected one of `cn`, `sg`, `de`, `ru`, `i2`, `us`)"
        ))
    })
}

fn account_summary(account: &Account, active: bool) -> AccountSummary {
    let profile = account.profile();
    AccountSummary {
        id: account.account_key(),
        user_id: account.uid.clone(),
        device_type: account.device_type,
        profile: profile.slug().into(),
        region: account.region.slug().into(),
        label: String::new(),
        active,
        directory: account.directory.display().to_string(),
    }
}

fn record_summary(
    store: &AccountStore,
    record: &AccountRecord,
    active_id: Option<&str>,
) -> AccountSummary {
    AccountSummary {
        id: record.id.clone(),
        user_id: record.user_id.clone(),
        device_type: record.profile.device_type(),
        profile: record.profile.slug().into(),
        region: record.region.slug().into(),
        label: record.label.clone(),
        active: active_id == Some(record.id.as_str()),
        directory: store
            .account_dir(&record.id)
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
    }
}

fn resolve_account_id(store: &AccountStore, selector: &str) -> fdo::Result<String> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return store.active_id().map_err(dbus_err)?.ok_or_else(|| {
            fdo::Error::Failed("no saved account; please sign in via QR first".into())
        });
    }
    if store.get(trimmed).map_err(dbus_err)?.is_some() {
        return Ok(trimmed.to_owned());
    }
    if let Some(profile) = DeviceProfile::parse_slug(trimmed) {
        let accounts = store.list().map_err(dbus_err)?;
        if let Some(record) = accounts.into_iter().find(|r| r.profile == profile) {
            return Ok(record.id);
        }
    }
    Err(fdo::Error::Failed(format!(
        "account record not found: {trimmed}"
    )))
}

async fn resolve_p2p_env_status(
    hw_concurrent_ok: bool,
    hw_detail: String,
    system_bus: Option<&zbus::Connection>,
) -> (bool, bool, String) {
    #[cfg(feature = "flatpak")]
    if hyperclix_ipc::flatpak::is_sandboxed() {
        let host_p2pd_ok = match system_bus {
            Some(sys) => probe_host_p2p_service(sys).await,
            None => false,
        };
        if !host_p2pd_ok {
            return (
                false,
                false,
                "Flatpak sandbox: host hyperclix-p2pd service unavailable; LAN mode (OTHER_PC) recommended"
                    .into(),
            );
        }
    }
    #[cfg(not(feature = "flatpak"))]
    let _ = system_bus;
    (hw_concurrent_ok, hw_concurrent_ok, hw_detail)
}

fn annotate_clipboard_env_detail(ok: bool, detail: String) -> String {
    #[cfg(feature = "flatpak")]
    if !ok
        && hyperclix_ipc::flatpak::is_sandboxed()
        && std::env::var_os("WAYLAND_DISPLAY").is_some()
    {
        return format!(
            "{detail} (Flatpak Wayland security-context restricts background clipboard sync)"
        );
    }
    let _ = ok;
    detail
}

#[cfg(feature = "flatpak")]
async fn probe_host_p2p_service(sys: &zbus::Connection) -> bool {
    let Ok(proxy) = zbus::Proxy::new(
        sys,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await
    else {
        return false;
    };
    if proxy
        .call::<_, _, bool>("NameHasOwner", &(hyperclix_ipc::P2P_BUS_NAME,))
        .await
        .unwrap_or(false)
    {
        return true;
    }
    proxy
        .call::<_, _, Vec<String>>("ListActivatableNames", &())
        .await
        .is_ok_and(|names| names.iter().any(|n| n == hyperclix_ipc::P2P_BUS_NAME))
}
