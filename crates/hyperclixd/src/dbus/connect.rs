//! D-Bus discovery, connection, and link-upgrade handlers.

use crate::{
    account::{dbus_err, prepare_optional_upgrader, resolve_device_name},
    state::{ConnectGuard, ConnectOrigin, HyperClixDaemon, wait_cancelled},
};
use hyperclix_core::{
    Account, ConnectOptions, DeviceProfile, LinkKind, Session,
    discovery::{self, DeviceEndpoint},
    proximity::{NearbyOptions, NearbyScanner, UpgradeClient, UpgradeTarget},
};
use hyperclix_ipc::{BleDeviceDto, InterfaceDto};
use std::{net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::sync::watch;
use zbus::fdo;

impl HyperClixDaemon {
    pub(super) async fn handle_list_interfaces(&self) -> fdo::Result<String> {
        let ifaces: Vec<InterfaceDto> = discovery::interfaces()
            .map_err(dbus_err)?
            .into_iter()
            .map(|i| InterfaceDto {
                name: i.name,
                address: i.address,
            })
            .collect();
        serde_json::to_string(&ifaces).map_err(dbus_err)
    }

    pub(super) async fn handle_list_wifi_interfaces(&self) -> fdo::Result<Vec<String>> {
        Ok(discovery::wireless_interfaces())
    }

    pub(super) async fn handle_scan_ble(&self, timeout_secs: u64) -> fdo::Result<String> {
        let account = self
            .state
            .lock()
            .await
            .account
            .clone()
            .ok_or_else(|| fdo::Error::Failed("local account identity not loaded".into()))?;
        let mut opts = NearbyOptions::default();
        if timeout_secs > 0 {
            opts.duration = Duration::from_secs(timeout_secs.clamp(2, 30));
        }
        let mut scanner = NearbyScanner::start(&account, opts)
            .await
            .map_err(dbus_err)?;
        let result = scanner.wait().await;
        let cached = scanner.cached_devices();
        let closed = scanner.close().await;
        let mut devices = result.map_err(dbus_err)?;
        closed.map_err(dbus_err)?;
        if !devices
            .iter()
            .any(|d| d.advertisement.same_account == Some(true))
        {
            for d in cached
                .into_iter()
                .filter(|d| d.advertisement.same_account == Some(true))
            {
                if !devices.iter().any(|e| e.path == d.path) {
                    devices.push(d);
                }
            }
        }
        let mut cache = self.state.lock().await;
        cache.ble_cache.clear();
        let mut dtos = Vec::with_capacity(devices.len());
        for d in devices {
            dtos.push(BleDeviceDto {
                address: d.address.clone(),
                address_type: d.address_type.clone(),
                name: d.name.clone(),
                rssi: d.rssi,
                paired: d.paired,
                same_account: d.advertisement.same_account,
                device_type: d.advertisement.device_type,
                advertising_id: (d.advertisement.advertising_id != 0)
                    .then(|| format!("{:08x}", d.advertisement.advertising_id)),
            });
            cache.ble_cache.insert(d.address.clone(), d);
        }
        serde_json::to_string(&dtos).map_err(dbus_err)
    }

    pub(crate) async fn discover_lan_endpoints(
        local_ip: &str,
        dur: Duration,
    ) -> fdo::Result<Vec<DeviceEndpoint>> {
        let trimmed = local_ip.trim();
        if trimmed.is_empty() {
            return discovery::discover_all(dur).await.map_err(dbus_err);
        }
        let ip: Ipv4Addr = trimmed
            .parse()
            .map_err(|e| fdo::Error::InvalidArgs(format!("invalid local_ip: {e}")))?;
        let usable = discovery::interfaces()
            .map(|list| list.iter().any(|iface| iface.address == ip))
            .unwrap_or(true);
        if usable {
            discovery::discover(ip, dur).await.map_err(dbus_err)
        } else {
            tracing::warn!(
                "[hyperclixd] discover_lan ignoring stale/unusable local_ip={ip}; scanning all usable LAN interfaces"
            );
            discovery::discover_all(dur).await.map_err(dbus_err)
        }
    }

    pub(super) async fn handle_discover_lan(
        &self,
        local_ip: &str,
        timeout_secs: u64,
    ) -> fdo::Result<String> {
        let dur = Duration::from_secs(timeout_secs.clamp(1, 15));
        let devices = Self::discover_lan_endpoints(local_ip, dur).await?;
        serde_json::to_string(&devices).map_err(dbus_err)
    }

    pub(crate) async fn handle_connect_lan(
        &self,
        local_ip: &str,
        peer_ip: &str,
        port: u16,
        device_name: &str,
        wifi_iface: &str,
        origin: ConnectOrigin,
    ) -> fdo::Result<String> {
        let account = self.require_account().await?;
        let peer_ip: Ipv4Addr = peer_ip
            .trim()
            .parse()
            .map_err(|e| fdo::Error::InvalidArgs(format!("invalid peer_ip: {e}")))?;
        let (local_ip, name, wifi_iface) = self
            .resolve_connect_prefs(local_ip, device_name, wifi_iface)
            .await;
        let requested_local = parse_optional_ipv4(&local_ip, "local_ip")?;
        let local_ip = resolve_lan_local_ip(peer_ip, requested_local)?;
        let (guard, mut cancelled) = self.begin_connect(origin).await?;
        let upgrader = prepare_upgrader_cancellable(&account, &wifi_iface, &mut cancelled).await?;
        let options = connect_options(&name, upgrader.as_deref());
        let endpoint = DeviceEndpoint::new(local_ip, peer_ip, port);
        let session = Session::connect_cancellable(&account, &endpoint, options, cancelled.clone())
            .await
            .map_err(dbus_err)?;
        self.finalize_connect(session, name, &cancelled, guard, upgrader)
            .await
    }

    pub(super) async fn handle_connect_ble_to_lan(
        &self,
        ble_address: &str,
        local_ip: &str,
        device_name: &str,
        wifi_iface: &str,
    ) -> fdo::Result<String> {
        let account = self.require_account().await?;
        let (local_ip, name, wifi_iface) = self
            .resolve_connect_prefs(local_ip, device_name, wifi_iface)
            .await;
        let local_ip = parse_optional_ipv4(&local_ip, "local_ip")?.unwrap_or(Ipv4Addr::UNSPECIFIED);
        let (guard, mut cancelled) = self.begin_connect(ConnectOrigin::Manual).await?;
        let device = self
            .resolve_ble_device(&account, ble_address, &mut cancelled)
            .await?;
        let upgrader = prepare_upgrader_cancellable(&account, &wifi_iface, &mut cancelled).await?;
        let options = connect_options(&name, upgrader.as_deref());
        let session =
            Session::connect_ble_to_lan(&account, &device, local_ip, options, cancelled.clone())
                .await
                .map_err(dbus_err)?;
        self.finalize_connect(session, name, &cancelled, guard, upgrader)
            .await
    }

    pub(super) async fn handle_connect_ble_to_p2p(
        &self,
        ble_address: &str,
        device_name: &str,
        wifi_iface: &str,
    ) -> fdo::Result<String> {
        let account = self.require_account().await?;
        if account.profile() != DeviceProfile::Pc {
            return Err(fdo::Error::Failed(
                "OTHER_PC profile does not support Wi-Fi Direct; switch to a PC (4) account".into(),
            ));
        }
        let (_, name, wifi_iface) = self
            .resolve_connect_prefs("", device_name, wifi_iface)
            .await;
        let (guard, mut cancelled) = self.begin_connect(ConnectOrigin::Manual).await?;
        let device = self
            .resolve_ble_device(&account, ble_address, &mut cancelled)
            .await?;
        let upgrader = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => return Err(fdo::Error::Failed("connection cancelled".into())),
            res = UpgradeClient::new(&wifi_iface) => res.map_err(dbus_err)?,
        };
        let options = connect_options(&name, Some(&upgrader));
        let session =
            Session::connect_ble_cancellable(&account, &device, options, cancelled.clone())
                .await
                .map_err(dbus_err)?;
        if let Err(err) = upgrader
            .upgrade_to_cancellable(
                &session,
                UpgradeTarget::P2p,
                Duration::from_secs(30),
                cancelled.clone(),
            )
            .await
        {
            let _ = session.close().await;
            return Err(dbus_err(err));
        }
        self.finalize_connect(session, name, &cancelled, guard, None)
            .await
    }

    pub(crate) async fn handle_connect_ble_smart(
        &self,
        ble_address: &str,
        local_ip: &str,
        device_name: &str,
        wifi_iface: &str,
        origin: ConnectOrigin,
    ) -> fdo::Result<String> {
        let account = self.require_account().await?;
        let (local_ip, name, wifi_iface) = self
            .resolve_connect_prefs(local_ip, device_name, wifi_iface)
            .await;
        let preferred_local_ip = parse_optional_ipv4(&local_ip, "local_ip")?;
        let (guard, mut cancelled) = self.begin_connect(origin).await?;
        let device = self
            .resolve_ble_device(&account, ble_address, &mut cancelled)
            .await?;
        let effective_wifi_iface = resolve_effective_wifi_iface(&account, &wifi_iface);
        let upgrader =
            prepare_upgrader_cancellable(&account, &effective_wifi_iface, &mut cancelled).await?;
        let options = ConnectOptions {
            device_name: name.clone(),
            ..Default::default()
        };
        let session = Session::connect_ble_smart(
            &account,
            &device,
            preferred_local_ip,
            upgrader.as_deref().cloned(),
            options,
            cancelled.clone(),
        )
        .await
        .map_err(dbus_err)?;
        let inbound_upgrader = (session.link_kind() == Some(LinkKind::Lan))
            .then_some(upgrader)
            .flatten();
        self.finalize_connect(session, name, &cancelled, guard, inbound_upgrader)
            .await
    }

    pub(super) async fn handle_upgrade_to_p2p(&self, wifi_iface: &str) -> fdo::Result<String> {
        let (session, expected_session_id) = self.require_session_with_id().await?;
        if session.account().profile() != DeviceProfile::Pc {
            return Err(fdo::Error::Failed(
                "OTHER_PC profile does not support Wi-Fi Direct; switch to a PC (4) account".into(),
            ));
        }
        if session.link_kind() != Some(LinkKind::Lan) {
            return Err(fdo::Error::Failed("not currently on a LAN link".into()));
        }
        let (_, _, wifi_iface) = self.resolve_connect_prefs("", "", wifi_iface).await;
        let (guard, mut cancelled) = self.begin_connect(ConnectOrigin::Manual).await?;
        let upgrader = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => return Err(fdo::Error::Failed("connection cancelled".into())),
            res = UpgradeClient::new(&wifi_iface) => res.map_err(dbus_err)?,
        };
        upgrader
            .upgrade_to_cancellable(
                &session,
                UpgradeTarget::P2p,
                Duration::from_secs(30),
                cancelled,
            )
            .await
            .map_err(dbus_err)?;
        guard.finish().await;
        let should_restart_relay = {
            let st = self.state.lock().await;
            st.session_id == expected_session_id
                && st
                    .active
                    .as_ref()
                    .is_some_and(|a| a.relay.is_some() && a.screens.is_empty())
        };
        if should_restart_relay {
            tracing::info!(
                "[hyperclixd] restarting RelayMonitor after P2P upgrade to migrate CAST channel"
            );
            if let Err(err) = self.apply_relay_enabled(false).await {
                tracing::warn!(
                    "[hyperclixd] failed to stop RelayMonitor during P2P migration: {err:#}"
                );
            }
            if let Err(err) = self.apply_relay_enabled(true).await {
                tracing::warn!(
                    "[hyperclixd] failed to restart RelayMonitor after P2P upgrade: {err:#}"
                );
            }
        }
        let summary = self.build_session_summary().await;
        self.emit_session_state().await;
        serde_json::to_string(&summary).map_err(dbus_err)
    }

    async fn require_account(&self) -> fdo::Result<Account> {
        self.state
            .lock()
            .await
            .account
            .clone()
            .ok_or_else(|| fdo::Error::Failed("local account identity not loaded".into()))
    }

    async fn resolve_connect_prefs(
        &self,
        local_ip: &str,
        device_name: &str,
        wifi_iface: &str,
    ) -> (String, String, String) {
        let settings = self.state.lock().await.settings.clone();
        let effective_local_ip =
            fallback_trimmed(local_ip, &resolve_preferred_lan_ip(&settings));
        let effective_name =
            resolve_device_name(&fallback_trimmed(device_name, &settings.device_name));
        let effective_wifi = fallback_trimmed(wifi_iface, &settings.preferred_wifi_iface);
        (effective_local_ip, effective_name, effective_wifi)
    }

    async fn finalize_connect(
        &self,
        session: Session,
        name: String,
        cancelled: &watch::Receiver<bool>,
        guard: ConnectGuard,
        inbound_upgrader: Option<Arc<UpgradeClient>>,
    ) -> fdo::Result<String> {
        if *cancelled.borrow() {
            let _ = session.close().await;
            return Err(fdo::Error::Failed("connection cancelled".into()));
        }
        if let Some(u) = inbound_upgrader {
            u.spawn_inbound_handler(session.clone(), Duration::from_secs(30));
        }
        self.attach_session(session, name, Some(cancelled), Some(guard.seq()))
            .await
            .map_err(dbus_err)?;
        guard.finish().await;
        let (auto_relay, auto_clipboard, auto_calling) = {
            let st = self.state.lock().await;
            (
                st.settings.auto_enable_relay,
                st.settings.auto_enable_clipboard,
                st.settings.auto_enable_calling,
            )
        };
        if auto_relay && let Err(err) = self.apply_relay_enabled(true).await {
            tracing::warn!("[hyperclixd] auto-enable relay after connect failed: {err:#}");
        }
        if auto_clipboard && let Err(err) = self.apply_clipboard_enabled(true).await {
            tracing::warn!("[hyperclixd] auto-enable clipboard after connect failed: {err:#}");
        }
        if auto_calling && let Err(err) = self.apply_calling_enabled(true).await {
            tracing::warn!("[hyperclixd] auto-enable calling after connect failed: {err:#}");
        }
        let summary = self.build_session_summary().await;
        serde_json::to_string(&summary).map_err(dbus_err)
    }
}

fn fallback_trimmed(requested: &str, configured: &str) -> String {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        configured.trim().to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn parse_optional_ipv4(raw: &str, field: &str) -> fdo::Result<Option<Ipv4Addr>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse()
        .map(Some)
        .map_err(|e| fdo::Error::InvalidArgs(format!("invalid {field}: {e}")))
}

fn resolve_lan_local_ip(peer_ip: Ipv4Addr, requested: Option<Ipv4Addr>) -> fdo::Result<Ipv4Addr> {
    if let Some(matched) =
        discovery::find_local_ip_in_subnet(peer_ip, requested).map_err(dbus_err)?
    {
        return Ok(matched);
    }
    if let Some(req) = requested
        && discovery::interfaces()
            .map_err(dbus_err)?
            .iter()
            .any(|iface| iface.address == req)
    {
        return Ok(req);
    }
    Err(fdo::Error::Failed(format!(
        "host and phone {peer_ip} are not on the same LAN"
    )))
}

fn resolve_effective_wifi_iface(account: &Account, wifi_iface: &str) -> String {
    let trimmed = wifi_iface.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    if account.profile() == DeviceProfile::Pc {
        discovery::wireless_interfaces()
            .into_iter()
            .next()
            .unwrap_or_default()
    } else {
        String::new()
    }
}

async fn prepare_upgrader_cancellable(
    account: &Account,
    wifi_iface: &str,
    cancelled: &mut watch::Receiver<bool>,
) -> fdo::Result<Option<Arc<UpgradeClient>>> {
    tokio::select! {
        biased;
        _ = wait_cancelled(cancelled) => Err(fdo::Error::Failed("connection cancelled".into())),
        res = prepare_optional_upgrader(account, wifi_iface) => Ok(res),
    }
}

/// Resolve the live IPv4 of `preferred_lan_iface`, falling back to legacy `preferred_lan_ip`.
pub(crate) fn resolve_preferred_lan_ip(settings: &hyperclix_ipc::DaemonSettings) -> String {
    let iface_name = settings.preferred_lan_iface.trim();
    if !iface_name.is_empty()
        && let Ok(ifaces) = discovery::interfaces()
        && let Some(found) = ifaces.into_iter().find(|i| i.name == iface_name)
    {
        return found.address.to_string();
    }
    settings.preferred_lan_ip.trim().to_owned()
}

fn connect_options(name: &str, upgrader: Option<&UpgradeClient>) -> ConnectOptions {
    ConnectOptions {
        device_name: name.to_owned(),
        wifi_capabilities: upgrader.map(UpgradeClient::capabilities),
        p2p_device_address: upgrader.map(|u| u.address().to_owned()),
        ..Default::default()
    }
}
