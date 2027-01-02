//! Reactive GPUI entity store bridging `crate::actor` signals into native views.
pub use crate::{
    actor::{
        AppSignal, CallCmd, ClipboardHistoryEntry, SessionView, StoreSnapshot, ToastKind,
        UiCommand, UpdateStatus,
    },
    reconnect::ReconnectStates,
};

use crate::{
    config::Config,
    i18n::Language,
    logs::LogReader,
    state::{Environment, TransferRecord},
    ui::util::decode_render_image,
};
use gpui::{Context, RenderImage};
use hyperclix_core::{AccountSummary, BleDevice, LanEndpoint, PC_DEVICE_TYPE, WifiConcurrencyInfo};
use sha2::{Digest as _, Sha256};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{runtime::Handle as TokioHandle, sync::mpsc};

pub(super) const MAX_CLIPBOARD_HISTORY: usize = 50;
pub(super) const MAX_PENDING_TOASTS: usize = 50;

#[derive(Clone, Debug, Default)]
pub struct QrState {
    pub open: bool,
    pub region: String,
    pub device_type: u32,
    pub identity_seed: String,
    pub loading: bool,
    pub image: Option<Arc<RenderImage>>,
    pub expires_at: Option<Instant>,
    pub error: Option<String>,
}

/// Reactive GPUI entity holding the latest snapshot of `AppState` and UI-local discovery state.
pub struct AppStore {
    pub config: Config,
    pub account: Option<AccountSummary>,
    pub account_avatar: Option<Arc<RenderImage>>,
    audio_cover_hash: Option<[u8; 32]>,
    pub audio_cover: Option<Arc<RenderImage>>,
    pub sessions: Vec<SessionView>,
    pub transfer_history: Vec<Arc<TransferRecord>>,
    pub selected_session_id: Option<String>,
    pub environment: Option<Environment>,
    pub checking_env: bool,
    pub scanning: bool,
    pub connecting_label: Option<String>,
    pub reconnect_states: ReconnectStates,
    pub lan_devices: Vec<LanEndpoint>,
    pub ble_devices: Vec<BleDevice>,
    pub loading_apps_session: Option<String>,
    pub app_icons: HashMap<String, Arc<RenderImage>>,
    pub clipboard_history: Vec<ClipboardHistoryEntry>,
    pub qr: QrState,
    pub update_status: UpdateStatus,
    pending_toasts: Vec<(ToastKind, String)>,
    pub logs: LogReader,
    pub tokio: TokioHandle,
    tx: mpsc::UnboundedSender<UiCommand>,
}

impl AppStore {
    pub fn new(
        initial: StoreSnapshot,
        logs: LogReader,
        tokio: TokioHandle,
        tx: mpsc::UnboundedSender<UiCommand>,
    ) -> Self {
        Self {
            config: initial.config,
            qr: QrState {
                region: initial
                    .account
                    .as_ref()
                    .map_or_else(|| "cn".into(), |a| a.region.clone()),
                device_type: initial
                    .account
                    .as_ref()
                    .map_or(PC_DEVICE_TYPE, |a| a.device_type),
                identity_seed: initial
                    .account
                    .as_ref()
                    .and_then(|a| a.identity_seed.clone())
                    .unwrap_or_default(),
                ..QrState::default()
            },
            account: initial.account,
            account_avatar: None,
            audio_cover_hash: None,
            audio_cover: None,
            sessions: initial.sessions,
            transfer_history: initial.transfer_history,
            selected_session_id: None,
            environment: None,
            checking_env: false,
            scanning: false,
            connecting_label: None,
            reconnect_states: ReconnectStates::new(),
            lan_devices: Vec::new(),
            ble_devices: Vec::new(),
            loading_apps_session: None,
            app_icons: HashMap::new(),
            clipboard_history: Vec::new(),
            update_status: UpdateStatus::Idle,
            pending_toasts: Vec::new(),
            logs,
            tokio,
            tx,
        }
    }

    pub fn lang(&self) -> Language {
        self.config.language
    }

    pub fn wifi_direct_adapter(&self) -> Option<&str> {
        self.config.wifi_adapter_id.as_deref().filter(|_| {
            self.account
                .as_ref()
                .is_some_and(|a| a.device_type == PC_DEVICE_TYPE)
        })
    }

    pub fn wifi_probe(&self) -> Option<&anyhow::Result<WifiConcurrencyInfo>> {
        let env = self.environment.as_ref()?;
        (env.wifi_adapter_id == self.config.wifi_adapter_id)
            .then_some(env.wifi.as_ref())
            .flatten()
    }

    pub fn recommend_other_pc(&self) -> bool {
        self.wifi_probe().is_some_and(|probe| {
            !probe
                .as_ref()
                .is_ok_and(|info| info.supports_concurrent_p2p)
        })
    }

    /// Resolve a persisted OS adapter ID to its human-readable label when known.
    pub fn adapter_label<'a>(&'a self, id: &'a str) -> &'a str {
        self.environment
            .as_ref()
            .and_then(|env| env.adapters.iter().find(|a| a.id == id))
            .map(|a| a.name.as_str())
            .unwrap_or(id)
    }

    pub fn send(&self, cmd: UiCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn selected_session(&self) -> Option<&SessionView> {
        self.selected_session_id
            .as_deref()
            .and_then(|id| self.sessions.iter().find(|s| s.summary.session_id == id))
            .or_else(|| self.sessions.first())
    }

    pub fn select_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        self.selected_session_id = Some(session_id);
        cx.notify();
    }

    pub fn begin_scan(&mut self, cx: &mut Context<Self>) {
        if self.scanning {
            return;
        }
        self.scanning = true;
        self.send(UiCommand::ScanDevices);
        cx.notify();
    }

    pub fn begin_env_check(&mut self, cx: &mut Context<Self>) {
        self.checking_env = true;
        self.send(UiCommand::RefreshEnvironment);
        cx.notify();
    }

    pub fn open_qr_login(&mut self, region: String, cx: &mut Context<Self>) {
        let identity_seed = if self.qr.open {
            self.qr.identity_seed.clone()
        } else {
            self.account
                .as_ref()
                .and_then(|a| a.identity_seed.clone())
                .unwrap_or_default()
        };
        self.qr = QrState {
            open: true,
            region: region.clone(),
            device_type: self.qr.device_type,
            identity_seed: identity_seed.clone(),
            loading: true,
            image: None,
            expires_at: None,
            error: None,
        };
        self.send(UiCommand::StartQrLogin {
            region,
            device_type: self.qr.device_type,
            identity_seed,
        });
        cx.notify();
    }

    pub fn set_qr_identity_seed(&mut self, seed: String, cx: &mut Context<Self>) {
        if self.qr.identity_seed != seed {
            self.qr.identity_seed = seed.clone();
            if self.qr.open {
                self.send(UiCommand::SetQrIdentitySeed(seed));
            }
            cx.notify();
        }
    }

    pub fn close_qr_login(&mut self, cx: &mut Context<Self>) {
        self.qr.open = false;
        self.qr.loading = false;
        if let Some(acc) = &self.account {
            self.qr.region = acc.region.clone();
            self.qr.device_type = acc.device_type;
            self.qr.identity_seed = acc.identity_seed.clone().unwrap_or_default();
        } else {
            self.qr.identity_seed.clear();
        }
        self.send(UiCommand::CancelQrLogin);
        cx.notify();
    }

    pub fn fetch_apps(&mut self, session_id: String, cx: &mut Context<Self>) {
        self.loading_apps_session = Some(session_id.clone());
        self.send(UiCommand::FetchApps(session_id));
        cx.notify();
    }

    pub fn clipboard_text(&self, id: u64) -> Option<&str> {
        self.clipboard_history
            .iter()
            .find(|entry| entry.id == id)?
            .content
            .text
            .as_deref()
    }

    pub fn clear_clipboard_history(&mut self, cx: &mut Context<Self>) {
        self.clipboard_history.clear();
        cx.notify();
    }

    fn enqueue_toast(&mut self, kind: ToastKind, message: String) {
        crate::logs::log_toast(kind, &message);
        self.pending_toasts.push((kind, message));
    }

    pub fn notify_toast(&mut self, kind: ToastKind, message: String, cx: &mut Context<Self>) {
        self.enqueue_toast(kind, message);
        cx.notify();
    }

    pub fn drain_toasts(&mut self) -> Vec<(ToastKind, String)> {
        std::mem::take(&mut self.pending_toasts)
    }

    /// Restore buffered clipboard entries and already-logged toasts collected before GPUI started.
    pub(super) fn restore_deferred(
        &mut self,
        clipboard: impl IntoIterator<Item = ClipboardHistoryEntry>,
        toasts: impl IntoIterator<Item = (ToastKind, String)>,
    ) {
        for entry in clipboard {
            self.clipboard_history.insert(0, entry);
        }
        self.clipboard_history.truncate(MAX_CLIPBOARD_HISTORY);
        self.pending_toasts.extend(toasts);
    }

    pub fn apply_signal(&mut self, signal: AppSignal, cx: &mut Context<Self>) {
        match signal {
            AppSignal::Snapshot(snap) => {
                let prev_uid = self.account.as_ref().map(|a| a.user_id.clone());
                if snap.config.wifi_adapter_id != self.config.wifi_adapter_id {
                    self.checking_env = true;
                }
                self.config = snap.config;
                self.account = snap.account;
                if !self.qr.open {
                    if let Some(acc) = &self.account {
                        self.qr.region = acc.region.clone();
                        self.qr.device_type = acc.device_type;
                        self.qr.identity_seed = acc.identity_seed.clone().unwrap_or_default();
                    } else {
                        self.qr.identity_seed.clear();
                    }
                }
                if self
                    .account
                    .as_ref()
                    .is_none_or(|acc| prev_uid.as_deref() != Some(acc.user_id.as_str()))
                {
                    self.account_avatar = None;
                }
                self.sessions = snap.sessions;
                let active_cover = SessionView::active_handoff(&self.sessions)
                    .and_then(|(_, handoff)| handoff.metadata.cover_art.as_deref());
                match active_cover {
                    Some(bytes) => {
                        let hash: [u8; 32] = Sha256::digest(bytes).into();
                        if self.audio_cover_hash != Some(hash) {
                            self.audio_cover_hash = Some(hash);
                            self.audio_cover = decode_render_image(bytes);
                        }
                    }
                    None => {
                        self.audio_cover_hash = None;
                        self.audio_cover = None;
                    }
                }
                self.transfer_history = snap.transfer_history;
                if let Some(sel) = &self.selected_session_id
                    && !self.sessions.iter().any(|s| &s.summary.session_id == sel)
                {
                    self.selected_session_id =
                        self.sessions.first().map(|s| s.summary.session_id.clone());
                } else if self.selected_session_id.is_none() {
                    self.selected_session_id =
                        self.sessions.first().map(|s| s.summary.session_id.clone());
                }
                for session in &self.sessions {
                    for app in &session.apps {
                        if !app.icon.is_empty()
                            && !self.app_icons.contains_key(&app.package)
                            && let Some(img) = decode_render_image(&app.icon)
                        {
                            self.app_icons.insert(app.package.clone(), img);
                        }
                    }
                }
            }
            AppSignal::Environment(env) => {
                if env.wifi_adapter_id == self.config.wifi_adapter_id {
                    self.environment = Some(*env);
                    self.checking_env = false;
                }
            }
            AppSignal::ScanFinished { lan, ble, warning } => {
                self.lan_devices = lan;
                self.ble_devices = ble;
                self.scanning = false;
                if let Some(msg) = warning {
                    self.enqueue_toast(ToastKind::Warning, msg);
                }
            }
            AppSignal::AppsLoaded { session_id, apps } => {
                if self.loading_apps_session.as_deref() == Some(session_id.as_str()) {
                    self.loading_apps_session = None;
                }
                for app in &apps {
                    if !app.icon.is_empty()
                        && !self.app_icons.contains_key(&app.package)
                        && let Some(img) = decode_render_image(&app.icon)
                    {
                        self.app_icons.insert(app.package.clone(), img);
                    }
                }
                if let Some(s) = self
                    .sessions
                    .iter_mut()
                    .find(|s| s.summary.session_id == session_id)
                {
                    s.apps = apps;
                }
            }
            AppSignal::Connecting(label) => {
                self.connecting_label = label;
            }
            AppSignal::ReconnectStates(states) => {
                self.reconnect_states = states;
            }
            AppSignal::QrReady {
                region,
                png_bytes,
                expires_in_secs,
            } => {
                self.qr.region = region;
                self.qr.loading = false;
                self.qr.error = None;
                self.qr.image = decode_render_image(&png_bytes);
                self.qr.expires_at = Some(Instant::now() + Duration::from_secs(expires_in_secs));
            }
            AppSignal::QrError(err) => {
                self.qr.loading = false;
                self.qr.image = None;
                self.qr.error = Some(err);
            }
            AppSignal::QrCompleted { account } => {
                self.qr.open = false;
                self.qr.loading = false;
                self.qr.image = None;
                self.qr.identity_seed = self
                    .account
                    .as_ref()
                    .and_then(|a| a.identity_seed.clone())
                    .unwrap_or_default();
                let msg = self
                    .lang()
                    .format("app.toast.loginSucceeded", &[("account", &account)]);
                self.enqueue_toast(ToastKind::Success, msg);
            }
            AppSignal::AccountAvatar { user_id, bytes } => {
                if self
                    .account
                    .as_ref()
                    .is_some_and(|acc| acc.user_id == user_id)
                {
                    let decode = cx
                        .background_executor()
                        .spawn(async move { decode_render_image(&bytes) });
                    cx.spawn(async move |weak, cx| {
                        let Some(img) = decode.await else {
                            return;
                        };
                        let _ = weak.update(cx, |this, cx| {
                            if this
                                .account
                                .as_ref()
                                .is_some_and(|acc| acc.user_id == user_id)
                            {
                                this.account_avatar = Some(img);
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
            }
            AppSignal::ClipboardHistory(entry) => {
                self.clipboard_history.insert(0, entry);
                self.clipboard_history.truncate(MAX_CLIPBOARD_HISTORY);
            }
            AppSignal::Toast(kind, msg) => self.enqueue_toast(kind, msg),
            AppSignal::UpdateStatus(status) => {
                self.update_status = status;
            }
            AppSignal::OpenMainWindow
            | AppSignal::OpenViewer { .. }
            | AppSignal::CallUpdated { .. }
            | AppSignal::Quit => {}
        }
        cx.notify();
    }
}
