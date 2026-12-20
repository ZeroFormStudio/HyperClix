//! Daemon state and core accessors.

mod features;
mod session;
#[cfg(test)]
mod tests;

pub(crate) use features::call_snapshot_to_dto;
pub(crate) use session::transfer_event_to_dto;

use crate::{clipboard_bridge::ClipboardBridge, i18n, tray::HyperClixTray};
use hyperclix_core::{
    Account, Session, calling::CallController, camera::CameraPreview, clipboard::Clipboard,
    desktop::Screen, mishare::TransferTask, paths, proximity::BleDevice, relay::RelayMonitor,
};
use hyperclix_ipc::{
    ClipboardHistoryEntry, DAEMON_OBJECT_PATH, DaemonSettings, LogEntryDto, SessionSummary,
};
use hyperclix_media::WfdBridge;
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex},
};
use tokio::{
    sync::{Mutex, watch},
    task::AbortHandle,
};
use zbus::{Connection, object_server::SignalEmitter};

pub(crate) struct ActiveScreen {
    pub screen: Screen,
    pub bridge: Option<WfdBridge>,
    pub audio_task: AbortHandle,
    pub watcher_task: AbortHandle,
}

pub(crate) struct ActiveCamera {
    pub preview: Arc<CameraPreview>,
    pub bridge: Option<WfdBridge>,
    pub watcher_task: AbortHandle,
}

pub(crate) struct ActiveSession {
    pub session: Option<Session>,
    pub device_name: String,
    pub clipboard: Option<Clipboard>,
    pub clipboard_bridge: Option<ClipboardBridge>,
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

impl ActiveSession {
    pub(crate) fn new(
        session: Session,
        device_name: String,
        receiver_stop: watch::Sender<bool>,
        session_watcher: AbortHandle,
    ) -> Self {
        Self {
            session: Some(session),
            device_name,
            clipboard: None,
            clipboard_bridge: None,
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

    #[cfg(test)]
    pub(crate) fn detached_for_test(
        receiver_stop: watch::Sender<bool>,
        session_watcher: AbortHandle,
    ) -> Self {
        Self {
            session: None,
            device_name: String::new(),
            clipboard: None,
            clipboard_bridge: None,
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

    /// Stop all background tasks and close every resource owned by this session.
    pub(crate) async fn close(self) {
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
        if let Some(bridge) = self.clipboard_bridge {
            bridge.stop().await;
        }
        for (_, mut active) in self.screens {
            active.audio_task.abort();
            active.watcher_task.abort();
            if let Some(bridge) = active.bridge.take() {
                let _ = bridge.close().await;
            }
            let _ = active.screen.close().await;
        }
        for (_, mut active) in self.cameras {
            active.watcher_task.abort();
            if let Some(bridge) = active.bridge.take() {
                let _ = bridge.close().await;
            }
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

pub(crate) struct DaemonState {
    pub account: Option<Account>,
    pub ble_cache: BTreeMap<String, BleDevice>,
    pub active: Option<ActiveSession>,
    pub session_id: u64,
    pub connect_cancel: Option<watch::Sender<bool>>,
    pub connect_seq: u64,
    pub receive: watch::Sender<ReceiveSettings>,
    pub settings: DaemonSettings,
    pub language: String,
    pub boot_reconnect_stop: watch::Sender<bool>,
    pub shutdown_tx: watch::Sender<bool>,
    pub tray: Option<ksni::Handle<HyperClixTray>>,
    pub clipboard_history: VecDeque<ClipboardHistoryEntry>,
    pub login_gen: u64,
    pub login_task: Option<AbortHandle>,
    pub login_staging: Option<PathBuf>,
    pub log_buffer: Arc<StdMutex<VecDeque<LogEntryDto>>>,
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
        let (boot_reconnect_stop, _) = watch::channel(false);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let language = i18n::resolve_locale(&cfg.language);
        (
            Self {
                account,
                ble_cache: BTreeMap::new(),
                active: None,
                session_id: 0,
                connect_cancel: None,
                connect_seq: 0,
                receive,
                settings: cfg,
                language,
                boot_reconnect_stop,
                shutdown_tx,
                tray: None,
                clipboard_history: VecDeque::new(),
                login_gen: 0,
                login_task: None,
                login_staging: None,
                log_buffer: Arc::new(StdMutex::new(VecDeque::new())),
            },
            shutdown_rx,
        )
    }

    pub(crate) fn active_session(&self) -> Option<&Session> {
        self.active.as_ref().and_then(|a| a.session.as_ref())
    }

    /// Atomically detach the active session if `expected_id` is `None` or matches
    /// `self.session_id`. Returns `None` without mutating state when no session is
    /// active or when a stale `expected_id` does not match the current generation.
    pub(crate) fn take_session_if(&mut self, expected_id: Option<u64>) -> Option<ActiveSession> {
        if let Some(id) = expected_id
            && self.session_id != id
        {
            return None;
        }
        let active = self.active.take()?;
        self.session_id = self.session_id.wrapping_add(1);
        Some(active)
    }
}

/// RAII guard for an in-flight connection/upgrade attempt so `connect_cancel` is
/// cleared on completion, early return, or cancellation without clobbering newer attempts.
pub(crate) struct ConnectGuard {
    state: Arc<Mutex<DaemonState>>,
    seq: u64,
    cleared: bool,
}

impl ConnectGuard {
    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }

    pub(crate) async fn finish(mut self) {
        self.cleared = true;
        let mut st = self.state.lock().await;
        if st.connect_seq == self.seq {
            st.connect_cancel = None;
        }
    }
}

impl Drop for ConnectGuard {
    fn drop(&mut self) {
        if self.cleared {
            return;
        }
        if let Ok(mut st) = self.state.try_lock() {
            if st.connect_seq == self.seq {
                st.connect_cancel = None;
            }
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let state = self.state.clone();
            let seq = self.seq;
            handle.spawn(async move {
                let mut st = state.lock().await;
                if st.connect_seq == seq {
                    st.connect_cancel = None;
                }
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
    BootReconnect,
}

pub(crate) async fn begin_connect_attempt(
    state: &Arc<Mutex<DaemonState>>,
    origin: ConnectOrigin,
) -> Option<(ConnectGuard, watch::Receiver<bool>)> {
    let (tx, rx) = watch::channel(false);
    let seq = {
        let mut st = state.lock().await;
        match origin {
            ConnectOrigin::Manual => {
                st.boot_reconnect_stop.send_replace(true);
                if let Some(prev) = st.connect_cancel.replace(tx) {
                    prev.send_replace(true);
                }
            }
            ConnectOrigin::BootReconnect => {
                if *st.boot_reconnect_stop.borrow()
                    || st.active.is_some()
                    || st.connect_cancel.is_some()
                {
                    return None;
                }
                st.connect_cancel = Some(tx);
            }
        }
        st.connect_seq = st.connect_seq.wrapping_add(1);
        st.connect_seq
    };
    Some((
        ConnectGuard {
            state: state.clone(),
            seq,
            cleared: false,
        },
        rx,
    ))
}

impl HyperClixDaemon {
    /// Register a new active connection attempt.
    ///
    /// Manual attempts atomically stop boot auto-reconnect and preempt stale attempts;
    /// boot auto-reconnect attempts yield without preempting when stopped, connected,
    /// or another connection attempt is already in flight.
    pub(crate) async fn begin_connect(
        &self,
        origin: ConnectOrigin,
    ) -> zbus::fdo::Result<(ConnectGuard, watch::Receiver<bool>)> {
        begin_connect_attempt(&self.state, origin)
            .await
            .ok_or_else(|| zbus::fdo::Error::Failed("connection cancelled".into()))
    }

    /// Stop any background boot auto-reconnect loop without cancelling an
    /// already-active session.
    pub(crate) async fn stop_boot_reconnect(&self) {
        self.state
            .lock()
            .await
            .boot_reconnect_stop
            .send_replace(true);
    }

    /// Cancel any currently active connection or link-upgrade attempt.
    pub(crate) async fn cancel_connect_attempt(&self) {
        let mut st = self.state.lock().await;
        st.boot_reconnect_stop.send_replace(true);
        if let Some(tx) = st.connect_cancel.take() {
            tx.send_replace(true);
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

    pub(crate) async fn require_session(&self) -> zbus::fdo::Result<Session> {
        self.state
            .lock()
            .await
            .active_session()
            .cloned()
            .ok_or_else(|| zbus::fdo::Error::Failed("not connected to phone".into()))
    }

    pub(crate) async fn require_session_with_id(&self) -> zbus::fdo::Result<(Session, u64)> {
        let st = self.state.lock().await;
        let session = st
            .active_session()
            .cloned()
            .ok_or_else(|| zbus::fdo::Error::Failed("not connected to phone".into()))?;
        Ok((session, st.session_id))
    }

    pub(crate) fn emitter(&self) -> Option<SignalEmitter<'_>> {
        SignalEmitter::new(&self.bus, DAEMON_OBJECT_PATH).ok()
    }

    pub(crate) async fn emit_phase(&self, msg: &str) {
        tracing::info!(target: "phase", "{msg}");
    }

    pub(crate) async fn emit_error(&self, msg: &str) {
        tracing::error!(target: "daemon", "{msg}");
        if let Some(em) = self.emitter() {
            let _ = Self::error_occurred(&em, msg).await;
        }
    }

    pub(crate) async fn request_shutdown(&self) {
        let st = self.state.lock().await;
        st.boot_reconnect_stop.send_replace(true);
        st.shutdown_tx.send_replace(true);
    }

    pub(crate) async fn emit_ui_action(&self, action: &str) {
        if let Some(em) = self.emitter() {
            let _ = Self::ui_action_requested(&em, action).await;
        }
    }

    pub(crate) async fn emit_session_state(&self) {
        let summary = self.build_session_summary().await;
        let tray = self.state.lock().await.tray.clone();
        if let Some(tray) = tray {
            let tray_summary = summary.clone();
            tray.update(move |t| t.update_summary(tray_summary)).await;
        }
        if let Ok(json) = serde_json::to_string(&summary)
            && let Some(em) = self.emitter()
        {
            let _ = Self::session_state_changed(&em, &json).await;
        }
    }

    pub(crate) async fn build_session_summary(&self) -> SessionSummary {
        let st = self.state.lock().await;
        match st
            .active
            .as_ref()
            .and_then(|a| a.session.as_ref().map(|s| (a, s)))
        {
            Some((active, session)) => SessionSummary {
                connected: true,
                state: session.state().to_string(),
                link_kind: session.link_kind().map(|k| format!("{k:?}")),
                local_ip: (!session.local_ip().is_unspecified()).then(|| session.local_ip()),
                peer_ip: (!session.peer_ip().is_unspecified()).then(|| session.peer_ip()),
                peer_port: session.peer_port(),
                peer_name: session.peer_short_id(),
                clipboard_enabled: active.clipboard.is_some(),
                relay_enabled: active.relay.is_some(),
                calling_enabled: active.calling.is_some(),
            },
            None => SessionSummary::disconnected(),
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
        let raw_lang = settings.language.clone();
        let tray = {
            let mut st = self.state.lock().await;
            let next = ReceiveSettings {
                dir,
                flat: settings.received_flat,
            };
            if *st.receive.borrow() != next {
                st.receive.send_replace(next);
            }
            if !settings.auto_connect_on_boot {
                st.boot_reconnect_stop.send_replace(true);
            }
            st.settings = settings;
            let lang_changed = st.language != resolved_lang;
            st.language = resolved_lang;
            lang_changed.then(|| st.tray.clone()).flatten()
        };
        if let Some(tray) = tray {
            tray.update(move |t| t.set_language(&raw_lang)).await;
        }
        Ok(())
    }
}
