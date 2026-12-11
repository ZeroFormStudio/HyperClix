//! Account & device-name helper utilities for `hyperclixd`.
use hyperclix_core::{
    Account, AccountRecord, AccountStore, DEFAULT_DEVICE_NAME, DeviceProfile, ServiceRegion,
    proximity::UpgradeClient,
};
use hyperclix_ipc::AccountSummary;
use std::sync::Arc;
use zbus::fdo;

pub(crate) fn dbus_err(err: impl std::fmt::Display) -> fdo::Error {
    fdo::Error::Failed(format!("{err:#}"))
}

pub(crate) fn parse_profile(raw: &str) -> fdo::Result<DeviceProfile> {
    DeviceProfile::parse_slug(raw).ok_or_else(|| {
        fdo::Error::InvalidArgs(format!(
            "unknown profile `{raw}` (expected `pc` or `other-pc`)"
        ))
    })
}

pub(crate) fn parse_region(raw: &str) -> fdo::Result<ServiceRegion> {
    ServiceRegion::parse_slug(raw).ok_or_else(|| {
        fdo::Error::InvalidArgs(format!(
            "unknown region `{raw}` (expected one of `cn`, `sg`, `de`, `ru`, `i2`, `us`)"
        ))
    })
}

pub(crate) fn account_summary(account: &Account, active: bool) -> AccountSummary {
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

pub(crate) fn record_summary(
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

pub(crate) fn resolve_account_id(store: &AccountStore, selector: &str) -> fdo::Result<String> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return store
            .active_id()
            .map_err(dbus_err)?
            .ok_or_else(|| fdo::Error::Failed("no saved account; please sign in via QR first".into()));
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
    Err(fdo::Error::Failed(format!("account record not found: {trimmed}")))
}

pub(crate) fn resolve_device_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        DEFAULT_DEVICE_NAME.to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) async fn prepare_optional_upgrader(
    account: &Account,
    wifi_iface: &str,
) -> Option<Arc<UpgradeClient>> {
    let iface = wifi_iface.trim();
    if account.profile() != DeviceProfile::Pc || iface.is_empty() {
        return None;
    }
    let probe_iface = iface.to_owned();
    let supports_p2p = tokio::task::spawn_blocking(move || {
        hyperclix_core::probe_wifi_concurrency(&[probe_iface]).supports_concurrent_p2p
    })
    .await
    .unwrap_or(false);
    if !supports_p2p {
        tracing::info!(
            "[hyperclixd] skipping P2P GC advertisement on {iface}: no concurrent station + P2P combination"
        );
        return None;
    }
    match UpgradeClient::new(iface).await {
        Ok(u) => Some(Arc::new(u)),
        Err(err) => {
            tracing::warn!("[hyperclixd] optional P2P GC client on {iface} failed: {err:#}");
            None
        }
    }
}
