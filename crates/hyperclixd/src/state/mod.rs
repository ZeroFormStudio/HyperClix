//! Daemon state and core accessors for native multi-device sessions.

mod features;
mod session;
#[cfg(test)]
mod tests;

pub(crate) use features::call_snapshot_to_dto;
#[cfg(test)]
pub(crate) use features::{RotationMatchContext, find_rotated_ble_device};
pub(crate) use session::transfer_event_to_dto;

use crate::{clipboard::ClipboardHub, i18n, notify::NotificationHub, tray::HyperClixTray};
use hyperclix_core::{
    Account, Session,
    calling::CallController,
    camera::CameraPreview,
    clipboard::Clipboard,
    desktop::Screen,
    mishare::{TransferEvent, TransferTask},
    paths,
    proximity::BleDevice,
    relay::RelayMonitor,
};
use hyperclix_ipc::{
    ActiveCallDto, CallStateSignalDto, ClipboardHistoryEntry, DAEMON_OBJECT_PATH, DaemonErrorDto,
    DaemonSettings, SessionSummary, TransferSignalDto,
};
use hyperclix_media::WfdBridge;
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, watch},
    task::AbortHandle,
};
use zbus::{Connection, object_server::SignalEmitter};

pub(crate) struct ActiveScreen {
    pub screen: Screen,
    pub bridge: WfdBridge,
    pub audio_task: AbortHandle,
    pub watcher_task: AbortHandle,
}

pub(crate) struct ActiveCamera {
    pub preview: Arc<CameraPreview>,
    pub bridge: WfdBridge,
    pub watcher_task: AbortHandle,
}

pub(crate) struct ActiveSession {
    pub device_id: String,
    pub generation: u64,
    pub session: Option<Session>,
    pub local_device_name: String,
    pub display_name: String,
    pub device_type: u32,
    pub account_id: String,
    pub ble_address: Option<String>,
    pub clipboard: Option<Clipboard>,
    pub relay: Option<RelayMonitor>,
    pub relay_task: Option<(AbortHandle, Arc<()>)>,
    pub calling: Option<CallController>,
    pub calling_task: Option<AbortHandle>,
    pub receiver_stop: Option<watch::Sender<bool>>,
    pub session_watcher: Option<AbortHandle>,
    pub transfers: BTreeMap<String, TransferTask>,
    pub screens: BTreeMap<String, ActiveScreen>,
    pub closing_screens: BTreeMap<String, watch::Receiver<bool>>,
    pub cameras: BTreeMap<String, ActiveCamera>,
}

pub(crate) struct ActiveSessionInit {
    pub device_id: String,
    pub generation: u64,
    pub session: Session,
    pub local_device_name: String,
    pub ble_address: Option<String>,
    pub receiver_stop: watch::Sender<bool>,
    pub session_watcher: AbortHandle,
}

impl ActiveSession {
    pub(crate) fn new(init: ActiveSessionInit) -> Self {
        let display_name = init.session.peer_display_name();
        let device_type = init.session.peer_device_type();
        let account_id = init.session.account().account_key();
        Self {
            device_id: init.device_id,
            generation: init.generation,
            session: Some(init.session),
            local_device_name: init.local_device_name,
            display_name,
            device_type,
            account_id,
            ble_address: init.ble_address,
            clipboard: None,
            relay: None,
            relay_task: None,
            calling: None,
            calling_task: None,
            receiver_stop: Some(init.receiver_stop),
            session_watcher: Some(init.session_watcher),
            transfers: BTreeMap::new(),
            screens: BTreeMap::new(),
            closing_screens: BTreeMap::new(),
            cameras: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn detached_for_test(
        device_id: impl Into<String>,
        generation: u64,
        receiver_stop: watch::Sender<bool>,
        session_watcher: AbortHandle,
    ) -> Self {
        let device_id = device_id.into();
        Self {
            display_name: device_id.clone(),
            device_id,
            generation,
            session: None,
            local_device_name: String::new(),
            device_type: 1,
            account_id: "test-account".into(),
            ble_address: None,
            clipboard: None,
            relay: None,
            relay_task: None,
            calling: None,
            calling_task: None,
            receiver_stop: Some(receiver_stop),
            session_watcher: Some(session_watcher),
            transfers: BTreeMap::new(),
            screens: BTreeMap::new(),
            closing_screens: BTreeMap::new(),
            cameras: BTreeMap::new(),
        }
    }

    pub(crate) fn live_display_name(&self) -> String {
        self.session
            .as_ref()
            .map(Session::peer_display_name)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| self.display_name.clone())
    }

    pub(crate) fn summary(&self) -> Option<SessionSummary> {
        let session = self.session.as_ref()?;
        let display_name = self.live_display_name();
        let device_type = match session.peer_device_type() {
            0 => self.device_type,
            t => t,
        };
        Some(SessionSummary {
            device_id: self.device_id.clone(),
            display_name,
            device_type,
            account_id: self.account_id.clone(),
            ble_address: self.ble_address.clone(),
            state: session.state().to_string(),
            link_kind: session.link_kind().map(|k| format!("{k:?}")),
            local_ip: (!session.local_ip().is_unspecified()).then(|| session.local_ip()),
            peer_ip: (!session.peer_ip().is_unspecified()).then(|| session.peer_ip()),
            peer_port: session.peer_port(),
            clipboard_enabled: self.clipboard.is_some(),
            relay_enabled: self.relay.is_some(),
            calling_enabled: self.calling.is_some(),
            supports_calling: session.peer_supports_calling(),
        })
    }

    /// Stop all background tasks and close every resource owned by this session.
    pub(crate) async fn close(self, clipboard_hub: Option<&ClipboardHub>) {
        if let Some(hub) = clipboard_hub {
            hub.detach(&self.device_id).await;
        }
        if let Some(stop) = self.receiver_stop {
            stop.send_replace(true);
        }
        if let Some(task) = self.session_watcher {
            task.abort();
        }
        if let Some((task, _)) = self.relay_task {
            task.abort();
        }
        if let Some(task) = self.calling_task {
            task.abort();
        }
        for task in self.transfers.values() {
            task.cancel();
        }
        for (_, active) in self.screens {
            active.audio_task.abort();
            active.watcher_task.abort();
            let _ = active.bridge.close().await;
            let _ = active.screen.close().await;
        }
        for (_, active) in self.cameras {
            active.watcher_task.abort();
            let _ = active.bridge.close().await;
            let _ = active.preview.close().await;
        }
        if let Some(clip) = self.clipboard {
            let _ = clip.close().await;
        }
        if let Some(relay) = self.relay {
            relay.close().await;
        }
        if let Some(calling) = self.calling {
            calling.stop().await;
        }
        if let Some(session) = self.session {
            let _ = session.close().await;
        }
    }
}

pub(crate) struct CachedBleDevice {
    pub device: BleDevice,
    pub seen_at: Instant,
}

pub(crate) struct PendingConnect {
    pub seq: u64,
    pub cancel: watch::Sender<bool>,
}

pub(crate) struct DaemonState {
    pub account: Option<Account>,
    pub ble_cache: BTreeMap<String, CachedBleDevice>,
    pub sessions: BTreeMap<String, ActiveSession>,
    pub next_session_gen: u64,
    pub pending_connects: BTreeMap<String, PendingConnect>,
    pub connect_seq: u64,
    pub ble_connect_lock: Arc<Mutex<()>>,
    pub clipboard_hub: Option<ClipboardHub>,
    pub notification_hub: Option<NotificationHub>,
    pub receive: watch::Sender<ReceiveSettings>,
    pub settings: DaemonSettings,
    pub language: String,
    pub startup_reconnect_stop: watch::Sender<bool>,
    pub shutdown_tx: watch::Sender<bool>,
    pub tray: Option<ksni::Handle<HyperClixTray>>,
    pub clipboard_history: VecDeque<ClipboardHistoryEntry>,
    pub login_gen: u64,
    pub login_task: Option<AbortHandle>,
    pub login_staging: Option<PathBuf>,
    pub log_relay: hyperclix_ipc::logging::LiveLogRelay,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReceiveSettings {
    pub dir: PathBuf,
    pub flat: bool,
}

pub(crate) fn load_daemon_settings_from(path: &std::path::Path) -> DaemonSettings {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return DaemonSettings::default(),
        Err(err) => {
            tracing::warn!(
                "[hyperclixd] failed to read daemon settings {}: {err}; using defaults",
                path.display()
            );
            return DaemonSettings::default();
        }
    };
    match serde_json::from_str::<DaemonSettings>(&raw) {
        Ok(settings) => settings.normalized(),
        Err(err) => {
            tracing::warn!(
                "[hyperclixd] failed to parse daemon settings {}: {err}; using defaults",
                path.display()
            );
            DaemonSettings::default()
        }
    }
}

pub(crate) fn resolve_received_dir(raw: &str) -> anyhow::Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(paths::received_dir());
    }
    paths::expand_user_path(trimmed)
}

impl DaemonState {
    pub(crate) fn new(account: Option<Account>) -> (Self, watch::Receiver<bool>) {
        let cfg = load_daemon_settings_from(&paths::config_path());
        let received_dir = resolve_received_dir(&cfg.received_dir).unwrap_or_else(|err| {
            tracing::warn!(
                "[hyperclixd] ignoring invalid received_dir `{}` in config: {err:#}",
                cfg.received_dir
            );
            paths::received_dir()
        });
        let (receive, _) = watch::channel(ReceiveSettings {
            dir: received_dir,
            flat: cfg.received_flat,
        });
        let (startup_reconnect_stop, _) = watch::channel(false);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let language = i18n::resolve_locale(&cfg.language);
        (
            Self {
                account,
                ble_cache: BTreeMap::new(),
                sessions: BTreeMap::new(),
                next_session_gen: 0,
                pending_connects: BTreeMap::new(),
                connect_seq: 0,
                ble_connect_lock: Arc::new(Mutex::new(())),
                clipboard_hub: None,
                notification_hub: None,
                receive,
                settings: cfg,
                language,
                startup_reconnect_stop,
                shutdown_tx,
                tray: None,
                clipboard_history: VecDeque::new(),
                login_gen: 0,
                login_task: None,
                login_staging: None,
                log_relay: hyperclix_ipc::logging::LiveLogRelay::new("daemon", 1000, 1024).0,
            },
            shutdown_rx,
        )
    }

    pub(crate) fn session_by_id(&self, device_id: &str) -> Option<&Session> {
        self.sessions
            .get(device_id)
            .and_then(|a| a.session.as_ref())
    }

    pub(crate) fn alloc_generation(&mut self) -> u64 {
        self.next_session_gen = self.next_session_gen.wrapping_add(1);
        self.next_session_gen
    }

    /// Atomically detach a single session if `expected_gen` is `None` or matches its generation.
    pub(crate) fn take_session_if(
        &mut self,
        device_id: &str,
        expected_gen: Option<u64>,
    ) -> Option<ActiveSession> {
        if let Some(expected) = expected_gen {
            let current = self.sessions.get(device_id)?;
            if current.generation != expected {
                return None;
            }
        }
        self.sessions.remove(device_id)
    }

    /// Detach all active sessions (e.g. DisconnectAll, account switch, or daemon shutdown).
    pub(crate) fn take_all_sessions(&mut self) -> Vec<ActiveSession> {
        std::mem::take(&mut self.sessions).into_values().collect()
    }

    pub(crate) fn remove_pending_connect(&mut self, target_key: &str, seq: u64) {
        if self
            .pending_connects
            .get(target_key)
            .is_some_and(|p| p.seq == seq)
        {
            self.pending_connects.remove(target_key);
        }
    }

    pub(crate) fn cache_ble_device(&mut self, device: BleDevice) {
        let key = device.address.trim().to_ascii_uppercase();
        if !key.is_empty() {
            self.ble_cache.insert(
                key,
                CachedBleDevice {
                    device,
                    seen_at: Instant::now(),
                },
            );
        }
    }

    pub(crate) fn cached_ble_device(&self, ble_address: &str, ttl: Duration) -> Option<BleDevice> {
        let key = ble_address.trim().to_ascii_uppercase();
        let entry = self.ble_cache.get(&key)?;
        (entry.seen_at.elapsed() <= ttl).then(|| entry.device.clone())
    }

    pub(crate) fn evict_ble_cache(&mut self, ble_address: &str) {
        let key = ble_address.trim().to_ascii_uppercase();
        self.ble_cache.remove(&key);
    }
}

/// RAII guard for a per-target in-flight connection/upgrade attempt so `pending_connects`
/// is cleared on completion, early return, or cancellation without clobbering newer attempts.
pub(crate) struct ConnectGuard {
    state: Arc<Mutex<DaemonState>>,
    target_key: String,
    seq: u64,
    cleared: bool,
}

impl ConnectGuard {
    pub(crate) fn target_key(&self) -> &str {
        &self.target_key
    }

    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }

    pub(crate) async fn finish(mut self) {
        self.cleared = true;
        self.state
            .lock()
            .await
            .remove_pending_connect(&self.target_key, self.seq);
    }
}

impl Drop for ConnectGuard {
    fn drop(&mut self) {
        if self.cleared {
            return;
        }
        if let Ok(mut st) = self.state.try_lock() {
            st.remove_pending_connect(&self.target_key, self.seq);
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let state = self.state.clone();
            let target_key = self.target_key.clone();
            let seq = self.seq;
            handle.spawn(async move {
                state.lock().await.remove_pending_connect(&target_key, seq);
            });
        }
    }
}

/// Resolves once `cancelled` observes `true`.
pub(crate) async fn wait_cancelled(cancelled: &mut watch::Receiver<bool>) {
    if *cancelled.borrow_and_update() {
        return;
    }
    loop {
        if cancelled.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        if *cancelled.borrow_and_update() {
            return;
        }
    }
}

#[derive(Clone)]
pub(crate) struct HyperClixDaemon {
    pub state: Arc<Mutex<DaemonState>>,
    pub bus: Connection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConnectOrigin {
    Manual,
    StartupReconnect,
}

pub(crate) async fn begin_connect_attempt(
    state: &Arc<Mutex<DaemonState>>,
    target_key: impl Into<String>,
    origin: ConnectOrigin,
) -> Option<(ConnectGuard, watch::Receiver<bool>)> {
    let target_key = target_key.into();
    let (tx, rx) = watch::channel(false);
    let seq = {
        let mut st = state.lock().await;
        match origin {
            ConnectOrigin::Manual => {
                if let Some(prev) = st.pending_connects.remove(&target_key) {
                    prev.cancel.send_replace(true);
                }
            }
            ConnectOrigin::StartupReconnect => {
                if *st.startup_reconnect_stop.borrow()
                    || st.pending_connects.contains_key(&target_key)
                {
                    return None;
                }
            }
        }
        st.connect_seq = st.connect_seq.wrapping_add(1);
        let seq = st.connect_seq;
        st.pending_connects
            .insert(target_key.clone(), PendingConnect { seq, cancel: tx });
        seq
    };
    Some((
        ConnectGuard {
            state: state.clone(),
            target_key,
            seq,
            cleared: false,
        },
        rx,
    ))
}

impl HyperClixDaemon {
    /// Register a new active connection or upgrade attempt scoped to `target_key`.
    pub(crate) async fn begin_connect(
        &self,
        target_key: impl Into<String>,
        origin: ConnectOrigin,
    ) -> zbus::fdo::Result<(ConnectGuard, watch::Receiver<bool>)> {
        begin_connect_attempt(&self.state, target_key, origin)
            .await
            .ok_or_else(|| zbus::fdo::Error::Failed("connection cancelled".into()))
    }

    pub(crate) async fn clipboard_hub(&self) -> ClipboardHub {
        let mut st = self.state.lock().await;
        if let Some(hub) = st.clipboard_hub.as_ref() {
            return hub.clone();
        }
        let hub = ClipboardHub::spawn(self.clone());
        st.clipboard_hub = Some(hub.clone());
        hub
    }

    pub(crate) async fn notification_hub(&self) -> NotificationHub {
        let mut st = self.state.lock().await;
        if let Some(hub) = st.notification_hub.as_ref()
            && !hub.is_closed()
        {
            return hub.clone();
        }
        let hub = NotificationHub::spawn(self.bus.clone());
        st.notification_hub = Some(hub.clone());
        hub
    }

    /// Stop background startup auto-reconnect without affecting active sessions.
    pub(crate) async fn stop_startup_reconnect(&self) {
        self.state
            .lock()
            .await
            .startup_reconnect_stop
            .send_replace(true);
    }

    /// Cancel an in-flight connection/upgrade attempt. Empty `target` cancels all in-flight attempts.
    pub(crate) async fn cancel_connect_attempt(&self, target: &str) {
        let target = target.trim();
        let mut st = self.state.lock().await;
        if target.is_empty() {
            st.startup_reconnect_stop.send_replace(true);
            for (_, pending) in std::mem::take(&mut st.pending_connects) {
                pending.cancel.send_replace(true);
            }
            return;
        }
        if let Some(pending) = st.pending_connects.remove(target) {
            pending.cancel.send_replace(true);
            return;
        }
        let matching_keys: Vec<String> = st
            .pending_connects
            .keys()
            .filter(|k| k.ends_with(target) || k.eq_ignore_ascii_case(target))
            .cloned()
            .collect();
        for key in matching_keys {
            if let Some(pending) = st.pending_connects.remove(&key) {
                pending.cancel.send_replace(true);
            }
        }
    }

    pub(crate) async fn cleanup_login(&self) {
        let staging = {
            let mut st = self.state.lock().await;
            st.login_gen = st.login_gen.wrapping_add(1);
            if let Some(task) = st.login_task.take() {
                task.abort();
            }
            st.login_staging.take()
        };
        if let Some(dir) = staging {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
    }

    pub(crate) async fn require_session(&self, device_id: &str) -> zbus::fdo::Result<Session> {
        self.state
            .lock()
            .await
            .session_by_id(device_id)
            .cloned()
            .ok_or_else(|| {
                zbus::fdo::Error::Failed(format!("device `{device_id}` is not connected"))
            })
    }

    pub(crate) async fn require_session_ctx(
        &self,
        device_id: &str,
    ) -> zbus::fdo::Result<(Session, u64, String)> {
        let st = self.state.lock().await;
        let active = st.sessions.get(device_id).ok_or_else(|| {
            zbus::fdo::Error::Failed(format!("device `{device_id}` is not connected"))
        })?;
        let session = active.session.clone().ok_or_else(|| {
            zbus::fdo::Error::Failed(format!("device `{device_id}` is not connected"))
        })?;
        let display_name = active.live_display_name();
        Ok((session, active.generation, display_name))
    }

    pub(crate) fn emitter(&self) -> Option<SignalEmitter<'_>> {
        SignalEmitter::new(&self.bus, DAEMON_OBJECT_PATH).ok()
    }

    pub(crate) async fn emit_call_state(&self, device_id: &str, call: Option<ActiveCallDto>) {
        let signal = CallStateSignalDto {
            device_id: device_id.to_owned(),
            call,
        };
        if let Ok(json) = serde_json::to_string(&signal)
            && let Some(em) = self.emitter()
        {
            let _ = Self::call_state_changed(&em, &json).await;
        }
    }

    pub(crate) async fn emit_transfer_signal(
        &self,
        device_id: &str,
        device_name: &str,
        transfer_id: &str,
        direction: &str,
        ev: &TransferEvent,
    ) {
        let signal = TransferSignalDto {
            device_id: device_id.to_owned(),
            device_name: device_name.to_owned(),
            transfer_id: transfer_id.to_owned(),
            direction: direction.to_owned(),
            event: transfer_event_to_dto(ev),
        };
        if let Ok(json) = serde_json::to_string(&signal)
            && let Some(em) = self.emitter()
        {
            let _ = Self::transfer_event(&em, &json).await;
        }
    }

    pub(crate) fn emit_phase(&self, msg: &str) {
        tracing::info!(target: "phase", "{msg}");
    }

    pub(crate) async fn emit_error(&self, device_id: Option<&str>, msg: &str) {
        if let Some(dev) = device_id {
            tracing::error!(target: "daemon", "[{dev}] {msg}");
        } else {
            tracing::error!(target: "daemon", "{msg}");
        }
        let dto = DaemonErrorDto {
            device_id: device_id.map(str::to_owned),
            message: msg.to_owned(),
        };
        if let Ok(json) = serde_json::to_string(&dto)
            && let Some(em) = self.emitter()
        {
            let _ = Self::error_occurred(&em, &json).await;
        }
    }

    pub(crate) async fn request_shutdown(&self) {
        let st = self.state.lock().await;
        st.startup_reconnect_stop.send_replace(true);
        st.shutdown_tx.send_replace(true);
    }

    pub(crate) async fn emit_ui_action(&self, action: &str, activation_token: &str) {
        if let Some(em) = self.emitter() {
            let _ = Self::ui_action_requested(&em, action, activation_token).await;
        }
    }

    pub(crate) async fn launch_or_activate_ui(
        &self,
        action: &str,
        activation_token: Option<&str>,
    ) {
        let token = activation_token.map(str::trim).filter(|t| !t.is_empty());
        if hyperclix_ipc::process::is_ui_running() {
            self.emit_ui_action(action, token.unwrap_or("")).await;
            return;
        }
        let arg = format!("--action={action}");
        let envs: Vec<(&str, &str)> = token
            .map(|t| vec![("XDG_ACTIVATION_TOKEN", t), ("DESKTOP_STARTUP_ID", t)])
            .unwrap_or_default();
        if let Err(err) = hyperclix_ipc::process::spawn_sibling("hyperclix-ui", &[&arg], &envs) {
            tracing::warn!(
                "[hyperclixd] failed to launch hyperclix-ui: {err:#}; falling back to D-Bus signal"
            );
            self.emit_ui_action(action, token.unwrap_or("")).await;
        }
    }

    pub(crate) async fn build_sessions_summary(&self) -> Vec<SessionSummary> {
        let st = self.state.lock().await;
        st.sessions
            .values()
            .filter_map(ActiveSession::summary)
            .collect()
    }

    pub(crate) async fn emit_sessions_state(&self) {
        let sessions = self.build_sessions_summary().await;
        let tray = self.state.lock().await.tray.clone();
        if let Some(tray) = tray {
            let tray_sessions = sessions.clone();
            tray.update(move |t| t.update_sessions(tray_sessions)).await;
        }
        if let Ok(json) = serde_json::to_string(&sessions)
            && let Some(em) = self.emitter()
        {
            let _ = Self::sessions_changed(&em, &json).await;
        }
    }

    pub(crate) async fn apply_daemon_settings(
        &self,
        settings: DaemonSettings,
    ) -> zbus::fdo::Result<()> {
        let settings = settings.normalized();
        let dir = resolve_received_dir(&settings.received_dir)
            .map_err(|err| zbus::fdo::Error::InvalidArgs(format!("{err:#}")))?;
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|err| zbus::fdo::Error::Failed(format!("{err:#}")))?;
        let meta = tokio::fs::metadata(&dir)
            .await
            .map_err(|err| zbus::fdo::Error::Failed(format!("{err:#}")))?;
        if !meta.is_dir() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "specified path is not a directory".into(),
            ));
        }

        let resolved_lang = i18n::resolve_locale(&settings.language);
        let tray = {
            let mut st = self.state.lock().await;
            let next = ReceiveSettings {
                dir,
                flat: settings.received_flat,
            };
            if *st.receive.borrow() != next {
                st.receive.send_replace(next);
            }
            if !settings.auto_connect_on_startup {
                st.startup_reconnect_stop.send_replace(true);
            }
            st.settings = settings;
            let lang_changed = st.language != resolved_lang;
            st.language = resolved_lang.clone();
            lang_changed.then(|| st.tray.clone()).flatten()
        };
        if let Some(tray) = tray {
            tray.update(move |t| t.set_language(resolved_lang)).await;
        }
        Ok(())
    }
}
