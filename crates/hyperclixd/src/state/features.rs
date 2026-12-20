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
use hyperclix_ipc::{ActiveCallDto, ClipboardHistoryEntry, RelayEventDto, RelaySignalDto};
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

const MAX_CLIPBOARD_HISTORY: usize = 30;

impl HyperClixDaemon {
    /// Resolve a `BleDevice` by MAC address for one-click reconnect:
    /// 1. Check in-memory `ble_cache` (case-insensitive).
    /// 2. Query BlueZ `GetManagedObjects` without scanning (fast, preserves `AddressType`).
    /// 3. Short cancellable BLE scan (up to 4s, exiting early as soon as the MAC appears).
    /// 4. Fall back to a minimal `BleDevice::from_address` constructed from the MAC.
    pub(crate) async fn resolve_ble_device(
        &self,
        account: &Account,
        ble_address: &str,
        cancelled: &mut watch::Receiver<bool>,
    ) -> zbus::fdo::Result<BleDevice> {
        let target = ble_address.trim();
        if !hyperclix_ipc::mac::is_valid(target) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "invalid Bluetooth MAC address: {ble_address}"
            )));
        }
        {
            let st = self.state.lock().await;
            if let Some(device) = st.ble_cache.get(target).cloned().or_else(|| {
                st.ble_cache
                    .values()
                    .find(|d| d.address.eq_ignore_ascii_case(target))
                    .cloned()
            }) {
                return Ok(device);
            }
        }
        let lookup = tokio::select! {
            biased;
            _ = wait_cancelled(cancelled) => {
                return Err(zbus::fdo::Error::Failed("connection cancelled".into()));
            }
            res = NearbyScanner::lookup_bluez_device(account, target) => res,
        };
        if let Ok(Some(device)) = lookup {
            self.state
                .lock()
                .await
                .ble_cache
                .insert(device.address.clone(), device.clone());
            return Ok(device);
        }

        let opts = NearbyOptions {
            adapter: None,
            duration: Duration::from_secs(4),
        };
        let started = tokio::select! {
            biased;
            _ = wait_cancelled(cancelled) => {
                return Err(zbus::fdo::Error::Failed("connection cancelled".into()));
            }
            res = NearbyScanner::start(account, opts) => res,
        };
        if let Ok(scanner) = started {
            let mut rx = scanner.subscribe();
            let mut matched = rx
                .borrow()
                .iter()
                .find(|d| d.address.eq_ignore_ascii_case(target))
                .cloned();
            let wait = tokio::time::sleep(Duration::from_secs(4));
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
                        matched = rx
                            .borrow()
                            .iter()
                            .find(|d| d.address.eq_ignore_ascii_case(target))
                            .cloned();
                    }
                }
            }
            let live_devices = scanner.devices();
            let _ = scanner.close().await;
            if !live_devices.is_empty() {
                let mut st = self.state.lock().await;
                for d in live_devices {
                    st.ble_cache.insert(d.address.clone(), d);
                }
            }
            if let Some(device) = matched {
                return Ok(device);
            }
        }

        tracing::info!(
            "[hyperclixd] BLE device {target} not in cache/BlueZ; using minimal MAC record for direct L2CAP connect"
        );
        Ok(BleDevice::from_address(target, ""))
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
