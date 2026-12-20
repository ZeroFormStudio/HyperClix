//! BLE resolution, clipboard sync, and app relay state transitions.

use super::{HyperClixDaemon, wait_cancelled};
use crate::clipboard_bridge::ClipboardBridge;
use hyperclix_core::{
    Account,
    calling::{CallController, CallDirection, CallPhase, CallSnapshot},
    clipboard::Clipboard,
    paths,
    proximity::{BleDevice, NearbyOptions, NearbyScanner},
    relay::RelayEvent,
};
use hyperclix_ipc::{ActiveCallDto, ClipboardHistoryEntry, RelayEventDto};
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
        if *cancelled.borrow() {
            return Err(zbus::fdo::Error::Failed("connection cancelled".into()));
        }

        let lookup = tokio::select! {
            biased;
            _ = wait_cancelled(cancelled) => {
                return Err(zbus::fdo::Error::Failed("connection cancelled".into()));
            }
            res = NearbyScanner::lookup_bluez_device(account, target) => res,
        };
        match lookup {
            Ok(Some(device)) => {
                self.state
                    .lock()
                    .await
                    .ble_cache
                    .insert(device.address.clone(), device.clone());
                return Ok(device);
            }
            Ok(None) => {}
            Err(err) => {
                tracing::debug!("[hyperclixd] BlueZ cache lookup for {target} failed: {err:#}");
            }
        }
        if *cancelled.borrow() {
            return Err(zbus::fdo::Error::Failed("connection cancelled".into()));
        }

        // Short cancellable scan fallback so BlueZ discovers `AddressType` if the phone
        // is currently advertising (e.g. after reboot or BlueZ restart).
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
            let mut was_cancelled = false;
            while matched.is_none() {
                tokio::select! {
                    biased;
                    _ = wait_cancelled(cancelled) => {
                        was_cancelled = true;
                        break;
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
            if was_cancelled || *cancelled.borrow() {
                return Err(zbus::fdo::Error::Failed("connection cancelled".into()));
            }
            if !live_devices.is_empty() {
                let mut st = self.state.lock().await;
                for d in live_devices {
                    st.ble_cache.insert(d.address.clone(), d);
                }
            }
            if let Some(device) = matched {
                return Ok(device);
            }
            // Check BlueZ cache once more right after stopping discovery.
            if let Ok(Some(device)) = NearbyScanner::lookup_bluez_device(account, target).await {
                self.state
                    .lock()
                    .await
                    .ble_cache
                    .insert(device.address.clone(), device.clone());
                return Ok(device);
            }
        }

        if *cancelled.borrow() {
            return Err(zbus::fdo::Error::Failed("connection cancelled".into()));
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

    pub(crate) async fn apply_clipboard_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        if !enabled {
            let (clip, bridge) = {
                let mut st = self.state.lock().await;
                match st.active.as_mut() {
                    Some(active) => (active.clipboard.take(), active.clipboard_bridge.take()),
                    None => (None, None),
                }
            };
            if let Some(bridge) = bridge {
                bridge.stop().await;
            }
            if let Some(clip) = clip {
                let _ = clip.close().await;
            }
            self.emit_session_state().await;
            return Ok(());
        }
        let (session, expected_session_id) = {
            let st = self.state.lock().await;
            let active = st
                .active
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("not connected to phone"))?;
            if active.clipboard.is_some() {
                return Ok(());
            }
            let session = active
                .session
                .clone()
                .ok_or_else(|| anyhow::anyhow!("not connected to phone"))?;
            (session, st.session_id)
        };
        let cache = paths::clipboard_cache_dir();
        let clip = Clipboard::open_with_cache(&session, &cache).await?;
        let native = ClipboardBridge::prepare_native(self).await;
        let stale = {
            let mut st = self.state.lock().await;
            let session_id = st.session_id;
            match st.active.as_mut() {
                Some(active) if session_id == expected_session_id && active.clipboard.is_none() => {
                    let bridge = ClipboardBridge::spawn(clip.clone(), native, self.clone(), cache);
                    active.clipboard = Some(clip);
                    active.clipboard_bridge = Some(bridge);
                    None
                }
                _ => Some((clip, native)),
            }
        };
        if let Some((clip, native)) = stale {
            if let Some(mon) = native {
                let _ = mon.stop().await;
            }
            let _ = clip.close().await;
            return Ok(());
        }
        self.emit_session_state().await;
        Ok(())
    }

    pub(crate) async fn apply_relay_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        if !enabled {
            let (relay, task) = {
                let mut st = self.state.lock().await;
                match st.active.as_mut() {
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
            self.emit_session_state().await;
            return Ok(());
        }
        let (session, expected_session_id) = {
            let st = self.state.lock().await;
            let active = st
                .active
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("not connected to phone"))?;
            if active.relay.is_some() {
                return Ok(());
            }
            let session = active
                .session
                .clone()
                .ok_or_else(|| anyhow::anyhow!("not connected to phone"))?;
            (session, st.session_id)
        };
        let monitor = session.relay_monitor().await?;
        let mut rx = monitor.subscribe();
        let daemon = self.clone();
        let stale = {
            let mut st = self.state.lock().await;
            let session_id = st.session_id;
            match st.active.as_mut() {
                Some(active) if session_id == expected_session_id && active.relay.is_none() => {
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
                            let dto = match ev {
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
                            if let Ok(json) = serde_json::to_string(&dto)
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
                            st.active.as_mut().and_then(|active| {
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
                            daemon.emit_session_state().await;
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
        self.emit_session_state().await;
        Ok(())
    }

    pub(crate) async fn apply_calling_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        if !enabled {
            let (calling, task) = {
                let mut st = self.state.lock().await;
                match st.active.as_mut() {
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
            if let Some(em) = self.emitter() {
                let _ = HyperClixDaemon::call_state_changed(&em, "null").await;
            }
            self.emit_session_state().await;
            return Ok(());
        }

        let (session, expected_session_id) = {
            let st = self.state.lock().await;
            let active = st
                .active
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("not connected to phone"))?;
            if active.calling.is_some() {
                return Ok(());
            }
            let session = active
                .session
                .clone()
                .ok_or_else(|| anyhow::anyhow!("not connected to phone"))?;
            (session, st.session_id)
        };

        let controller = CallController::start(&session).await?;
        let rx = controller.subscribe();
        let daemon = self.clone();
        let ctrl_for_task = controller.clone();
        let stale = {
            let mut st = self.state.lock().await;
            let session_id = st.session_id;
            match st.active.as_mut() {
                Some(active) if session_id == expected_session_id && active.calling.is_none() => {
                    let task = tokio::spawn(watch_call_state(daemon, ctrl_for_task, rx));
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
        self.emit_session_state().await;
        Ok(())
    }
}

async fn watch_call_state(
    daemon: HyperClixDaemon,
    controller: CallController,
    mut rx: tokio::sync::watch::Receiver<Option<CallSnapshot>>,
) {
    let mut last_ring_key: Option<String> = None;
    while rx.changed().await.is_ok() {
        let snap = rx.borrow_and_update().clone();
        let dto = snap.as_ref().map(call_snapshot_to_dto);
        if let Ok(json) = serde_json::to_string(&dto)
            && let Some(em) = daemon.emitter()
        {
            let _ = HyperClixDaemon::call_state_changed(&em, &json).await;
        }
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

pub(crate) fn call_snapshot_to_dto(call: &CallSnapshot) -> ActiveCallDto {
    ActiveCallDto {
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
