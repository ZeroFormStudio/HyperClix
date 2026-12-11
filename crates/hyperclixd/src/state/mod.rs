//! Daemon state and core accessors.

mod features;
mod session;
#[cfg(test)]
mod tests;

pub(crate) use session::transfer_event_to_dto;

use crate::{clipboard_bridge::ClipboardBridge, i18n, tray::HyperClixTray};
use hyperclix_core::{
    Account, Session,
    camera::CameraPreview,
    clipboard::Clipboard,
    desktop::Screen,
    mishare::TransferTask,
    paths,
    proximity::BleDevice,
    relay::RelayMonitor,
};
use hyperclix_ipc::{
    ClipboardHistoryEntry, DAEMON_OBJECT_PATH, DaemonSettings, DeviceSession, LogEntryDto,
    SessionSummary,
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
        if let Some(session) = self.session {
            let _ = session.close().await;
        }
    }
}

fn summarise_active(active: &ActiveSession) -> SessionSummary {
    let Some(session) = active.session.as_ref() else {
        return SessionSummary::disconnected();
    };
    SessionSummary {
        connected: true,
        state: session.state().to_string(),
        link_kind: session.link_kind().map(|k| format!("{k:?}")),
        local_ip: (!session.local_ip().is_unspecified()).then(|| session.local_ip()),
        peer_ip: (!session.peer_ip().is_unspecified()).then(|| session.peer_ip()),
        peer_port: session.peer_port(),
        peer_name: session.peer_display_name(),
        clipboard_enabled: active.clipboard.is_some(),
        relay_enabled: active.relay.is_some(),
    }
}

pub(crate) struct DaemonState {
    pub account: Option<Account>,
    pub ble_cache: BTreeMap<String, BleDevice>,
    /// Every concurrently connected device, keyed by `ActiveSession::id`.
    pub sessions: BTreeMap<u64, ActiveSession>,
    /// Session whose device the feature views currently operate on.
    pub selected: Option<u64>,
    /// Monotonic allocator for `ActiveSession::id`.
    pub session_seq: u64,
    pub connect_cancel: Option<watch::Sender<bool>>,
    pub connect_seq: u64,
    pub receive: watch::Sender<ReceiveSettings>,
    pub notify_on_receive: bool,
    pub language: String,
    pub theme: String,
    pub auto_connect_last: bool,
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
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Persist a daemon-owned preference back into the shared config file. The UI
/// owns the full `AppConfig`, so we merge a single key into the existing JSON
/// (preserving every other field) instead of rewriting the whole document.
pub(crate) fn persist_auto_connect_last(enabled: bool) {
    let path = paths::config_path();
    let mut value: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if !value.is_object() {
        value = serde_json::json!({});
    }
    value["auto_connect_last"] = serde_json::json!(enabled);
    match serde_json::to_string_pretty(&value) {
        Ok(json) => {
            if let Err(err) = std::fs::write(&path, json.as_bytes()) {
                tracing::warn!(
                    "[hyperclixd] failed to persist auto_connect_last: {err:#}"
                );
            }
        }
        Err(err) => tracing::warn!("[hyperclixd] failed to serialize config: {err:#}"),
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
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        (
            Self {
                account,
                ble_cache: BTreeMap::new(),
                sessions: BTreeMap::new(),
                selected: None,
                session_seq: 0,
                connect_cancel: None,
                connect_seq: 0,
                receive,
                notify_on_receive: cfg.notify_on_receive,
                language: i18n::resolve_locale(&cfg.language),
                theme: cfg.theme,
                auto_connect_last: cfg.auto_connect_last,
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
        self.selected().and_then(|a| a.session.as_ref())
    }

    pub(crate) fn selected(&self) -> Option<&ActiveSession> {
        self.selected.and_then(|id| self.sessions.get(&id))
    }

    pub(crate) fn selected_mut(&mut self) -> Option<&mut ActiveSession> {
        self.selected.and_then(|id| self.sessions.get_mut(&id))
    }

    pub(crate) fn selected_id(&self) -> Option<u64> {
        self.selected.filter(|id| self.sessions.contains_key(id))
    }

    pub(crate) fn session_mut(&mut self, id: u64) -> Option<&mut ActiveSession> {
        self.sessions.get_mut(&id)
    }

    /// Locate a screen stream by its (globally unique) stream id across every
    /// connected device, so viewers keep working when the selection changes.
    pub(crate) fn screen(&self, stream_id: &str) -> Option<&ActiveScreen> {
        self.sessions
            .values()
            .find_map(|active| active.screens.get(stream_id))
    }

    /// Session that owns a transfer, resolved by transfer id.
    pub(crate) fn transfer_owner_mut(&mut self, transfer_id: &str) -> Option<&mut ActiveSession> {
        self.sessions
            .values_mut()
            .find(|active| active.transfers.contains_key(transfer_id))
    }

    /// Remove one session, re-pointing the selection when it was the selected one.
    pub(crate) fn remove_session(&mut self, id: u64) -> Option<ActiveSession> {
        let removed = self.sessions.remove(&id)?;
        if self.selected == Some(id) {
            self.selected = self.sessions.keys().next_back().copied();
        }
        Some(removed)
    }

    pub(crate) fn remove_selected(&mut self) -> Option<ActiveSession> {
        let id = self.selected_id()?;
        self.remove_session(id)
    }

    /// Allocate the next session id without inserting a session yet.
    pub(crate) fn next_session_id(&mut self) -> u64 {
        self.session_seq = self.session_seq.wrapping_add(1);
        self.session_seq
    }

    /// Atomically detach the session `expected_id` (or the selected one when
    /// `None`). A stale id that is no longer present leaves state untouched.
    pub(crate) fn take_session_if(&mut self, expected_id: Option<u64>) -> Option<ActiveSession> {
        match expected_id {
            Some(id) => self.remove_session(id),
            None => self.remove_selected(),
        }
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

impl HyperClixDaemon {
    /// Register a new active connection attempt, cancelling any stale in-flight attempt.
    pub(crate) async fn begin_connect(&self) -> (ConnectGuard, watch::Receiver<bool>) {
        let (tx, rx) = watch::channel(false);
        let seq = {
            let mut st = self.state.lock().await;
            if let Some(prev) = st.connect_cancel.replace(tx) {
                prev.send_replace(true);
            }
            st.connect_seq = st.connect_seq.wrapping_add(1);
            st.connect_seq
        };
        (
            ConnectGuard {
                state: self.state.clone(),
                seq,
                cleared: false,
            },
            rx,
        )
    }

    /// Cancel any currently active connection or link-upgrade attempt.
    pub(crate) async fn cancel_connect_attempt(&self) {
        let mut st = self.state.lock().await;
        if let Some(tx) = st.connect_cancel.take() {
            tx.send_replace(true);
        }
    }

    /// Toggle the auto-connect preference from the tray. Persists the shared
    /// config, refreshes the tray checkbox, and asks a running UI to reload so
    /// its Settings view stays in sync.
    pub(crate) async fn set_auto_connect_last_pref(&self, enabled: bool) {
        {
            let mut st = self.state.lock().await;
            st.auto_connect_last = enabled;
        }
        persist_auto_connect_last(enabled);
        let tray = self.state.lock().await.tray.clone();
        if let Some(tray) = tray {
            tray.update(move |t| t.set_auto_connect_last(enabled)).await;
        }
        self.emit_ui_action(hyperclix_ipc::actions::RELOAD_CONFIG)
            .await;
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
        let id = st
            .selected_id()
            .ok_or_else(|| zbus::fdo::Error::Failed("not connected to phone".into()))?;
        let session = st
            .active_session()
            .cloned()
            .ok_or_else(|| zbus::fdo::Error::Failed("not connected to phone".into()))?;
        Ok((session, id))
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
        self.state.lock().await.shutdown_tx.send_replace(true);
    }

    pub(crate) async fn emit_ui_action(&self, action: &str) {
        if let Some(em) = self.emitter() {
            let _ = Self::ui_action_requested(&em, action).await;
        }
    }

    pub(crate) async fn emit_session_state(&self) {
        let summary = self.build_session_summary().await;
        let devices = self.build_session_list().await;
        let tray = self.state.lock().await.tray.clone();
        if let Some(tray) = tray {
            let tray_summary = summary.clone();
            tray.update(move |t| t.update_summary(tray_summary)).await;
        }
        if let Some(em) = self.emitter() {
            if let Ok(json) = serde_json::to_string(&summary) {
                let _ = Self::session_state_changed(&em, &json).await;
            }
            if let Ok(json) = serde_json::to_string(&devices) {
                let _ = Self::sessions_changed(&em, &json).await;
            }
        }
    }

    /// Snapshot of every connected device, with exactly one entry flagged as
    /// `selected` (the one feature commands operate on).
    pub(crate) async fn build_session_list(&self) -> Vec<DeviceSession> {
        let st = self.state.lock().await;
        let selected = st.selected_id();
        st.sessions
            .iter()
            .map(|(id, active)| {
                let session = summarise_active(active);
                DeviceSession {
                    id: *id,
                    selected: selected == Some(*id),
                    device_name: session.peer_name.clone(),
                    session,
                }
            })
            .collect()
    }

    /// Switch which connected device receives feature commands.
    pub(crate) async fn select_session_by_id(&self, id: u64) -> bool {
        let mut st = self.state.lock().await;
        if !st.sessions.contains_key(&id) {
            return false;
        }
        let changed = st.selected != Some(id);
        st.selected = Some(id);
        drop(st);
        if changed {
            self.emit_session_state().await;
        }
        true
    }

    pub(crate) async fn build_session_summary(&self) -> SessionSummary {
        let st = self.state.lock().await;
        match st.selected() {
            Some(active) => summarise_active(active),
            None => SessionSummary::disconnected(),
        }
    }

    pub(crate) async fn apply_daemon_settings(
        &self,
        settings: DaemonSettings,
    ) -> zbus::fdo::Result<()> {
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
        let lang = settings.language;
        let theme = settings.theme;
        let auto_connect_last = settings.auto_connect_last;
        let tray = {
            let mut st = self.state.lock().await;
            let next = ReceiveSettings {
                dir,
                flat: settings.received_flat,
            };
            if *st.receive.borrow() != next {
                st.receive.send_replace(next);
            }
            st.notify_on_receive = settings.notify_on_receive;
            let lang_changed = st.language != resolved_lang;
            st.language = resolved_lang;
            let theme_changed = st.theme != theme;
            st.theme = theme.clone();
            let auto_changed = st.auto_connect_last != auto_connect_last;
            st.auto_connect_last = auto_connect_last;
            (lang_changed || theme_changed || auto_changed)
                .then(|| st.tray.clone())
                .flatten()
        };
        if let Some(tray) = tray {
            tray.update(move |t| {
                t.set_language(&lang);
                t.set_theme(&theme);
                t.set_auto_connect_last(auto_connect_last);
            })
            .await;
        }
        Ok(())
    }
}
