//! BLE resolution, singleton ClipboardHub wiring, per-device App Relay and Calling state.

use super::{HyperClixDaemon, wait_cancelled};
use hyperclix_core::{
    Account,
    calling::{CallController, CallDirection, CallPhase, CallSnapshot},
    clipboard::Clipboard,
    paths,
    proximity::{BleDevice, NearbyOptions, NearbyScanner},
    relay::RelayEvent,
};
use hyperclix_ipc::{
    ActiveCallDto, ClipboardHistoryEntry, RelayEventDto, RelaySignalDto, SavedDeviceConfig,
};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tokio::sync::watch;

const MAX_CLIPBOARD_HISTORY: usize = 30;
const BLE_CACHE_TTL: Duration = Duration::from_secs(180);
const BLE_RESOLVE_SCAN_TIMEOUT: Duration = Duration::from_secs(4);
const BLE_ROTATION_SCAN_TIMEOUT: Duration = Duration::from_secs(6);

pub(crate) struct ResolvedBleDevice {
    pub device: BleDevice,
    pub rotated: bool,
}

#[derive(Default)]
pub(crate) struct RotationMatchContext {
    pub connected_ids: BTreeSet<String>,
    pub connected_ble: BTreeSet<String>,
    pub other_saved: Vec<SavedDeviceConfig>,
}

impl HyperClixDaemon {
    pub(crate) async fn find_saved_device(
        &self,
        account_id: &str,
        target_key: Option<&str>,
        ble_address: &str,
    ) -> Option<SavedDeviceConfig> {
        let st = self.state.lock().await;
        if let Some(saved_id) = target_key
            .and_then(|key| key.strip_prefix("saved:"))
            .map(str::trim)
            .filter(|id| !id.is_empty())
            && let Some(found) =
                st.settings.known_devices.iter().find(|d| {
                    d.account_id == account_id && d.device_id.eq_ignore_ascii_case(saved_id)
                })
        {
            return Some(found.clone());
        }
        let target_ble = ble_address.trim();
        if target_ble.is_empty() {
            return None;
        }
        st.settings
            .known_devices
            .iter()
            .find(|d| {
                d.account_id == account_id
                    && d.ble_address
                        .as_deref()
                        .is_some_and(|addr| addr.trim().eq_ignore_ascii_case(target_ble))
            })
            .cloned()
    }

    async fn rotation_match_context(
        &self,
        account_id: &str,
        saved: &SavedDeviceConfig,
    ) -> RotationMatchContext {
        let st = self.state.lock().await;
        let connected_ids = st
            .sessions
            .keys()
            .map(|id| id.trim().to_ascii_uppercase())
            .collect();
        let connected_ble = st
            .sessions
            .values()
            .filter_map(|s| s.ble_address.as_deref())
            .map(|addr| addr.trim().to_ascii_uppercase())
            .filter(|addr| !addr.is_empty())
            .collect();
        let other_saved = st
            .settings
            .known_devices
            .iter()
            .filter(|d| {
                d.account_id == account_id && !d.device_id.eq_ignore_ascii_case(&saved.device_id)
            })
            .cloned()
            .collect();
        RotationMatchContext {
            connected_ids,
            connected_ble,
            other_saved,
        }
    }

    async fn scan_ble_until<F>(
        &self,
        account: &Account,
        duration: Duration,
        cancelled: &mut watch::Receiver<bool>,
        mut early_match: F,
    ) -> zbus::fdo::Result<(Option<BleDevice>, Vec<BleDevice>)>
    where
        F: FnMut(&[BleDevice]) -> Option<BleDevice>,
    {
        let opts = NearbyOptions {
            adapter: None,
            duration,
        };
        let started = tokio::select! {
            biased;
            _ = wait_cancelled(cancelled) => {
                return Err(zbus::fdo::Error::Failed("connection cancelled".into()));
            }
            res = NearbyScanner::start(account, opts) => res,
        };
        let scanner = match started {
            Ok(scanner) => scanner,
            Err(err) => {
                tracing::debug!("[hyperclixd] BLE scan unavailable during resolve: {err:#}");
                return Ok((None, Vec::new()));
            }
        };
        let mut rx = scanner.subscribe();
        let mut matched = early_match(&rx.borrow());
        let wait = tokio::time::sleep(duration);
        tokio::pin!(wait);
        while matched.is_none() {
            tokio::select! {
                biased;
                _ = wait_cancelled(cancelled) => {
                    let _ = scanner.close().await;
                    return Err(zbus::fdo::Error::Failed("connection cancelled".into()));
                }
                _ = &mut wait => break,
                changed = rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    matched = early_match(&rx.borrow());
                }
            }
        }
        let live_devices = scanner.devices();
        let _ = scanner.close().await;
        if !live_devices.is_empty() {
            let mut st = self.state.lock().await;
            for d in &live_devices {
                st.cache_ble_device(d.clone());
            }
        }
        Ok((matched, live_devices))
    }

    /// Resolve a `BleDevice` by MAC address for one-click reconnect:
    /// 1. Check fresh in-memory `ble_cache` (TTL aligned with BlueZ temporary devices).
    /// 2. Query BlueZ `GetManagedObjects` without scanning (fast, preserves `AddressType`).
    /// 3. Short cancellable BLE scan (exiting early on exact MAC or saved device Tier-1 ID match;
    ///    if `old_mac` is absent, switches to a strong rotated-MAC match when `saved` is known).
    /// 4. Fall back to a minimal `BleDevice::from_address` constructed from the MAC.
    pub(crate) async fn resolve_ble_device(
        &self,
        account: &Account,
        ble_address: &str,
        saved: Option<&SavedDeviceConfig>,
        cancelled: &mut watch::Receiver<bool>,
    ) -> zbus::fdo::Result<ResolvedBleDevice> {
        let target = ble_address.trim();
        if !hyperclix_ipc::mac::is_valid(target) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "invalid Bluetooth MAC address: {ble_address}"
            )));
        }
        if let Some(device) = self
            .state
            .lock()
            .await
            .cached_ble_device(target, BLE_CACHE_TTL)
        {
            return Ok(ResolvedBleDevice {
                device,
                rotated: false,
            });
        }
        let lookup = tokio::select! {
            biased;
            _ = wait_cancelled(cancelled) => {
                return Err(zbus::fdo::Error::Failed("connection cancelled".into()));
            }
            res = NearbyScanner::lookup_bluez_device(account, target) => res,
        };
        if let Ok(Some(device)) = lookup {
            self.state.lock().await.cache_ble_device(device.clone());
            return Ok(ResolvedBleDevice {
                device,
                rotated: false,
            });
        }

        let rot_ctx = match saved {
            Some(s) => Some(self.rotation_match_context(&account.account_key(), s).await),
            None => None,
        };
        let (matched, live_devices) = self
            .scan_ble_until(account, BLE_RESOLVE_SCAN_TIMEOUT, cancelled, |devices| {
                if let Some(exact) = devices
                    .iter()
                    .find(|d| d.address.trim().eq_ignore_ascii_case(target))
                {
                    return Some(exact.clone());
                }
                let (s, ctx) = (saved?, rot_ctx.as_ref()?);
                find_rotated_ble_device_tier1(devices, s, target, ctx).cloned()
            })
            .await?;
        if let Some(device) = matched {
            let rotated = !device.address.trim().eq_ignore_ascii_case(target);
            if rotated && let Some(saved) = saved {
                tracing::info!(
                    "[hyperclixd] saved device {} ({}) BLE MAC rotated {} -> {} (matched by advertising ID)",
                    saved.name,
                    saved.device_id,
                    target,
                    device.address,
                );
            }
            return Ok(ResolvedBleDevice { device, rotated });
        }
        if let (Some(saved), Some(ctx)) = (saved, rot_ctx.as_ref())
            && let Some(fresh) = find_rotated_ble_device(&live_devices, saved, target, ctx, false)
        {
            tracing::info!(
                "[hyperclixd] saved device {} ({}) BLE MAC rotated {} -> {} (discovered during scan)",
                saved.name,
                saved.device_id,
                target,
                fresh.address,
            );
            return Ok(ResolvedBleDevice {
                device: fresh.clone(),
                rotated: true,
            });
        }

        tracing::info!(
            "[hyperclixd] BLE device {target} not in cache/BlueZ; using minimal MAC record for direct L2CAP connect"
        );
        Ok(ResolvedBleDevice {
            device: BleDevice::from_address(target, ""),
            rotated: false,
        })
    }

    /// Evict a stale BLE MAC and run a fresh cancellable scan to recover a rotated random MAC
    /// for a saved same-account device.
    pub(crate) async fn scan_rotated_ble_device(
        &self,
        account: &Account,
        saved: &SavedDeviceConfig,
        old_mac: &str,
        cancelled: &mut watch::Receiver<bool>,
    ) -> zbus::fdo::Result<Option<BleDevice>> {
        self.state.lock().await.evict_ble_cache(old_mac);
        let ctx = self
            .rotation_match_context(&account.account_key(), saved)
            .await;
        let (matched, live_devices) = self
            .scan_ble_until(account, BLE_ROTATION_SCAN_TIMEOUT, cancelled, |devices| {
                find_rotated_ble_device_tier1(devices, saved, old_mac, &ctx).cloned()
            })
            .await?;
        if matched.is_some() {
            return Ok(matched);
        }
        Ok(find_rotated_ble_device(&live_devices, saved, old_mac, &ctx, true).cloned())
    }

    pub(crate) async fn record_clipboard_entry(&self, entry: ClipboardHistoryEntry) {
        {
            let mut st = self.state.lock().await;
            st.clipboard_history.push_front(entry.clone());
            while st.clipboard_history.len() > MAX_CLIPBOARD_HISTORY {
                st.clipboard_history.pop_back();
            }
        }
        if let Ok(json) = serde_json::to_string(&entry)
            && let Some(em) = self.emitter()
        {
            let _ = Self::clipboard_history_updated(&em, &json).await;
        }
    }

    pub(crate) async fn clear_stale_clipboard(&self, device_id: &str, expected_gen: u64) {
        let clip = {
            let mut st = self.state.lock().await;
            match st.sessions.get_mut(device_id) {
                Some(active) if active.generation == expected_gen => active.clipboard.take(),
                _ => None,
            }
        };
        if let Some(clip) = clip {
            let _ = clip.close().await;
            self.emit_sessions_state().await;
        }
    }

    pub(crate) async fn apply_clipboard_enabled(
        &self,
        device_id: &str,
        enabled: bool,
    ) -> anyhow::Result<()> {
        if !enabled {
            let (clip, hub) = {
                let mut st = self.state.lock().await;
                let clip = st
                    .sessions
                    .get_mut(device_id)
                    .and_then(|active| active.clipboard.take());
                (clip, st.clipboard_hub.clone())
            };
            if let Some(hub) = hub {
                hub.detach(device_id).await;
            }
            if let Some(clip) = clip {
                let _ = clip.close().await;
            }
            self.emit_sessions_state().await;
            return Ok(());
        }

        let (session, expected_gen, display_name) = {
            let st = self.state.lock().await;
            let active = st
                .sessions
                .get(device_id)
                .ok_or_else(|| anyhow::anyhow!("device `{device_id}` is not connected"))?;
            if active.clipboard.is_some() {
                return Ok(());
            }
            let session = active
                .session
                .clone()
                .ok_or_else(|| anyhow::anyhow!("device `{device_id}` is not connected"))?;
            (session, active.generation, active.live_display_name())
        };
        let cache = paths::clipboard_cache_dir();
        let clip = Clipboard::open(&session, &cache).await?;
        let hub = self.clipboard_hub().await;
        let stale = {
            let mut st = self.state.lock().await;
            match st.sessions.get_mut(device_id) {
                Some(active) if active.generation == expected_gen && active.clipboard.is_none() => {
                    active.clipboard = Some(clip.clone());
                    None
                }
                _ => Some(clip.clone()),
            }
        };
        if let Some(clip) = stale {
            let _ = clip.close().await;
            return Ok(());
        }
        hub.attach(device_id.to_owned(), display_name, expected_gen, clip)
            .await;
        self.emit_sessions_state().await;
        Ok(())
    }

    pub(crate) async fn apply_relay_enabled(
        &self,
        device_id: &str,
        enabled: bool,
    ) -> anyhow::Result<()> {
        if !enabled {
            let (relay, task) = {
                let mut st = self.state.lock().await;
                match st.sessions.get_mut(device_id) {
                    Some(active) => (active.relay.take(), active.relay_task.take()),
                    None => (None, None),
                }
            };
            if let Some((t, _)) = task {
                t.abort();
            }
            if let Some(relay) = relay {
                relay.close().await;
            }
            self.emit_sessions_state().await;
            return Ok(());
        }

        let (session, expected_gen) = {
            let st = self.state.lock().await;
            let active = st
                .sessions
                .get(device_id)
                .ok_or_else(|| anyhow::anyhow!("device `{device_id}` is not connected"))?;
            if active.relay.is_some() {
                return Ok(());
            }
            let session = active
                .session
                .clone()
                .ok_or_else(|| anyhow::anyhow!("device `{device_id}` is not connected"))?;
            (session, active.generation)
        };
        let monitor = session.relay_monitor().await?;
        let mut rx = monitor.subscribe();
        let daemon = self.clone();
        let dev_id = device_id.to_owned();
        let stale = {
            let mut st = self.state.lock().await;
            match st.sessions.get_mut(device_id) {
                Some(active) if active.generation == expected_gen && active.relay.is_none() => {
                    let relay_tag = Arc::new(());
                    let task_tag = relay_tag.clone();
                    let task = tokio::spawn(async move {
                        loop {
                            let ev = match rx.recv().await {
                                Ok(ev) => ev,
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    continue;
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            };
                            let closed = matches!(ev, RelayEvent::Closed(_));
                            let event = match ev {
                                RelayEvent::AppChanged(app) => RelayEventDto::AppChanged { app },
                                RelayEvent::Content(content) => RelayEventDto::Content { content },
                                RelayEvent::MirrorRequested { session_id } => {
                                    RelayEventDto::MirrorRequested { session_id }
                                }
                                RelayEvent::AttachRequested { session_id } => {
                                    RelayEventDto::AttachRequested { session_id }
                                }
                                RelayEvent::Closed(reason) => RelayEventDto::Closed { reason },
                                RelayEvent::Error(error) => RelayEventDto::Error { error },
                            };
                            let signal = RelaySignalDto {
                                device_id: dev_id.clone(),
                                event,
                            };
                            if let Ok(json) = serde_json::to_string(&signal)
                                && let Some(em) = daemon.emitter()
                            {
                                let _ = HyperClixDaemon::relay_event(&em, &json).await;
                            }
                            if closed {
                                break;
                            }
                        }
                        let cleared = {
                            let mut st = daemon.state.lock().await;
                            st.sessions.get_mut(&dev_id).and_then(|active| {
                                active
                                    .relay_task
                                    .as_ref()
                                    .is_some_and(|(_, tag)| Arc::ptr_eq(tag, &task_tag))
                                    .then(|| {
                                        active.relay_task = None;
                                        active.relay.take()
                                    })
                            })
                        };
                        if let Some(relay) = cleared {
                            if let Some(relay) = relay {
                                relay.close().await;
                            }
                            daemon.emit_sessions_state().await;
                        }
                    });
                    active.relay = Some(monitor);
                    active.relay_task = Some((task.abort_handle(), relay_tag));
                    None
                }
                _ => Some(monitor),
            }
        };
        if let Some(monitor) = stale {
            monitor.close().await;
            return Ok(());
        }
        self.emit_sessions_state().await;
        Ok(())
    }

    pub(crate) async fn apply_calling_enabled(
        &self,
        device_id: &str,
        enabled: bool,
    ) -> anyhow::Result<()> {
        if !enabled {
            let (calling, task) = {
                let mut st = self.state.lock().await;
                match st.sessions.get_mut(device_id) {
                    Some(active) => (active.calling.take(), active.calling_task.take()),
                    None => (None, None),
                }
            };
            if let Some(task) = task {
                task.abort();
            }
            if let Some(ctrl) = calling {
                ctrl.stop().await;
            }
            self.emit_call_state(device_id, None).await;
            self.emit_sessions_state().await;
            return Ok(());
        }

        let (session, expected_gen) = {
            let st = self.state.lock().await;
            let active = st
                .sessions
                .get(device_id)
                .ok_or_else(|| anyhow::anyhow!("device `{device_id}` is not connected"))?;
            if active.calling.is_some() {
                return Ok(());
            }
            let session = active
                .session
                .clone()
                .ok_or_else(|| anyhow::anyhow!("device `{device_id}` is not connected"))?;
            (session, active.generation)
        };

        let controller = CallController::start(&session).await?;
        let rx = controller.subscribe();
        let daemon = self.clone();
        let dev_id = device_id.to_owned();
        let ctrl_for_task = controller.clone();
        let stale = {
            let mut st = self.state.lock().await;
            match st.sessions.get_mut(device_id) {
                Some(active) if active.generation == expected_gen && active.calling.is_none() => {
                    let task = tokio::spawn(watch_call_state(daemon, dev_id, ctrl_for_task, rx));
                    active.calling = Some(controller);
                    active.calling_task = Some(task.abort_handle());
                    None
                }
                _ => Some(controller),
            }
        };
        if let Some(ctrl) = stale {
            ctrl.stop().await;
            return Ok(());
        }
        self.emit_sessions_state().await;
        Ok(())
    }

    /// Hold any active voice calls on devices other than `except_device_id` so PipeWire
    /// voice streams never overlap when answering, unholding, or dialing on another device.
    pub(crate) async fn hold_other_active_calls(&self, except_device_id: &str) {
        let others: Vec<(String, CallController)> = {
            let st = self.state.lock().await;
            st.sessions
                .iter()
                .filter(|(id, _)| id.as_str() != except_device_id)
                .filter_map(|(id, a)| {
                    let ctrl = a.calling.as_ref()?;
                    let is_active = ctrl.current().is_some_and(|c| c.phase == CallPhase::Active);
                    is_active.then(|| (id.clone(), ctrl.clone()))
                })
                .collect()
        };
        for (other_id, ctrl) in others {
            if let Err(err) = ctrl.hold().await {
                tracing::warn!(
                    "[hyperclixd] failed to hold active call on `{other_id}` before switching to `{except_device_id}`: {err:#}"
                );
            }
        }
    }

    pub(crate) async fn answer_call_for(&self, device_id: &str) -> anyhow::Result<()> {
        let target = self
            .state
            .lock()
            .await
            .sessions
            .get(device_id)
            .and_then(|a| a.calling.clone())
            .ok_or_else(|| {
                anyhow::anyhow!("cross-device calling is not enabled for `{device_id}`")
            })?;
        self.hold_other_active_calls(device_id).await;
        target.answer().await
    }
}

async fn watch_call_state(
    daemon: HyperClixDaemon,
    device_id: String,
    controller: CallController,
    mut rx: tokio::sync::watch::Receiver<Option<CallSnapshot>>,
) {
    let mut last_ring_key: Option<String> = None;
    while rx.changed().await.is_ok() {
        let snap = rx.borrow_and_update().clone();
        let dto = snap.as_ref().map(|c| call_snapshot_to_dto(&device_id, c));
        daemon.emit_call_state(&device_id, dto).await;
        if let Some(call) = snap.as_ref()
            && call.phase == CallPhase::Ringing
        {
            let key = format!(
                "{}:{}",
                call.number,
                call.contact_name.as_deref().unwrap_or("")
            );
            if last_ring_key.as_deref() != Some(key.as_str()) {
                last_ring_key = Some(key);
                let locale = daemon.state.lock().await.language.clone();
                let caller = call
                    .contact_name
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| call.number.clone());
                crate::notify::spawn_incoming_call(
                    locale,
                    device_id.clone(),
                    caller,
                    call.host_device_name.clone(),
                    controller.clone(),
                    daemon.clone(),
                );
            }
        } else {
            last_ring_key = None;
        }
    }
}

pub(crate) fn call_snapshot_to_dto(device_id: &str, call: &CallSnapshot) -> ActiveCallDto {
    ActiveCallDto {
        device_id: device_id.to_owned(),
        number: call.number.clone(),
        contact_name: call.contact_name.clone(),
        host_device_name: call.host_device_name.clone(),
        phase: match call.phase {
            CallPhase::Ringing => "ringing",
            CallPhase::Dialing => "dialing",
            CallPhase::Active => "active",
            CallPhase::Holding => "holding",
        }
        .into(),
        direction: match call.direction {
            CallDirection::Incoming => "incoming",
            CallDirection::Outgoing => "outgoing",
            CallDirection::Transferred => "transferred",
        }
        .into(),
        connected_at_ms: call.connected_at_ms,
        mic_muted: call.mic_muted,
    }
}

pub(crate) fn is_peer_short_id(id: &str) -> bool {
    let s = id.trim();
    s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn adv_short_id(device: &BleDevice) -> Option<String> {
    (device.advertisement.advertising_id != 0)
        .then(|| format!("{:08X}", device.advertisement.advertising_id))
}

fn is_generic_ble_name(name: &str) -> bool {
    let s = name.trim();
    s.is_empty() || s.eq_ignore_ascii_case("Xiaomi Device") || hyperclix_ipc::mac::is_valid(s)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NameMatch {
    Exact,
    TruncatedPrefix,
}

fn match_ble_name(ble_name: &str, saved_name: &str) -> Option<NameMatch> {
    let ble = ble_name.trim();
    let saved = saved_name.trim();
    if is_generic_ble_name(ble) || is_generic_ble_name(saved) {
        return None;
    }
    if ble.eq_ignore_ascii_case(saved) {
        return Some(NameMatch::Exact);
    }
    if (6..=15).contains(&ble.len())
        && saved.len() > ble.len()
        && saved.to_lowercase().starts_with(&ble.to_lowercase())
    {
        return Some(NameMatch::TruncatedPrefix);
    }
    None
}

fn is_eligible_rotated_candidate(
    device: &BleDevice,
    saved: &SavedDeviceConfig,
    old_mac: &str,
    ctx: &RotationMatchContext,
) -> bool {
    if device.advertisement.same_account != Some(true) {
        return false;
    }
    let addr = device.address.trim();
    if addr.is_empty() || addr.eq_ignore_ascii_case(old_mac.trim()) {
        return false;
    }
    let addr_upper = addr.to_ascii_uppercase();
    if ctx.connected_ble.contains(&addr_upper) {
        return false;
    }
    let adv_id = adv_short_id(device);
    if adv_id
        .as_deref()
        .is_some_and(|id| ctx.connected_ids.contains(id))
    {
        return false;
    }
    if ctx.other_saved.iter().any(|other| {
        other
            .ble_address
            .as_deref()
            .is_some_and(|a| a.trim().eq_ignore_ascii_case(addr))
            || adv_id
                .as_deref()
                .is_some_and(|id| other.device_id.trim().eq_ignore_ascii_case(id))
    }) {
        return false;
    }
    saved.device_type == 0
        || device.advertisement.device_type == 0
        || u32::from(device.advertisement.device_type) == saved.device_type
}

fn find_rotated_ble_device_tier1<'a>(
    devices: &'a [BleDevice],
    saved: &SavedDeviceConfig,
    old_mac: &str,
    ctx: &RotationMatchContext,
) -> Option<&'a BleDevice> {
    if !is_peer_short_id(&saved.device_id) {
        return None;
    }
    let expected = saved.device_id.trim();
    devices
        .iter()
        .filter(|d| is_eligible_rotated_candidate(d, saved, old_mac, ctx))
        .filter(|d| {
            adv_short_id(d)
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(expected))
        })
        .max_by_key(|d| d.rssi.unwrap_or(i16::MIN))
}

/// Match a freshly scanned same-account BLE device whose random MAC rotated away from `old_mac`.
/// Priority:
/// 1. Exact 8-hex `advertising_id` == `saved.device_id`.
/// 2. Unique exact non-generic name match.
/// 3. Unique 15-byte UTF-8 BLE truncated name prefix match.
/// 4. Single unambiguous same-type candidate (excluding candidates claimed by other saved devices);
///    before `old_mac` fails, only used when BLE or saved name is generic/missing.
pub(crate) fn find_rotated_ble_device<'a>(
    devices: &'a [BleDevice],
    saved: &SavedDeviceConfig,
    old_mac: &str,
    ctx: &RotationMatchContext,
    allow_renamed_type_fallback: bool,
) -> Option<&'a BleDevice> {
    if let Some(tier1) = find_rotated_ble_device_tier1(devices, saved, old_mac, ctx) {
        return Some(tier1);
    }

    let mut eligible: Vec<&BleDevice> = devices
        .iter()
        .filter(|d| is_eligible_rotated_candidate(d, saved, old_mac, ctx))
        .collect();
    eligible.sort_by_key(|d| std::cmp::Reverse(d.rssi.unwrap_or(i16::MIN)));

    let exact_names: Vec<&BleDevice> = eligible
        .iter()
        .copied()
        .filter(|d| match_ble_name(&d.name, &saved.name) == Some(NameMatch::Exact))
        .collect();
    if exact_names.len() == 1 {
        return Some(exact_names[0]);
    }

    let prefix_names: Vec<&BleDevice> = eligible
        .iter()
        .copied()
        .filter(|d| match_ble_name(&d.name, &saved.name) == Some(NameMatch::TruncatedPrefix))
        .collect();
    if prefix_names.len() == 1 {
        return Some(prefix_names[0]);
    }

    if saved.device_type != 0 {
        let typed: Vec<&BleDevice> = eligible
            .into_iter()
            .filter(|d| {
                u32::from(d.advertisement.device_type) == saved.device_type
                    && !(match_ble_name(&d.name, &saved.name).is_none()
                        && ctx
                            .other_saved
                            .iter()
                            .any(|other| match_ble_name(&d.name, &other.name).is_some()))
            })
            .collect();
        if typed.len() == 1 {
            let candidate = typed[0];
            if allow_renamed_type_fallback
                || is_generic_ble_name(&candidate.name)
                || is_generic_ble_name(&saved.name)
            {
                return Some(candidate);
            }
        }
    }
    None
}
