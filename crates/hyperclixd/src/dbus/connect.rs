//! D-Bus discovery, multi-device connection, and per-device link-upgrade handlers.

use super::dbus_err;
use crate::state::{ConnectGuard, ConnectOrigin, HyperClixDaemon, wait_cancelled};
use hyperclix_core::{
    Account, ConnectOptions, DeviceProfile, LinkKind, Session,
    discovery::{self, DeviceEndpoint},
    proximity::{
        BleDevice, NearbyOptions, NearbyScanner, UpgradeClient, UpgradeTarget, is_ble_unreachable,
    },
};
use hyperclix_ipc::{
    BleDeviceDto, ConnectDeviceRequest, DaemonSettings, InterfaceDto, SavedDeviceConfig,
    SessionSummary, default_hostname,
};
use std::{collections::BTreeSet, net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::sync::{OwnedMutexGuard, watch};
use zbus::fdo;

const RECONNECT_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(20),
];
const RECONNECT_MDNS_TIMEOUT: Duration = Duration::from_secs(3);

struct BleSmartTarget<'a> {
    ble_address: &'a str,
    saved: Option<&'a SavedDeviceConfig>,
    preferred_local_ip: Option<Ipv4Addr>,
    device_name: &'a str,
    wifi_iface: &'a str,
}

struct BleConnectContext {
    norm_ble: String,
    device: BleDevice,
    saved: Option<SavedDeviceConfig>,
    rotated: bool,
    guard: ConnectGuard,
    cancelled: watch::Receiver<bool>,
    ble_guard: OwnedMutexGuard<()>,
}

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
        let account = self.require_account().await?;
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
            cache.cache_ble_device(d);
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
        match discovery::discover(ip, dur).await {
            Ok(devices) => Ok(devices),
            Err(err) => {
                tracing::warn!(
                    "[hyperclixd] discover_lan on {ip} failed ({err:#}); falling back to all LAN interfaces"
                );
                discovery::discover_all(dur).await.map_err(dbus_err)
            }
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

    /// Unified device connect: tries LAN first when an IP/port is supplied, then falls back
    /// to BLE smart — all tracked under a single `target_key` for deterministic cancellation.
    pub(crate) async fn handle_connect_device(
        &self,
        req: ConnectDeviceRequest,
        origin: ConnectOrigin,
    ) -> fdo::Result<SessionSummary> {
        let account = self.require_account().await?;
        let (local_ip_str, name, wifi_iface) = self
            .resolve_connect_prefs(&req.local_ip, &req.device_name, &req.wifi_iface)
            .await;
        let requested_local = parse_optional_ipv4(&local_ip_str, "local_ip")?;
        let lan_peer = match (
            req.lan_ip
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            req.lan_port.filter(|&p| p != 0),
        ) {
            (Some(ip), Some(port)) => Some((
                ip.parse::<Ipv4Addr>()
                    .map_err(|e| fdo::Error::InvalidArgs(format!("invalid lan_ip: {e}")))?,
                port,
            )),
            _ => None,
        };
        let ble_addr = req
            .ble_address
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_uppercase);
        let target_key = if !req.target_key.trim().is_empty() {
            req.target_key.trim().to_owned()
        } else if let Some((ip, port)) = lan_peer {
            format!("lan:{ip}:{port}")
        } else if let Some(ref ble) = ble_addr {
            format!("ble:{ble}")
        } else {
            return Err(fdo::Error::InvalidArgs(
                "connect_device requires lan_ip/lan_port or ble_address".into(),
            ));
        };

        let (guard, mut cancelled) = self.begin_connect(target_key.clone(), origin).await?;
        let mut lan_err = None;
        if let Some((peer_ip, port)) = lan_peer {
            match self
                .dial_lan(
                    &account,
                    requested_local,
                    (peer_ip, port),
                    &name,
                    &wifi_iface,
                    &mut cancelled,
                )
                .await
            {
                Ok((session, upgrader)) => {
                    return self
                        .finalize_connect(session, name, ble_addr, &cancelled, guard, upgrader)
                        .await;
                }
                Err(err) => {
                    if *cancelled.borrow() || ble_addr.is_none() {
                        return Err(err);
                    }
                    tracing::info!(
                        "[hyperclixd] LAN connect {peer_ip}:{port} failed ({err}); falling back to BLE"
                    );
                    lan_err = Some(err);
                }
            }
        }

        let Some(norm_ble) = ble_addr else {
            return Err(lan_err.unwrap_or_else(|| {
                fdo::Error::InvalidArgs("device has no reachable LAN or Bluetooth address".into())
            }));
        };
        let saved = self
            .find_saved_device(&account.account_key(), Some(&target_key), &norm_ble)
            .await;
        let (session, inbound_upgrader, actual_ble) = self
            .dial_ble_smart(
                &account,
                BleSmartTarget {
                    ble_address: &norm_ble,
                    saved: saved.as_ref(),
                    preferred_local_ip: requested_local,
                    device_name: &name,
                    wifi_iface: &wifi_iface,
                },
                &mut cancelled,
            )
            .await?;
        self.finalize_connect(
            session,
            name,
            Some(actual_ble),
            &cancelled,
            guard,
            inbound_upgrader,
        )
        .await
    }

    pub(crate) async fn handle_connect_lan(
        &self,
        local_ip: &str,
        peer_ip: &str,
        port: u16,
        device_name: &str,
        wifi_iface: &str,
        origin: ConnectOrigin,
    ) -> fdo::Result<SessionSummary> {
        let account = self.require_account().await?;
        let peer_ip: Ipv4Addr = peer_ip
            .trim()
            .parse()
            .map_err(|e| fdo::Error::InvalidArgs(format!("invalid peer_ip: {e}")))?;
        let (local_ip, name, wifi_iface) = self
            .resolve_connect_prefs(local_ip, device_name, wifi_iface)
            .await;
        let requested_local = parse_optional_ipv4(&local_ip, "local_ip")?;
        let target_key = format!("lan:{peer_ip}:{port}");
        let (guard, mut cancelled) = self.begin_connect(target_key.clone(), origin).await?;
        let (session, upgrader) = self
            .dial_lan(
                &account,
                requested_local,
                (peer_ip, port),
                &name,
                &wifi_iface,
                &mut cancelled,
            )
            .await?;
        self.finalize_connect(session, name, None, &cancelled, guard, upgrader)
            .await
    }

    pub(super) async fn handle_connect_ble_to_lan(
        &self,
        ble_address: &str,
        local_ip: &str,
        device_name: &str,
        wifi_iface: &str,
    ) -> fdo::Result<SessionSummary> {
        let account = self.require_account().await?;
        let (local_ip, name, wifi_iface) = self
            .resolve_connect_prefs(local_ip, device_name, wifi_iface)
            .await;
        let local_ip = parse_optional_ipv4(&local_ip, "local_ip")?.unwrap_or(Ipv4Addr::UNSPECIFIED);
        let mut ctx = self
            .begin_ble_connect(&account, ble_address, ConnectOrigin::Manual)
            .await?;
        let upgrader = self
            .prepare_p2p_upgrader(&account, &wifi_iface, &mut ctx.cancelled)
            .await?;
        let options = connect_options(&name, upgrader.as_deref());
        let session = match Session::connect_ble_to_lan(
            &account,
            &ctx.device,
            local_ip,
            options,
            ctx.cancelled.clone(),
        )
        .await
        {
            Ok(session) => session,
            Err(err) => {
                if is_ble_unreachable(&err) {
                    self.state.lock().await.evict_ble_cache(&ctx.norm_ble);
                }
                return Err(dbus_err(err));
            }
        };
        if ctx.rotated
            && let Some(ref saved) = ctx.saved
        {
            verify_rotated_session(&session, saved, &ctx.norm_ble).await?;
        }
        drop(ctx.ble_guard);
        self.finalize_connect(
            session,
            name,
            Some(ctx.norm_ble),
            &ctx.cancelled,
            ctx.guard,
            upgrader,
        )
        .await
    }

    pub(super) async fn handle_connect_ble_to_p2p(
        &self,
        ble_address: &str,
        device_name: &str,
        wifi_iface: &str,
    ) -> fdo::Result<SessionSummary> {
        let account = self.require_account().await?;
        require_pc_profile(&account)?;
        let (_, name, wifi_iface) = self
            .resolve_connect_prefs("", device_name, wifi_iface)
            .await;
        let effective_wifi_iface = resolve_effective_wifi_iface(&account, &wifi_iface);
        if !self.p2p_slot_available(&effective_wifi_iface).await {
            return Err(fdo::Error::Failed(
                "Wi-Fi adapter concurrent P2P limit reached; disconnect or downgrade another Direct session first".into(),
            ));
        }
        let mut ctx = self
            .begin_ble_connect(&account, ble_address, ConnectOrigin::Manual)
            .await?;
        let upgrader = open_upgrader(&effective_wifi_iface, &mut ctx.cancelled).await?;
        let options = connect_options(&name, Some(&upgrader));
        let session =
            match Session::connect_ble(&account, &ctx.device, options, ctx.cancelled.clone()).await
            {
                Ok(session) => session,
                Err(err) => {
                    if is_ble_unreachable(&err) {
                        self.state.lock().await.evict_ble_cache(&ctx.norm_ble);
                    }
                    return Err(dbus_err(err));
                }
            };
        if ctx.rotated
            && let Some(ref saved) = ctx.saved
        {
            verify_rotated_session(&session, saved, &ctx.norm_ble).await?;
        }
        if let Err(err) = upgrader
            .upgrade_to(
                &session,
                UpgradeTarget::P2p,
                Duration::from_secs(30),
                ctx.cancelled.clone(),
            )
            .await
        {
            let _ = session.close().await;
            return Err(dbus_err(err));
        }
        drop(ctx.ble_guard);
        self.finalize_connect(
            session,
            name,
            Some(ctx.norm_ble),
            &ctx.cancelled,
            ctx.guard,
            None,
        )
        .await
    }

    async fn dial_lan(
        &self,
        account: &Account,
        requested_local: Option<Ipv4Addr>,
        (peer_ip, port): (Ipv4Addr, u16),
        name: &str,
        wifi_iface: &str,
        cancelled: &mut watch::Receiver<bool>,
    ) -> fdo::Result<(Session, Option<Arc<UpgradeClient>>)> {
        let local_ip = resolve_lan_local_ip(peer_ip, requested_local)?;
        let upgrader = self
            .prepare_p2p_upgrader(account, wifi_iface, cancelled)
            .await?;
        let options = connect_options(name, upgrader.as_deref());
        let endpoint = DeviceEndpoint::new(local_ip, peer_ip, port);
        let session = Session::connect(account, &endpoint, options, cancelled.clone())
            .await
            .map_err(dbus_err)?;
        Ok((session, upgrader))
    }

    async fn prepare_p2p_upgrader(
        &self,
        account: &Account,
        wifi_iface: &str,
        cancelled: &mut watch::Receiver<bool>,
    ) -> fdo::Result<Option<Arc<UpgradeClient>>> {
        let effective_wifi_iface = resolve_effective_wifi_iface(account, wifi_iface);
        if self.p2p_slot_available(&effective_wifi_iface).await {
            prepare_upgrader(account, &effective_wifi_iface, cancelled).await
        } else {
            tracing::info!(
                "[hyperclixd] Wi-Fi concurrent P2P slot already saturated; staying on LAN"
            );
            Ok(None)
        }
    }

    async fn dial_ble_smart(
        &self,
        account: &Account,
        target: BleSmartTarget<'_>,
        cancelled: &mut watch::Receiver<bool>,
    ) -> fdo::Result<(Session, Option<Arc<UpgradeClient>>, String)> {
        let ble_lock = self.state.lock().await.ble_connect_lock.clone();
        let _ble_guard = tokio::select! {
            biased;
            _ = wait_cancelled(cancelled) => {
                return Err(fdo::Error::Failed("connection cancelled".into()));
            }
            permit = ble_lock.lock_owned() => permit,
        };
        let resolved = self
            .resolve_ble_device(account, target.ble_address, target.saved, cancelled)
            .await?;
        let upgrader = self
            .prepare_p2p_upgrader(account, target.wifi_iface, cancelled)
            .await?;
        let options = ConnectOptions {
            device_name: target.device_name.to_owned(),
            ..Default::default()
        };
        let (session, actual_ble) = match Session::connect_ble_smart(
            account,
            &resolved.device,
            target.preferred_local_ip,
            upgrader.as_deref().cloned(),
            options.clone(),
            cancelled.clone(),
        )
        .await
        {
            Ok(session) => {
                let actual = resolved.device.address.trim().to_ascii_uppercase();
                if resolved.rotated
                    && let Some(saved) = target.saved
                {
                    verify_rotated_session(&session, saved, &actual).await?;
                }
                (session, actual)
            }
            Err(err) => {
                let can_retry_rotated = !*cancelled.borrow()
                    && !resolved.rotated
                    && is_ble_unreachable(&err)
                    && target.saved.is_some();
                if is_ble_unreachable(&err) {
                    self.state
                        .lock()
                        .await
                        .evict_ble_cache(&resolved.device.address);
                }
                if !can_retry_rotated {
                    return Err(dbus_err(err));
                }
                let saved = target.saved.unwrap();
                tracing::info!(
                    "[hyperclixd] BLE MAC {} unreachable ({err:#}); scanning for rotated BLE MAC of saved device {} ({})",
                    target.ble_address,
                    saved.name,
                    saved.device_id,
                );
                let Some(fresh) = self
                    .scan_rotated_ble_device(account, saved, target.ble_address, cancelled)
                    .await?
                else {
                    return Err(dbus_err(err));
                };
                let fresh_mac = fresh.address.trim().to_ascii_uppercase();
                tracing::info!(
                    "[hyperclixd] retrying saved device {} ({}) with rotated BLE MAC {} -> {}",
                    saved.name,
                    saved.device_id,
                    target.ble_address,
                    fresh_mac,
                );
                let session = Session::connect_ble_smart(
                    account,
                    &fresh,
                    target.preferred_local_ip,
                    upgrader.as_deref().cloned(),
                    options,
                    cancelled.clone(),
                )
                .await
                .map_err(dbus_err)?;
                verify_rotated_session(&session, saved, &fresh_mac).await?;
                (session, fresh_mac)
            }
        };
        drop(_ble_guard);
        let inbound_upgrader = (session.link_kind() == Some(LinkKind::Lan))
            .then_some(upgrader)
            .flatten();
        Ok((session, inbound_upgrader, actual_ble))
    }

    pub(super) async fn handle_upgrade_to_p2p(
        &self,
        device_id: &str,
        wifi_iface: &str,
    ) -> fdo::Result<String> {
        let (session, expected_gen, _) = self.require_session_ctx(device_id).await?;
        require_pc_profile(session.account())?;
        if session.link_kind() != Some(LinkKind::Lan) {
            return Err(fdo::Error::Failed("not currently on a LAN link".into()));
        }
        let (_, _, wifi_iface) = self.resolve_connect_prefs("", "", wifi_iface).await;
        let effective_wifi_iface = resolve_effective_wifi_iface(session.account(), &wifi_iface);
        if !self.p2p_slot_available(&effective_wifi_iface).await {
            return Err(fdo::Error::Failed(
                "Wi-Fi adapter concurrent P2P limit reached; disconnect or downgrade another Direct session first".into(),
            ));
        }
        let target_key = format!("upgrade:{device_id}");
        let (guard, mut cancelled) = self
            .begin_connect(target_key, ConnectOrigin::Manual)
            .await?;
        let upgrader = open_upgrader(&effective_wifi_iface, &mut cancelled).await?;
        upgrader
            .upgrade_to(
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
            st.sessions.get(device_id).is_some_and(|a| {
                a.generation == expected_gen && a.relay.is_some() && a.screens.is_empty()
            })
        };
        if should_restart_relay {
            tracing::info!(
                "[hyperclixd] restarting RelayMonitor on {device_id} after P2P upgrade to migrate CAST channel"
            );
            if let Err(err) = self.apply_relay_enabled(device_id, false).await {
                tracing::warn!(
                    "[hyperclixd] failed to stop RelayMonitor during P2P migration: {err:#}"
                );
            }
            if let Err(err) = self.apply_relay_enabled(device_id, true).await {
                tracing::warn!(
                    "[hyperclixd] failed to restart RelayMonitor after P2P upgrade: {err:#}"
                );
            }
        }
        self.emit_sessions_state().await;
        let summary = self
            .state
            .lock()
            .await
            .sessions
            .get(device_id)
            .and_then(|a| a.summary())
            .ok_or_else(|| fdo::Error::Failed(format!("device `{device_id}` disconnected")))?;
        serde_json::to_string(&summary).map_err(dbus_err)
    }

    async fn p2p_slot_available(&self, wifi_iface: &str) -> bool {
        let active_p2p_count = {
            let st = self.state.lock().await;
            st.sessions
                .values()
                .filter(|a| {
                    a.session
                        .as_ref()
                        .is_some_and(|s| s.link_kind() == Some(LinkKind::Direct))
                })
                .count() as u32
        };
        if active_p2p_count == 0 {
            return true;
        }
        let wifi_iface_owned = wifi_iface.to_owned();
        let max_managed = tokio::task::spawn_blocking(move || {
            let ifaces = if wifi_iface_owned.is_empty() {
                discovery::wireless_interfaces()
            } else {
                vec![wifi_iface_owned]
            };
            hyperclix_core::probe_wifi_concurrency(&ifaces).max_managed_concurrent
        })
        .await
        .unwrap_or(2);
        // Reserve 1 slot for the host station (`wlan0`) plus each active `hcp2pN` VIF.
        1 + active_p2p_count < max_managed
    }

    /// Background auto-reconnect when `hyperclixd` starts, retrying saved devices across
    /// up to 3 rounds (concurrent LAN via mDNS/saved IP, serial BLE fallback).
    pub(crate) fn spawn_startup_reconnect(&self) {
        let daemon = self.clone();
        tokio::spawn(async move {
            let (mut stop_rx, mut shutdown_rx) = {
                let st = daemon.state.lock().await;
                (
                    st.startup_reconnect_stop.subscribe(),
                    st.shutdown_tx.subscribe(),
                )
            };
            for (round, delay) in RECONNECT_RETRY_DELAYS.iter().enumerate() {
                let Some((targets, _)) = daemon.pending_startup_targets().await else {
                    return;
                };
                if round == 0 {
                    tracing::info!(
                        "[hyperclixd] startup auto-reconnect scheduled for {} saved device(s)",
                        targets.len()
                    );
                }
                let stopped = *stop_rx.borrow()
                    || *shutdown_rx.borrow()
                    || tokio::select! {
                        biased;
                        _ = stop_rx.wait_for(|s| *s) => true,
                        _ = shutdown_rx.wait_for(|s| *s) => true,
                        _ = tokio::time::sleep(*delay) => false,
                    };
                if stopped {
                    return;
                }
                let Some((targets, settings)) = daemon.pending_startup_targets().await else {
                    return;
                };
                let lan_ip = resolve_preferred_lan_ip(&settings);
                let hint = lan_ip.parse::<Ipv4Addr>().map_or("", |_| lan_ip.as_str());
                let discovered = Self::discover_lan_endpoints(hint, RECONNECT_MDNS_TIMEOUT)
                    .await
                    .unwrap_or_default();
                if *stop_rx.borrow() || *shutdown_rx.borrow() {
                    return;
                }

                let mut lan_tasks = Vec::new();
                let mut ble_fallbacks = Vec::new();
                for target in targets {
                    let lan_target = find_matching_lan_endpoint(&discovered, &target)
                        .map(|ep| (ep.local_ip.to_string(), ep.ip.to_string(), ep.port))
                        .or_else(|| {
                            let ip = target
                                .lan_ip
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())?;
                            let port = target.lan_port.filter(|&p| p != 0)?;
                            Some((lan_ip.clone(), ip.to_owned(), port))
                        });
                    if let Some((local, peer, port)) = lan_target {
                        let d = daemon.clone();
                        let s = settings.clone();
                        lan_tasks.push(tokio::spawn(async move {
                            let ok = d
                                .handle_connect_lan(
                                    &local,
                                    &peer,
                                    port,
                                    &s.device_name,
                                    &s.preferred_wifi_iface,
                                    ConnectOrigin::StartupReconnect,
                                )
                                .await
                                .is_ok();
                            (target, ok)
                        }));
                    } else {
                        ble_fallbacks.push(target);
                    }
                }
                for task in lan_tasks {
                    if let Ok((target, false)) = task.await {
                        ble_fallbacks.push(target);
                    }
                }
                for target in ble_fallbacks {
                    if *stop_rx.borrow() || *shutdown_rx.borrow() {
                        return;
                    }
                    let Some(ble) = target
                        .ble_address
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let req = ConnectDeviceRequest {
                        target_key: if target.device_id.trim().is_empty() {
                            String::new()
                        } else {
                            format!("saved:{}", target.device_id.trim())
                        },
                        lan_ip: None,
                        lan_port: None,
                        ble_address: Some(ble.to_owned()),
                        local_ip: lan_ip.clone(),
                        device_name: settings.device_name.clone(),
                        wifi_iface: settings.preferred_wifi_iface.clone(),
                    };
                    if let Err(err) = daemon
                        .handle_connect_device(req, ConnectOrigin::StartupReconnect)
                        .await
                    {
                        tracing::info!(
                            "[hyperclixd] startup auto-reconnect BLE ({}, {ble}) failed: {err}",
                            target.name
                        );
                    }
                }
            }
        });
    }

    async fn pending_startup_targets(&self) -> Option<(Vec<SavedDeviceConfig>, DaemonSettings)> {
        let st = self.state.lock().await;
        let account_id = st.account.as_ref().map(Account::account_key);
        let connected_ids: BTreeSet<&str> = st.sessions.keys().map(String::as_str).collect();
        let connected_ble: BTreeSet<String> = st
            .sessions
            .values()
            .filter_map(|s| s.ble_address.as_deref().map(str::to_ascii_uppercase))
            .collect();
        let targets = collect_startup_targets(
            &st.settings,
            account_id.as_deref(),
            &connected_ids,
            &connected_ble,
        );
        (!targets.is_empty()).then(|| (targets, st.settings.clone()))
    }

    async fn begin_ble_connect(
        &self,
        account: &Account,
        ble_address: &str,
        origin: ConnectOrigin,
    ) -> fdo::Result<BleConnectContext> {
        let norm_ble = ble_address.trim().to_ascii_uppercase();
        let (guard, mut cancelled) = self
            .begin_connect(format!("ble:{norm_ble}"), origin)
            .await?;
        let ble_lock = self.state.lock().await.ble_connect_lock.clone();
        let ble_guard = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => {
                return Err(fdo::Error::Failed("connection cancelled".into()));
            }
            permit = ble_lock.lock_owned() => permit,
        };
        let saved = self
            .find_saved_device(&account.account_key(), None, &norm_ble)
            .await;
        let resolved = self
            .resolve_ble_device(account, &norm_ble, saved.as_ref(), &mut cancelled)
            .await?;
        let actual_ble = resolved.device.address.trim().to_ascii_uppercase();
        Ok(BleConnectContext {
            norm_ble: actual_ble,
            device: resolved.device,
            saved,
            rotated: resolved.rotated,
            guard,
            cancelled,
            ble_guard,
        })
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
        let trimmed_ip = local_ip.trim();
        let effective_local_ip = if trimmed_ip.is_empty() {
            resolve_preferred_lan_ip(&settings)
        } else {
            trimmed_ip.to_owned()
        };
        let effective_name =
            resolve_device_name(&fallback_trimmed(device_name, &settings.device_name));
        let effective_wifi = fallback_trimmed(wifi_iface, &settings.preferred_wifi_iface);
        (effective_local_ip, effective_name, effective_wifi)
    }

    async fn finalize_connect(
        &self,
        session: Session,
        local_device_name: String,
        ble_address: Option<String>,
        cancelled: &watch::Receiver<bool>,
        guard: ConnectGuard,
        inbound_upgrader: Option<Arc<UpgradeClient>>,
    ) -> fdo::Result<SessionSummary> {
        let supports_calling = session.peer_supports_calling();
        let summary = self
            .attach_session(
                session.clone(),
                local_device_name,
                ble_address,
                Some(cancelled),
                Some(guard.target_key()),
                Some(guard.seq()),
            )
            .await
            .map_err(dbus_err)?;
        if let Some(u) = inbound_upgrader {
            u.spawn_inbound_handler(session, Duration::from_secs(30));
        }
        let device_id = summary.device_id.clone();
        guard.finish().await;
        let (auto_relay, auto_clipboard, auto_calling) = {
            let st = self.state.lock().await;
            (
                st.settings.auto_enable_relay,
                st.settings.auto_enable_clipboard,
                st.settings.auto_enable_calling,
            )
        };
        if auto_relay && let Err(err) = self.apply_relay_enabled(&device_id, true).await {
            tracing::warn!(
                "[hyperclixd] auto-enable relay after connect ({device_id}) failed: {err:#}"
            );
        }
        if auto_clipboard && let Err(err) = self.apply_clipboard_enabled(&device_id, true).await {
            tracing::warn!(
                "[hyperclixd] auto-enable clipboard after connect ({device_id}) failed: {err:#}"
            );
        }
        if auto_calling
            && supports_calling
            && let Err(err) = self.apply_calling_enabled(&device_id, true).await
        {
            tracing::warn!(
                "[hyperclixd] auto-enable calling after connect ({device_id}) failed: {err:#}"
            );
        }
        let latest = self
            .state
            .lock()
            .await
            .sessions
            .get(&device_id)
            .and_then(|a| a.summary())
            .unwrap_or(summary);
        Ok(latest)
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
    if let Some(req) = requested {
        return Ok(req);
    }
    Err(fdo::Error::Failed(format!(
        "host and device {peer_ip} are not on the same LAN"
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

fn resolve_device_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        default_hostname()
    } else {
        trimmed.to_owned()
    }
}

async fn prepare_optional_upgrader(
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
            "[hyperclixd] skipping P2P GC advertisement on {iface}: hardware only supports single managed interface"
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

async fn prepare_upgrader(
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
fn resolve_preferred_lan_ip(settings: &hyperclix_ipc::DaemonSettings) -> String {
    let iface_name = settings.preferred_lan_iface.trim();
    if !iface_name.is_empty()
        && let Ok(ifaces) = discovery::interfaces()
        && let Some(found) = ifaces.into_iter().find(|i| i.name == iface_name)
    {
        return found.address.to_string();
    }
    settings.preferred_lan_ip.trim().to_owned()
}

fn require_pc_profile(account: &Account) -> fdo::Result<()> {
    if account.profile() != DeviceProfile::Pc {
        return Err(fdo::Error::Failed(
            "OTHER_PC profile does not support Wi-Fi Direct; switch to a PC (4) account".into(),
        ));
    }
    Ok(())
}

async fn open_upgrader(
    wifi_iface: &str,
    cancelled: &mut watch::Receiver<bool>,
) -> fdo::Result<UpgradeClient> {
    tokio::select! {
        biased;
        _ = wait_cancelled(cancelled) => Err(fdo::Error::Failed("connection cancelled".into())),
        res = UpgradeClient::new(wifi_iface) => res.map_err(dbus_err),
    }
}

pub(crate) fn collect_startup_targets(
    settings: &DaemonSettings,
    active_account_id: Option<&str>,
    connected_ids: &BTreeSet<&str>,
    connected_ble: &BTreeSet<String>,
) -> Vec<SavedDeviceConfig> {
    if !settings.auto_connect_on_startup {
        return Vec::new();
    }
    let Some(account_id) = active_account_id else {
        return Vec::new();
    };
    settings
        .known_devices
        .iter()
        .filter(|dev| {
            let ble = dev
                .ble_address
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let has_lan = dev.lan_ip.as_deref().is_some_and(|s| !s.trim().is_empty())
                && dev.lan_port.is_some_and(|p| p != 0);
            dev.auto_connect
                && dev.account_id == account_id
                && !connected_ids.contains(dev.device_id.as_str())
                && !ble.is_some_and(|addr| connected_ble.contains(&addr.to_ascii_uppercase()))
                && (ble.is_some() || has_lan || !dev.name.trim().is_empty())
        })
        .cloned()
        .collect()
}

pub(crate) fn find_matching_lan_endpoint<'a>(
    devices: &'a [DeviceEndpoint],
    saved: &SavedDeviceConfig,
) -> Option<&'a DeviceEndpoint> {
    let target_id = saved.device_id.trim();
    if !target_id.is_empty()
        && let Some(found) = devices
            .iter()
            .find(|ep| !ep.instance.is_empty() && ep.instance.eq_ignore_ascii_case(target_id))
    {
        return Some(found);
    }
    let target_name = saved.name.trim();
    if !target_name.is_empty()
        && let Some(found) = devices
            .iter()
            .find(|ep| ep.name.trim().eq_ignore_ascii_case(target_name))
    {
        return Some(found);
    }
    let target_ip = saved.lan_ip.as_deref()?.trim().parse::<Ipv4Addr>().ok()?;
    devices.iter().find(|ep| ep.ip == target_ip)
}

async fn verify_rotated_session(
    session: &Session,
    saved: &SavedDeviceConfig,
    rotated_mac: &str,
) -> fdo::Result<()> {
    let expected = saved.device_id.trim();
    if !hyperclix_ipc::is_short_id(expected) {
        return Ok(());
    }
    let actual_id = session.peer_device_id();
    let actual = actual_id.trim();
    if hyperclix_ipc::is_short_id(actual) && !actual.eq_ignore_ascii_case(expected) {
        tracing::warn!(
            "[hyperclixd] rotated BLE candidate {rotated_mac} authenticated as device_id={actual_id} instead of expected {}; closing",
            saved.device_id,
        );
        let _ = session.close().await;
        return Err(fdo::Error::Failed(format!(
            "nearby BLE device {rotated_mac} belongs to a different device ({actual_id}); original device {} was not found",
            saved.name
        )));
    }
    Ok(())
}

fn connect_options(name: &str, upgrader: Option<&UpgradeClient>) -> ConnectOptions {
    ConnectOptions {
        device_name: name.to_owned(),
        wifi_capabilities: upgrader.map(UpgradeClient::capabilities),
        p2p_device_address: upgrader.map(|u| u.address().to_owned()),
        ..Default::default()
    }
}
