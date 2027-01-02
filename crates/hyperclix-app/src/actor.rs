//! Layer 2 application actor owning `AppState`, background discovery/profile tasks, and signals.
use crate::{
    Lifecycle,
    config::{self, Config, SavedDevice, WindowSize},
    media::{DualVirtualCameraSnapshot, MediaSession},
    notify,
    reconnect::{
        AttemptOutcome, DueRound, RECONNECT_BLE_SCAN, RECONNECT_LAN_SCAN, ReconnectScheduler,
        ReconnectStates, is_auth_rejection, match_saved_ble, match_saved_lan, match_saved_peer,
    },
    state::{
        AppState, Environment, Event, Peer, TransferRecord, connect_peer, device_display_name,
        probe_environment, short_time_label,
    },
    sys::media_controls::MediaControls,
};
use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hyperclix_core::{
    Account, AccountSummary, AppOptions, AudioHandoffPhase, AudioHandoffSnapshot, BleDevice,
    CallSnapshot, CameraOptions, ClipboardContent, ConnectOptions, CoreEvent, LanEndpoint,
    LinkKind, PhoneApp, QrLogin, RefreshedProfile, RelayApp, RelayContent, Session, SessionState,
    SessionSummary, TransferDirection, TransferEvent, paths, transport::discovery,
};
use hyperclix_proto::messages::audio_control::PlaybackAction;
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{Notify, broadcast, mpsc},
    task::JoinHandle,
};

const SCAN_DURATION: Duration = Duration::from_secs(4);
const REPO_RELEASES_API: &str =
    "https://api.github.com/repos/ZeroFormStudio/HyperClix/releases/latest";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallCmd {
    Answer,
    Reject,
    Hangup,
    Silence,
    SetMicMuted(bool),
    SetHold(bool),
    TransferToPhone,
}

#[derive(Clone, Debug)]
pub struct ActiveTransfer {
    pub task_id: String,
    pub direction: TransferDirection,
    pub event: TransferEvent,
}

#[derive(Clone, Debug)]
pub struct SessionView {
    pub summary: SessionSummary,
    pub connected: bool,
    pub clipboard_enabled: bool,
    pub relay_enabled: bool,
    pub calling_enabled: bool,
    pub audio_handoff_enabled: bool,
    pub dual_vcam: Option<DualVirtualCameraSnapshot>,
    pub v4l2_vcam_active: bool,
    pub relay_app: Option<RelayApp>,
    pub relay_content: Option<RelayContent>,
    pub call: Option<CallSnapshot>,
    pub audio_handoff: Option<AudioHandoffSnapshot>,
    pub apps: Vec<PhoneApp>,
    pub transfers: Vec<ActiveTransfer>,
}

impl SessionView {
    /// The desktop media session and the GPUI banner must control the same phone.
    pub fn active_handoff(sessions: &[Self]) -> Option<(&Self, &AudioHandoffSnapshot)> {
        sessions.iter().find_map(|session| {
            let handoff = session.audio_handoff.as_ref()?;
            matches!(
                handoff.phase,
                AudioHandoffPhase::Buffering
                    | AudioHandoffPhase::Playing
                    | AudioHandoffPhase::Paused
            )
            .then_some((session, handoff))
        })
    }

    pub fn name(&self) -> String {
        device_display_name(&self.summary)
    }

    pub fn is_ip_link(&self) -> bool {
        self.summary.link_kind != LinkKind::Ble
    }

    pub fn is_upgrading(&self) -> bool {
        self.summary.state == SessionState::Upgrading
    }

    /// Only Bluetooth-only sessions can upgrade to Wi-Fi Direct; LAN/hotspot sessions
    /// already have an IP link and peers reject PC-initiated LAN-to-P2P upgrades.
    pub fn can_upgrade_p2p(&self) -> bool {
        self.summary.link_kind == LinkKind::Ble
    }

    pub fn upgrade_p2p_disabled(&self, has_wifi: bool) -> bool {
        !has_wifi || !self.connected || self.is_upgrading()
    }
}

#[derive(Clone, Debug)]
pub struct ClipboardHistoryEntry {
    pub id: u64,
    pub incoming: bool,
    pub device_name: String,
    pub content: ClipboardContent,
    pub timestamp: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    NoRelease,
    Available {
        version: String,
        url: String,
    },
    Failed(String),
}

pub struct StoreSnapshot {
    pub config: Config,
    pub account: Option<AccountSummary>,
    pub sessions: Vec<SessionView>,
    pub transfer_history: Vec<Arc<TransferRecord>>,
}

pub enum AppSignal {
    Snapshot(Box<StoreSnapshot>),
    Environment(Box<Environment>),
    ScanFinished {
        lan: Vec<LanEndpoint>,
        ble: Vec<BleDevice>,
        warning: Option<String>,
    },
    AppsLoaded {
        session_id: String,
        apps: Vec<PhoneApp>,
    },
    Connecting(Option<String>),
    ReconnectStates(ReconnectStates),
    QrReady {
        region: String,
        png_bytes: Vec<u8>,
        expires_in_secs: u64,
    },
    QrError(String),
    QrCompleted {
        account: String,
    },
    AccountAvatar {
        user_id: String,
        bytes: Vec<u8>,
    },
    ClipboardHistory(ClipboardHistoryEntry),
    OpenMainWindow,
    OpenViewer {
        session_id: String,
        title: String,
        package: Option<String>,
        media: MediaSession,
    },
    CallUpdated {
        session_id: String,
        device_name: String,
        call: Option<CallSnapshot>,
    },
    Toast(ToastKind, String),
    UpdateStatus(UpdateStatus),
    Quit,
}

pub enum UiCommand {
    SaveConfig(Box<Config>),
    SetAutostart(bool),
    SetContextMenu(bool),
    RefreshEnvironment,
    StartQrLogin {
        region: String,
        device_type: u32,
        identity_seed: String,
    },
    SetQrIdentitySeed(String),
    CancelQrLogin,
    RefreshCertificate,
    RemoveAccount,
    ScanDevices,
    Connect {
        peer: Peer,
        ble_address: Option<String>,
        device_type: u32,
        name: String,
    },
    CancelConnect,
    ReconnectSaved(SavedDevice),
    PauseAutoReconnect(String),
    RetryAutoReconnect(String),
    SetRinging {
        session_id: String,
        enabled: bool,
    },
    UpgradeP2p(String),
    Disconnect(String),
    FetchApps(String),
    OpenDesktop(String),
    OpenApp {
        session_id: String,
        package: String,
        title: String,
        prefer_phone_ime: bool,
    },
    OpenCamera {
        session_id: String,
        options: CameraOptions,
    },
    SetV4l2VirtualCamera {
        session_id: String,
        target: Option<(CameraOptions, PathBuf)>,
    },
    CloseMedia {
        session_id: String,
        media_id: String,
    },
    SendFiles {
        session_id: String,
        paths: Vec<PathBuf>,
    },
    CancelTransfer {
        session_id: String,
        task_id: String,
    },
    OpenReceivedDir,
    OpenTransferPath(PathBuf),
    OpenLogsDir,
    OpenUrl(String),
    SetClipboard {
        session_id: String,
        enabled: bool,
    },
    PublishClipboard {
        session_id: Option<String>,
        text: String,
    },
    SetRelay {
        session_id: String,
        enabled: bool,
    },
    OpenRelay {
        session_id: String,
    },
    SetCalling {
        session_id: String,
        enabled: bool,
    },
    SetAudioHandoff {
        session_id: String,
        enabled: bool,
    },
    SetDualVirtualCamera {
        session_id: String,
        enabled: bool,
    },
    ControlAudioHandoff {
        session_id: String,
        action: PlaybackAction,
    },
    StopAudioHandoffPlayback {
        session_id: String,
    },
    CallAction {
        session_id: String,
        action: CallCmd,
    },
    SaveAppWindowSize {
        package: String,
        size: WindowSize,
    },
    CheckUpdates,
    Shutdown,
}

pub fn build_snapshot(app: &AppState) -> StoreSnapshot {
    let mut sessions: Vec<SessionView> = app
        .sessions()
        .values()
        .filter(|c| c.is_connected())
        .map(|c| {
            let mut transfers: Vec<ActiveTransfer> = c
                .transfers
                .iter()
                .filter_map(|(task_id, task)| {
                    let direction = c
                        .transfer_directions
                        .get(task_id)
                        .copied()
                        .unwrap_or(TransferDirection::Send);
                    let event = task.state();
                    // Hide the always-on idle background receive listener until a transfer begins.
                    if direction == TransferDirection::Receive
                        && matches!(
                            event,
                            TransferEvent::Preparing | TransferEvent::WaitingForIncoming
                        )
                    {
                        return None;
                    }
                    Some(ActiveTransfer {
                        task_id: task_id.clone(),
                        direction,
                        event,
                    })
                })
                .collect();
            transfers.sort_by(|a, b| a.task_id.cmp(&b.task_id));
            SessionView {
                summary: c.summary(),
                connected: c.is_connected(),
                clipboard_enabled: c.clipboard_enabled(),
                relay_enabled: c.relay_enabled(),
                calling_enabled: c.calling_enabled(),
                audio_handoff_enabled: c.audio_handoff_enabled(),
                dual_vcam: c.dual_vcam_snapshot(),
                v4l2_vcam_active: c.v4l2_vcam_active(),
                relay_app: c.relay_app(),
                relay_content: c.relay_content(),
                call: c.call_snapshot(),
                audio_handoff: c.audio_handoff_snapshot(),
                apps: c.apps.clone(),
                transfers,
            }
        })
        .collect();
    sessions.sort_by(|a, b| a.summary.session_id.cmp(&b.summary.session_id));
    StoreSnapshot {
        config: app.config().clone(),
        account: app.account(),
        sessions,
        transfer_history: app.transfer_history.clone(),
    }
}

enum ReconnectOutcome {
    Connected {
        saved: SavedDevice,
        ble_address: Option<String>,
        session: Session,
    },
    NotFound(SavedDevice),
    TransientFailure(SavedDevice),
    AuthRejected {
        saved: SavedDevice,
        error: String,
    },
}

enum InternalEvent {
    QrFinished(Result<(hyperclix_core::account::Credentials, u32)>),
    Environment(Box<Environment>),
    ProfileLoaded {
        user_id: String,
        profile: RefreshedProfile,
    },
    ManualScanFinished {
        lan: Vec<LanEndpoint>,
        ble: Vec<BleDevice>,
        warning: Option<String>,
    },
    ReconnectRoundFinished {
        generation: u64,
        used_ble: bool,
        wifi_adapter_id: Option<String>,
        outcomes: Vec<ReconnectOutcome>,
    },
    UpgradeFinished(Result<()>),
}

fn sync_reconnect(
    scheduler: &mut ReconnectScheduler,
    app: &AppState,
    last_states: &mut ReconnectStates,
    signals: &async_channel::Sender<AppSignal>,
) {
    let connected = app.connected_summaries();
    scheduler.reconcile(
        app.config(),
        app.account().is_some(),
        &connected,
        Instant::now(),
    );
    let states = scheduler.states();
    if states != *last_states {
        *last_states = states.clone();
        let _ = signals.try_send(AppSignal::ReconnectStates(states));
    }
}

fn cancel_reconnect_round(
    reconnect_task: &mut Option<JoinHandle<()>>,
    reconnect_gen: &mut u64,
    scheduler: &mut ReconnectScheduler,
) {
    if let Some(task) = reconnect_task.take() {
        task.abort();
        *reconnect_gen = reconnect_gen.wrapping_add(1);
    }
    scheduler.cancel_in_flight(Instant::now());
}

/// Single Tokio background actor owning `AppState` and pushing signals into GPUI.
pub async fn run_actor(
    mut app: AppState,
    mut cmds: mpsc::UnboundedReceiver<UiCommand>,
    cmd_tx: mpsc::UnboundedSender<UiCommand>,
    signals: async_channel::Sender<AppSignal>,
) {
    let mut media_controls = MediaControls::new(cmd_tx);
    let (int_tx, mut int_rx) = mpsc::unbounded_channel::<InternalEvent>();
    let mut qr_task: Option<JoinHandle<()>> = None;
    let mut pending_qr_seed = String::new();
    let mut manual_scan_task: Option<JoinHandle<()>> = None;
    let mut reconnect_task: Option<JoinHandle<()>> = None;
    let mut reconnect_gen = 0u64;
    let mut scheduler = ReconnectScheduler::default();
    let mut last_reconnect_states = ReconnectStates::new();
    let mut next_clip_id = 1u64;
    let connect_cancel = Arc::new(Notify::new());

    // Initial environment probe, account profile refresh & startup auto-reconnect scheduling.
    spawn_env_probe(&app, int_tx.clone());
    if let Some(acc) = app.account() {
        spawn_profile_fetch(acc, int_tx.clone(), signals.clone());
    }
    sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);

    let mut emit = async |app: &AppState| {
        let snapshot = build_snapshot(app);
        let current = SessionView::active_handoff(&snapshot.sessions)
            .map(|(session, handoff)| (session.summary.session_id.as_str(), handoff));
        if let Err(err) = media_controls.sync(current).await {
            tracing::warn!("system media controls update failed: {err:#}");
        }
        let _ = signals.try_send(AppSignal::Snapshot(Box::new(snapshot)));
    };

    loop {
        let next_reconnect = if reconnect_task.is_none() && manual_scan_task.is_none() {
            scheduler.next_deadline()
        } else {
            None
        };
        tokio::select! {
            _ = async {
                match next_reconnect {
                    Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if let Some(round) = scheduler.take_due_round(app.config(), Instant::now()) {
                    if let Ok((account, opts, wifi_adapter_id, sink)) = app.prepare_connect() {
                        let states = scheduler.states();
                        if states != last_reconnect_states {
                            last_reconnect_states = states.clone();
                            let _ = signals.try_send(AppSignal::ReconnectStates(states));
                        }
                        reconnect_gen = reconnect_gen.wrapping_add(1);
                        let generation = reconnect_gen;
                        let job = ReconnectRoundJob {
                            generation,
                            round,
                            account,
                            opts,
                            wifi_adapter_id,
                            cfg: app.config().clone(),
                            ble_filter: app.ble_filter(),
                            sink,
                            tx: int_tx.clone(),
                        };
                        reconnect_task = Some(tokio::spawn(run_reconnect_round(job)));
                    } else {
                        scheduler.cancel_in_flight(Instant::now());
                        sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                    }
                }
            }
            Some(internal) = int_rx.recv() => {
                match internal {
                    InternalEvent::QrFinished(Ok((creds, device_type))) => {
                        qr_task = None;
                        cancel_reconnect_round(&mut reconnect_task, &mut reconnect_gen, &mut scheduler);
                        let seed = hyperclix_core::normalize_identity_seed(Some(&pending_qr_seed))
                            .map(str::to_owned);
                        match app.finish_login(creds, device_type, seed.as_deref()).await {
                            Ok(()) => {
                                pending_qr_seed.clear();
                                let acc = app.account();
                                let name = acc
                                    .as_ref()
                                    .and_then(|a| a.nickname.clone())
                                    .or_else(|| acc.as_ref().map(|a| a.user_id.clone()))
                                    .unwrap_or_default();
                                sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                                emit(&app).await;
                                if let Some(acc) = acc {
                                    spawn_profile_fetch(acc, int_tx.clone(), signals.clone());
                                }
                                let _ = signals.try_send(AppSignal::QrCompleted { account: name });
                            }
                            Err(err) => {
                                sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                                let _ = signals.try_send(AppSignal::QrError(format!("{err:#}")));
                            }
                        }
                    }
                    InternalEvent::QrFinished(Err(err)) => {
                        qr_task = None;
                        let _ = signals.try_send(AppSignal::QrError(format!("{err:#}")));
                    }
                    InternalEvent::Environment(env) => {
                        scheduler.set_bluetooth_available(env.bluetooth);
                        sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                        let _ = signals.try_send(AppSignal::Environment(env));
                    }
                    InternalEvent::ProfileLoaded { user_id, profile } => {
                        app.set_account_profile(&user_id, profile.nickname, profile.avatar_path);
                        emit(&app).await;
                        if let Some(bytes) = profile.avatar_bytes {
                            let _ = signals.try_send(AppSignal::AccountAvatar { user_id, bytes });
                        }
                    }
                    InternalEvent::ManualScanFinished { lan, ble, warning } => {
                        manual_scan_task = None;
                        let _ = signals.try_send(AppSignal::ScanFinished { lan, ble, warning });
                    }
                    InternalEvent::ReconnectRoundFinished {
                        generation,
                        used_ble,
                        wifi_adapter_id,
                        outcomes,
                    } => {
                        if generation != reconnect_gen {
                            for outcome in outcomes {
                                if let ReconnectOutcome::Connected { session, .. } = outcome {
                                    let _ = session.close().await;
                                }
                            }
                            continue;
                        }
                        reconnect_task = None;
                        let mut summary_outcomes = Vec::with_capacity(outcomes.len());
                        let mut any_connected = false;
                        for outcome in outcomes {
                            match outcome {
                                ReconnectOutcome::Connected {
                                    saved,
                                    ble_address,
                                    session,
                                } => {
                                    if app.account().is_none() || !app.config().auto_connect {
                                        let _ = session.close().await;
                                        continue;
                                    }
                                    match app.adopt_session(session, wifi_adapter_id.clone()).await {
                                        Ok(session_id) => {
                                            let display_name = app
                                                .connection(&session_id)
                                                .map(|c| device_display_name(&c.summary()))
                                                .unwrap_or_else(|_| saved.name.clone());
                                            remember_connected_device(
                                                &mut app,
                                                &session_id,
                                                ble_address,
                                                saved.device_type,
                                                saved.name.clone(),
                                            )
                                            .await;
                                            summary_outcomes
                                                .push((saved.id, AttemptOutcome::Connected));
                                            any_connected = true;
                                            let msg = app.config().language.format(
                                                "app.toast.autoReconnected",
                                                &[("name", &display_name)],
                                            );
                                            let _ = signals
                                                .try_send(AppSignal::Toast(ToastKind::Success, msg));
                                        }
                                        Err(err) => {
                                            if err.to_string().contains("already connected") {
                                                summary_outcomes
                                                    .push((saved.id, AttemptOutcome::Connected));
                                            } else {
                                                tracing::debug!(
                                                    device = %saved.name,
                                                    "auto-reconnect adopt failed: {err:#}"
                                                );
                                                summary_outcomes.push((
                                                    saved.id,
                                                    AttemptOutcome::TransientFailure,
                                                ));
                                            }
                                        }
                                    }
                                }
                                ReconnectOutcome::AuthRejected { saved, error } => {
                                    tracing::warn!(
                                        device = %saved.name,
                                        "auto-reconnect auth rejected: {error}"
                                    );
                                    summary_outcomes
                                        .push((saved.id, AttemptOutcome::AuthRejected));
                                    let msg = app.config().language.format(
                                        "app.toast.autoReconnectAuthFailed",
                                        &[("name", &saved.name)],
                                    );
                                    let _ = signals
                                        .try_send(AppSignal::Toast(ToastKind::Warning, msg));
                                }
                                ReconnectOutcome::NotFound(saved) => {
                                    summary_outcomes.push((saved.id, AttemptOutcome::NotFound));
                                }
                                ReconnectOutcome::TransientFailure(saved) => {
                                    summary_outcomes
                                        .push((saved.id, AttemptOutcome::TransientFailure));
                                }
                            }
                        }
                        scheduler.finish_round(
                            &summary_outcomes,
                            used_ble,
                            app.config().lan_adapter_id.is_some(),
                            Instant::now(),
                        );
                        sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                        if any_connected {
                            emit(&app).await;
                        }
                    }
                    InternalEvent::UpgradeFinished(res) => {
                        if let Err(err) = res {
                            let _ = signals
                                .try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        emit(&app).await;
                    }
                }
            }
            Some(cmd) = cmds.recv() => {
                match cmd {
                    UiCommand::Shutdown => {
                        if let Some(t) = qr_task.take() {
                            t.abort();
                        }
                        if let Some(t) = manual_scan_task.take() {
                            t.abort();
                        }
                        if let Some(t) = reconnect_task.take() {
                            t.abort();
                        }
                        break;
                    }
                    UiCommand::SaveConfig(next) => {
                        let prev = app.config().clone();
                        let affects_reconnect = prev.auto_connect != next.auto_connect
                            || prev.lan_adapter_id != next.lan_adapter_id
                            || prev.wifi_adapter_id != next.wifi_adapter_id
                            || prev.saved_devices != next.saved_devices;
                        if affects_reconnect {
                            cancel_reconnect_round(
                                &mut reconnect_task,
                                &mut reconnect_gen,
                                &mut scheduler,
                            );
                        }
                        match app.settings(*next).await {
                            Ok(()) => {
                                for saved in &app.config().saved_devices {
                                    let newly_enabled = saved.auto_connect
                                        && !prev
                                            .saved_devices
                                            .iter()
                                            .any(|old| old.id == saved.id && old.auto_connect);
                                    if newly_enabled {
                                        scheduler.unsuppress_device(&saved.id);
                                    }
                                }
                                sync_reconnect(
                                    &mut scheduler,
                                    &app,
                                    &mut last_reconnect_states,
                                    &signals,
                                );
                                emit(&app).await;
                                spawn_env_probe(&app, int_tx.clone());
                            }
                            Err(err) => {
                                sync_reconnect(
                                    &mut scheduler,
                                    &app,
                                    &mut last_reconnect_states,
                                    &signals,
                                );
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                                emit(&app).await;
                            }
                        }
                    }
                    UiCommand::SetAutostart(enabled) => {
                        match config::autostart(Some(enabled)).await {
                            Ok(_) => spawn_env_probe(&app, int_tx.clone()),
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::SetContextMenu(enabled) => {
                        match crate::sys::set_context_menu_enabled(enabled).await {
                            Ok(outcome) => {
                                if let Some(warn) = outcome.modern_warning {
                                    tracing::warn!("context menu modern toggle notice: {warn}");
                                    let msg = if enabled {
                                        app.config()
                                            .language
                                            .text("settings.contextMenuClassicOnly")
                                            .to_owned()
                                    } else {
                                        warn
                                    };
                                    let _ = signals.try_send(AppSignal::Toast(ToastKind::Warning, msg));
                                }
                                spawn_env_probe(&app, int_tx.clone());
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                                spawn_env_probe(&app, int_tx.clone());
                            }
                        }
                    }
                    UiCommand::RefreshEnvironment => {
                        spawn_env_probe(&app, int_tx.clone());
                    }
                    UiCommand::StartQrLogin {
                        region,
                        device_type,
                        identity_seed,
                    } => {
                        if let Some(t) = qr_task.take() {
                            t.abort();
                        }
                        pending_qr_seed = identity_seed;
                        let lang_tag = app.config().language.tag().to_owned();
                        let sig = signals.clone();
                        let tx = int_tx.clone();
                        qr_task = Some(tokio::spawn(async move {
                            match QrLogin::begin(&region, &lang_tag).await {
                                Ok(qr) => {
                                    if let Some(png_bytes) = decode_data_url(&qr.info.image_data_url) {
                                        let _ = sig.try_send(AppSignal::QrReady {
                                            region: region.clone(),
                                            png_bytes,
                                            expires_in_secs: qr.info.expires_in_secs,
                                        });
                                        let res = qr.wait().await.map(|creds| (creds, device_type));
                                        let _ = tx.send(InternalEvent::QrFinished(res));
                                    } else {
                                        let _ = sig.try_send(AppSignal::QrError("invalid QR image payload".into()));
                                    }
                                }
                                Err(err) => {
                                    let _ = sig.try_send(AppSignal::QrError(format!("{err:#}")));
                                }
                            }
                        }));
                    }
                    UiCommand::SetQrIdentitySeed(seed) => {
                        pending_qr_seed = seed;
                    }
                    UiCommand::CancelQrLogin => {
                        if let Some(t) = qr_task.take() {
                            t.abort();
                        }
                        pending_qr_seed.clear();
                    }
                    UiCommand::RefreshCertificate => {
                        match app.refresh_certificate().await {
                            Ok(()) => {
                                emit(&app).await;
                                if let Some(acc) = app.account() {
                                    spawn_profile_fetch(acc, int_tx.clone(), signals.clone());
                                }
                                let msg = app.config().language.text("app.toast.certRefreshed").to_owned();
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Success, msg));
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::RemoveAccount => {
                        cancel_reconnect_round(
                            &mut reconnect_task,
                            &mut reconnect_gen,
                            &mut scheduler,
                        );
                        match app.remove_account().await {
                            Ok(()) => {
                                sync_reconnect(
                                    &mut scheduler,
                                    &app,
                                    &mut last_reconnect_states,
                                    &signals,
                                );
                                emit(&app).await;
                                let msg = app.config().language.text("app.toast.accountRemoved").to_owned();
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Info, msg));
                            }
                            Err(err) => {
                                sync_reconnect(
                                    &mut scheduler,
                                    &app,
                                    &mut last_reconnect_states,
                                    &signals,
                                );
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::ScanDevices => {
                        cancel_reconnect_round(
                            &mut reconnect_task,
                            &mut reconnect_gen,
                            &mut scheduler,
                        );
                        if let Some(t) = manual_scan_task.take() {
                            t.abort();
                        }
                        manual_scan_task = Some(spawn_scan(&app, int_tx.clone()));
                        sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                    }
                    UiCommand::CancelConnect => {
                        connect_cancel.notify_waiters();
                    }
                    UiCommand::Connect {
                        peer,
                        ble_address,
                        device_type,
                        name,
                    } => {
                        cancel_reconnect_round(
                            &mut reconnect_task,
                            &mut reconnect_gen,
                            &mut scheduler,
                        );
                        scheduler.unsuppress_matching_peer(
                            &app.config().saved_devices,
                            None,
                            ble_address.as_deref(),
                            Some(&name),
                        );
                        let _ = signals.try_send(AppSignal::Connecting(Some(name.clone())));
                        let res = tokio::select! {
                            r = app.connect(peer) => Some(r),
                            _ = connect_cancel.notified() => None,
                        };
                        let _ = signals.try_send(AppSignal::Connecting(None));
                        match res {
                            Some(Ok(session_id)) => {
                                if let Ok(conn) = app.connection(&session_id) {
                                    let s = conn.summary();
                                    scheduler.unsuppress_matching_peer(
                                        &app.config().saved_devices,
                                        Some(&s.device_id),
                                        s.ble_address.as_deref(),
                                        Some(&device_display_name(&s)),
                                    );
                                }
                                remember_connected_device(&mut app, &session_id, ble_address, device_type, name).await;
                                sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                                emit(&app).await;
                            }
                            Some(Err(err)) => {
                                sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                                emit(&app).await;
                            }
                            None => {
                                sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                                let msg = app.config().language.text("app.toast.connectCancelled").to_owned();
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Info, msg));
                                emit(&app).await;
                            }
                        }
                    }
                    UiCommand::ReconnectSaved(saved) => {
                        cancel_reconnect_round(
                            &mut reconnect_task,
                            &mut reconnect_gen,
                            &mut scheduler,
                        );
                        scheduler.unsuppress_device(&saved.id);
                        let _ = signals.try_send(AppSignal::Connecting(Some(saved.name.clone())));
                        let (lan, ble) = run_discovery_once(&app).await;
                        if let Some((peer, ble_addr)) =
                            match_saved_peer(&saved, &lan, &ble, app.config())
                        {
                            match app.connect(peer).await {
                                Ok(session_id) => {
                                    remember_connected_device(
                                        &mut app,
                                        &session_id,
                                        ble_addr,
                                        saved.device_type,
                                        saved.name.clone(),
                                    )
                                    .await;
                                    emit(&app).await;
                                }
                                Err(err) => {
                                    let msg = app.config().language.format(
                                        "app.toast.reconnectFailed",
                                        &[("error", &err.to_string())],
                                    );
                                    let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, msg));
                                }
                            }
                        } else {
                            let msg = app.config().language.format(
                                "app.toast.reconnectFailed",
                                &[("error", "device not found nearby")],
                            );
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Warning, msg));
                        }
                        let _ = signals.try_send(AppSignal::Connecting(None));
                        sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                    }
                    UiCommand::PauseAutoReconnect(device_id) => {
                        if scheduler.is_attempting(&device_id) {
                            cancel_reconnect_round(
                                &mut reconnect_task,
                                &mut reconnect_gen,
                                &mut scheduler,
                            );
                        }
                        scheduler.suppress_device(&device_id);
                        sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                    }
                    UiCommand::RetryAutoReconnect(device_id) => {
                        cancel_reconnect_round(
                            &mut reconnect_task,
                            &mut reconnect_gen,
                            &mut scheduler,
                        );
                        scheduler.retry_now(
                            &device_id,
                            app.config(),
                            app.account().is_some(),
                            Instant::now(),
                        );
                        sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                    }
                    UiCommand::SetRinging { session_id, enabled } => {
                        if let Err(err) = app.set_ringing(&session_id, enabled).await {
                            tracing::warn!("ringer command failed: {err:#}");
                            let message = app.config().language.text("dashboard.ringFailed").to_owned();
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, message));
                        }
                    }
                    UiCommand::UpgradeP2p(session_id) => match app.prepare_upgrade(&session_id) {
                        Ok(session) => {
                            let tx = int_tx.clone();
                            tokio::spawn(async move {
                                let res = session.upgrade_to_p2p().await;
                                let _ = tx.send(InternalEvent::UpgradeFinished(res));
                            });
                        }
                        Err(err) => {
                            let _ = signals
                                .try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            emit(&app).await;
                        }
                    },
                    UiCommand::Disconnect(session_id) => {
                        if let Ok(conn) = app.connection(&session_id) {
                            scheduler.suppress_session(&conn.summary(), app.config());
                        }
                        if let Err(err) = app.disconnect(&session_id).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                        emit(&app).await;
                    }
                    UiCommand::FetchApps(session_id) => {
                        match app.fetch_apps(&session_id).await {
                            Ok(apps) => {
                                let _ = signals.try_send(AppSignal::AppsLoaded {
                                    session_id,
                                    apps: apps.to_vec(),
                                });
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::AppsLoaded {
                                    session_id,
                                    apps: Vec::new(),
                                });
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::OpenDesktop(session_id) => {
                        open_desktop_viewer(&mut app, session_id, false, &signals).await;
                    }
                    UiCommand::OpenApp {
                        session_id,
                        package,
                        title,
                        prefer_phone_ime,
                    } => {
                        let remembered = app.config().app_window_sizes.get(&package).copied();
                        let opts = AppOptions {
                            width: remembered.map(|s| s.width),
                            height: remembered.map(|s| s.height),
                            density: None,
                            prefer_phone_ime,
                        };
                        match app.open_app(&session_id, &package, opts, None).await {
                            Ok(media) => {
                                let _ = signals.try_send(AppSignal::OpenViewer {
                                    session_id,
                                    title,
                                    package: Some(package),
                                    media,
                                });
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::OpenCamera {
                        session_id,
                        options,
                    } => {
                        let title = app.config().language.text("viewer.phoneCamera").to_owned();
                        match app.open_camera(&session_id, options).await {
                            Ok(media) => {
                                let _ = signals.try_send(AppSignal::OpenViewer {
                                    session_id,
                                    title,
                                    package: None,
                                    media,
                                });
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::SetV4l2VirtualCamera { session_id, target } => {
                        if let Err(err) = app.set_v4l2_virtual_camera(&session_id, target).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        emit(&app).await;
                    }
                    UiCommand::CloseMedia { session_id, media_id } => {
                        let _ = app.close_media(&session_id, &media_id).await;
                    }
                    UiCommand::SendFiles { session_id, paths } => {
                        if let Err(err) = app.transfer(&session_id, Some(paths)) {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        } else {
                            let msg = app.config().language.text("app.toast.sentToPhone").to_owned();
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Info, msg));
                            emit(&app).await;
                        }
                    }
                    UiCommand::CancelTransfer { session_id, task_id } => {
                        app.cancel_transfer(&session_id, &task_id);
                        emit(&app).await;
                    }
                    UiCommand::OpenReceivedDir => {
                        if let Ok(path) = app.config().received_path() {
                            let _ = tokio::fs::create_dir_all(&path).await;
                            if let Err(err) = notify::open_path(path).await {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::OpenTransferPath(path) => {
                        let result = match tokio::fs::try_exists(&path).await {
                            Ok(true) => notify::open_path(path).await,
                            Ok(false) => {
                                let message = app.config().language.text("files.pathMissing").to_owned();
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Warning, message));
                                continue;
                            }
                            Err(err) => Err(err.into()),
                        };
                        if let Err(err) = result {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                    }
                    UiCommand::OpenLogsDir => {
                        let path = paths::logs_dir();
                        let _ = tokio::fs::create_dir_all(&path).await;
                        if let Err(err) = notify::open_path(path).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                    }
                    UiCommand::OpenUrl(url) => {
                        if let Err(err) = notify::open_url(&url).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                    }
                    UiCommand::SetClipboard { session_id, enabled } => {
                        if let Err(err) = app.set_clipboard(&session_id, enabled).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        emit(&app).await;
                    }
                    UiCommand::PublishClipboard { session_id, text } => {
                        let content = ClipboardContent {
                            text: Some(text),
                            html: None,
                            files: Vec::new(),
                        };
                        let targets: Vec<(String, String)> = match session_id {
                            Some(id) => app
                                .connection(&id)
                                .ok()
                                .map(|c| vec![(id, device_display_name(&c.summary()))])
                                .unwrap_or_default(),
                            None => app
                                .sessions()
                                .iter()
                                .filter(|(_, c)| c.clipboard_enabled())
                                .map(|(id, c)| (id.clone(), device_display_name(&c.summary())))
                                .collect(),
                        };
                        let mut sent = false;
                        for (id, name) in targets {
                            match app.publish(&id, &content).await {
                                Ok(()) => {
                                    sent = true;
                                    let _ = signals.try_send(AppSignal::ClipboardHistory(
                                        ClipboardHistoryEntry {
                                            id: next_clip_id,
                                            incoming: false,
                                            device_name: name,
                                            content: content.clone(),
                                            timestamp: short_time_label(),
                                        },
                                    ));
                                    next_clip_id += 1;
                                }
                                Err(err) => {
                                    let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                                }
                            }
                        }
                        if sent {
                            let msg = app.config().language.text("app.toast.sentToPhone").to_owned();
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Success, msg));
                        }
                    }
                    UiCommand::SetRelay { session_id, enabled } => {
                        if let Err(err) = app.set_relay(&session_id, enabled).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        emit(&app).await;
                    }
                    UiCommand::OpenRelay { session_id } => {
                        let title = app
                            .connection(&session_id)
                            .ok()
                            .and_then(|c| c.relay_app())
                            .map(|a| a.name)
                            .unwrap_or_else(|| app.config().language.text("dashboard.appRelay").to_owned());
                        let pkg = app
                            .connection(&session_id)
                            .ok()
                            .and_then(|c| c.relay_app())
                            .map(|a| a.package);
                        match app.open_relay(&session_id).await {
                            Ok(Some(media)) => {
                                let _ = signals.try_send(AppSignal::OpenViewer {
                                    session_id,
                                    title,
                                    package: pkg,
                                    media,
                                });
                            }
                            Ok(None) => {
                                let msg = app
                                    .config()
                                    .language
                                    .format("app.toast.openedTarget", &[("target", &title)]);
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Success, msg));
                            }
                            Err(err) => {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                        }
                    }
                    UiCommand::SetCalling { session_id, enabled } => {
                        if let Err(err) = app.set_calling(&session_id, enabled).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        emit(&app).await;
                    }
                    UiCommand::SetAudioHandoff { session_id, enabled } => {
                        if let Err(err) = app.set_audio_handoff(&session_id, enabled).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        emit(&app).await;
                    }
                    UiCommand::SetDualVirtualCamera { session_id, enabled } => {
                        if let Err(err) = app.set_dual_virtual_camera(&session_id, enabled).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                        emit(&app).await;
                    }
                    UiCommand::ControlAudioHandoff { session_id, action } => {
                        if let Ok(conn) = app.connection(&session_id)
                            && let Ok(ctrl) = conn.audio_handoff()
                            && let Err(err) = ctrl.control(action)
                        {
                            tracing::warn!("audio handoff control failed: {err:#}");
                        }
                    }
                    UiCommand::StopAudioHandoffPlayback { session_id } => {
                        if let Ok(conn) = app.connection(&session_id)
                            && let Ok(ctrl) = conn.audio_handoff()
                        {
                            ctrl.stop_playback();
                        }
                    }
                    UiCommand::CallAction { session_id, action } => {
                        if let Ok(conn) = app.connection(&session_id)
                            && let Ok(ctrl) = conn.calling()
                        {
                            let ctrl = ctrl.clone();
                            let res = match action {
                                CallCmd::Answer => ctrl.answer().await,
                                CallCmd::Reject => ctrl.reject().await,
                                CallCmd::Hangup => ctrl.hangup().await,
                                CallCmd::Silence => ctrl.silence().await,
                                CallCmd::SetMicMuted(m) => {
                                    ctrl.set_mic_muted(m);
                                    Ok(())
                                }
                                CallCmd::SetHold(true) => ctrl.hold().await,
                                CallCmd::SetHold(false) => ctrl.unhold().await,
                                CallCmd::TransferToPhone => ctrl.transfer_to_phone().await,
                            };
                            if let Err(err) = res {
                                let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                            }
                            let device_name = app
                                .connection(&session_id)
                                .map(|c| device_display_name(&c.summary()))
                                .unwrap_or_default();
                            let _ = signals.try_send(AppSignal::CallUpdated {
                                session_id,
                                device_name,
                                call: ctrl.current(),
                            });
                            emit(&app).await;
                        }
                    }
                    UiCommand::SaveAppWindowSize { package, size } => {
                        let mut next = app.config().clone();
                        next.app_window_sizes
                            .insert(package, WindowSize::normalized(size.width, size.height));
                        if app.settings(next).await.is_ok() {
                            emit(&app).await;
                        }
                    }
                    UiCommand::CheckUpdates => {
                        let _ = signals.try_send(AppSignal::UpdateStatus(UpdateStatus::Checking));
                        let sig = signals.clone();
                        tokio::spawn(async move {
                            let status = check_github_release().await;
                            let _ = sig.try_send(AppSignal::UpdateStatus(status));
                        });
                    }
                }
            }
            event = app.next_event() => {
                // Capture UI-relevant observations before AppState::handle consumes the event.
                let mut auto_mirror: Option<(String, bool)> = None;
                let mut call_session: Option<String> = None;
                let mut disconnected_session: Option<(String, SessionSummary)> = None;
                let mut transfer_done = false;
                match &event {
                    Event::Core(Ok(CoreEvent::ClipboardReceived { session_id, content })) => {
                        let device_name = app
                            .connection(session_id)
                            .map(|c| device_display_name(&c.summary()))
                            .unwrap_or_else(|_| session_id.clone());
                        let _ = signals.try_send(AppSignal::ClipboardHistory(
                            ClipboardHistoryEntry {
                                id: next_clip_id,
                                incoming: true,
                                device_name,
                                content: content.clone(),
                                timestamp: short_time_label(),
                            },
                        ));
                        next_clip_id += 1;
                    }
                    Event::Clipboard(Ok(content)) => {
                        let active_names: Vec<String> = app
                            .sessions()
                            .values()
                            .filter(|c| c.clipboard_enabled())
                            .map(|c| device_display_name(&c.summary()))
                            .collect();
                        if !active_names.is_empty() {
                            let _ = signals.try_send(AppSignal::ClipboardHistory(
                                ClipboardHistoryEntry {
                                    id: next_clip_id,
                                    incoming: false,
                                    device_name: active_names.join(", "),
                                    content: content.clone(),
                                    timestamp: short_time_label(),
                                },
                            ));
                            next_clip_id += 1;
                        }
                    }
                    Event::Core(Ok(CoreEvent::RelayScreenRequested {
                        session_id,
                        attach,
                        ..
                    })) => {
                        if app.config().auto_mirror {
                            auto_mirror = Some((session_id.clone(), *attach));
                        }
                    }
                    Event::Core(Ok(CoreEvent::CallUpdated { session_id, .. })) => {
                        call_session = Some(session_id.clone());
                    }
                    Event::Core(Ok(CoreEvent::SessionUpdated(summary)))
                        if summary.state == SessionState::Disconnected =>
                    {
                        disconnected_session = app
                            .connection(&summary.session_id)
                            .ok()
                            .filter(|c| c.is_connected())
                            .map(|c| {
                                let sum = c.summary();
                                (device_display_name(&sum), sum)
                            });
                    }
                    Event::Core(Ok(CoreEvent::Disconnected { session_id, .. })) => {
                        disconnected_session = app
                            .connection(session_id)
                            .ok()
                            .filter(|c| c.is_connected())
                            .map(|c| {
                                let sum = c.summary();
                                (device_display_name(&sum), sum)
                            });
                    }
                    Event::Core(Ok(CoreEvent::TransferUpdated { event: TransferEvent::Complete(_), .. })) => {
                        transfer_done = true;
                    }
                    _ => {}
                }

                match app.handle(event).await {
                    Ok(Some(Lifecycle::Open)) => {
                        let _ = signals.try_send(AppSignal::OpenMainWindow);
                    }
                    Ok(Some(Lifecycle::Quit)) => {
                        if let Some(t) = qr_task.take() {
                            t.abort();
                        }
                        if let Some(t) = manual_scan_task.take() {
                            t.abort();
                        }
                        if let Some(t) = reconnect_task.take() {
                            t.abort();
                        }
                        let _ = signals.try_send(AppSignal::Quit);
                        break;
                    }
                    Ok(Some(Lifecycle::OpenReceivedDir)) => {
                        if let Ok(path) = app.config().received_path() {
                            let _ = tokio::fs::create_dir_all(&path).await;
                            let _ = notify::open_path(path).await;
                        }
                    }
                    Ok(Some(Lifecycle::SendFiles { session_id, paths })) => {
                        if let Err(err) = app.transfer(&session_id, Some(paths)) {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        } else {
                            let msg = app.config().language.text("app.toast.sentToPhone").to_owned();
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Info, msg));
                        }
                    }
                    Ok(Some(Lifecycle::MirrorDesktop(session_id))) => {
                        open_desktop_viewer(&mut app, session_id, false, &signals).await;
                    }
                    Ok(Some(Lifecycle::ToggleClipboard(session_id, on))) => {
                        if let Err(err) = app.set_clipboard(&session_id, on).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                    }
                    Ok(Some(Lifecycle::ToggleRelay(session_id, on))) => {
                        if let Err(err) = app.set_relay(&session_id, on).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                    }
                    Ok(Some(Lifecycle::ToggleCalling(session_id, on))) => {
                        if let Err(err) = app.set_calling(&session_id, on).await {
                            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
                        }
                    }
                    Ok(Some(Lifecycle::Disconnect(session_id))) => {
                        if let Ok(conn) = app.connection(&session_id) {
                            scheduler.suppress_session(&conn.summary(), app.config());
                        }
                        let _ = app.disconnect(&session_id).await;
                        sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                    }
                    Ok(Some(Lifecycle::DisconnectAll)) => {
                        for summary in app.connected_summaries() {
                            scheduler.suppress_session(&summary, app.config());
                        }
                        app.disconnect_all_sessions().await;
                        sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!("desktop action failed: {err:#}");
                    }
                }

                if let Some((session_id, attach)) = auto_mirror {
                    open_desktop_viewer(&mut app, session_id, attach, &signals).await;
                }

                if let Some(session_id) = call_session {
                    let (device_name, call) = app
                        .connection(&session_id)
                        .ok()
                        .map(|c| (device_display_name(&c.summary()), c.call_snapshot()))
                        .unwrap_or_default();
                    let _ = signals.try_send(AppSignal::CallUpdated {
                        session_id,
                        device_name,
                        call,
                    });
                }

                if let Some((name, summary)) = disconnected_session {
                    let will_reconnect = scheduler.on_unexpected_disconnect(
                        &summary,
                        app.config(),
                        app.account().is_some(),
                        Instant::now(),
                    );
                    let key = if will_reconnect {
                        "app.toast.disconnectedReconnecting"
                    } else {
                        "app.disconnectedPrompt"
                    };
                    let msg = app.config().language.format(key, &[("name", &name)]);
                    let _ = signals.try_send(AppSignal::Toast(ToastKind::Warning, msg));
                    sync_reconnect(&mut scheduler, &app, &mut last_reconnect_states, &signals);
                }

                if transfer_done {
                    let msg = app
                        .config()
                        .language
                        .text("app.toast.transferComplete")
                        .to_owned();
                    let _ = signals.try_send(AppSignal::Toast(ToastKind::Success, msg));
                }

                emit(&app).await;
            }
        }
    }

    if let Err(err) = media_controls.sync(None).await {
        tracing::warn!("system media controls shutdown failed: {err:#}");
    }
    app.shutdown().await;
}

async fn open_desktop_viewer(
    app: &mut AppState,
    session_id: String,
    attach: bool,
    signals: &async_channel::Sender<AppSignal>,
) {
    let title = app
        .connection(&session_id)
        .map(|c| device_display_name(&c.summary()))
        .unwrap_or_else(|_| app.config().language.text("viewer.phoneDesktop").to_owned());
    let opened = if attach {
        app.attach_screen(&session_id, None).await
    } else {
        app.open_desktop(&session_id, None).await
    };
    match opened {
        Ok(media) => {
            let _ = signals.try_send(AppSignal::OpenViewer {
                session_id,
                title,
                package: None,
                media,
            });
        }
        Err(err) => {
            if attach {
                tracing::warn!(attach, "auto-open mirror failed: {err:#}");
            }
            let _ = signals.try_send(AppSignal::Toast(ToastKind::Error, format!("{err:#}")));
        }
    }
}

async fn remember_connected_device(
    app: &mut AppState,
    session_id: &str,
    ble_address: Option<String>,
    device_type: u32,
    fallback_name: String,
) {
    let Ok(conn) = app.connection(session_id) else {
        return;
    };
    let summary = conn.summary();
    let id = if !summary.device_id.is_empty() {
        summary.device_id.clone()
    } else if let Some(addr) = summary.ble_address.as_ref().or(ble_address.as_ref()) {
        addr.clone()
    } else {
        return;
    };
    let name = {
        let n = device_display_name(&summary);
        if n == summary.session_id {
            fallback_name
        } else {
            n
        }
    };
    let mut next = app.config().clone();
    next.upsert_saved_device(SavedDevice {
        id,
        name,
        ble_address: summary.ble_address.or(ble_address),
        device_type: if summary.device_type != 0 {
            summary.device_type
        } else {
            device_type
        },
        auto_connect: true,
    });
    let _ = app.settings(next).await;
}

/// Load any cached avatar off the UI thread first, then refresh public profile from the cloud.
fn spawn_profile_fetch(
    acc: AccountSummary,
    tx: mpsc::UnboundedSender<InternalEvent>,
    signals: async_channel::Sender<AppSignal>,
) {
    tokio::spawn(async move {
        if let Some(path) = acc.avatar_path.as_deref()
            && let Ok(bytes) = tokio::fs::read(path).await
            && !bytes.is_empty()
        {
            let _ = signals.try_send(AppSignal::AccountAvatar {
                user_id: acc.user_id.clone(),
                bytes,
            });
        }
        let dir = PathBuf::from(&acc.directory);
        match hyperclix_core::account::refresh_profile(&acc.user_id, &dir).await {
            Ok(profile) => {
                if profile.nickname.is_some() || profile.avatar_bytes.is_some() {
                    let _ = tx.send(InternalEvent::ProfileLoaded {
                        user_id: acc.user_id,
                        profile,
                    });
                }
            }
            Err(err) => {
                tracing::debug!("account profile refresh skipped: {err:#}");
            }
        }
    });
}

fn spawn_env_probe(app: &AppState, tx: mpsc::UnboundedSender<InternalEvent>) {
    let lan_id = app.config().lan_adapter_id.clone();
    let wifi_id = app.config().wifi_adapter_id.clone();
    let tray = app.tray_available();
    let notifications = app.notifications_available();
    tokio::spawn(async move {
        match probe_environment(lan_id, wifi_id, tray, notifications).await {
            Ok(env) => {
                let _ = tx.send(InternalEvent::Environment(Box::new(env)));
            }
            Err(err) => tracing::warn!("environment probe failed: {err:#}"),
        }
    });
}

async fn discover_all(
    lan_id: Option<String>,
    ble_filter: Option<[u8; 2]>,
) -> (Result<Vec<LanEndpoint>>, Result<Vec<BleDevice>>) {
    let lan_fut = async {
        match lan_id {
            Some(id) => discovery::discover_lan(&id, SCAN_DURATION, ble_filter).await,
            None => Ok(Vec::new()),
        }
    };
    let ble_fut = async {
        match ble_filter {
            Some(filter) => discovery::scan_ble(SCAN_DURATION, filter).await,
            None => Ok(Vec::new()),
        }
    };
    tokio::join!(lan_fut, ble_fut)
}

fn spawn_scan(app: &AppState, tx: mpsc::UnboundedSender<InternalEvent>) -> JoinHandle<()> {
    let lan_id = app.config().lan_adapter_id.clone();
    let ble_filter = app.ble_filter();
    tokio::spawn(async move {
        let (lan_res, ble_res) = discover_all(lan_id, ble_filter).await;
        let mut warnings = Vec::new();
        let lan = lan_res.unwrap_or_else(|e| {
            warnings.push(format!("LAN: {e}"));
            Vec::new()
        });
        let ble = ble_res.unwrap_or_else(|e| {
            warnings.push(format!("BLE: {e}"));
            Vec::new()
        });
        let warning = (!warnings.is_empty()).then(|| warnings.join(" · "));
        let _ = tx.send(InternalEvent::ManualScanFinished { lan, ble, warning });
    })
}

struct ReconnectRoundJob {
    generation: u64,
    round: DueRound,
    account: Account,
    opts: ConnectOptions,
    wifi_adapter_id: Option<String>,
    cfg: Config,
    ble_filter: Option<[u8; 2]>,
    sink: broadcast::Sender<CoreEvent>,
    tx: mpsc::UnboundedSender<InternalEvent>,
}

async fn run_reconnect_round(job: ReconnectRoundJob) {
    let ReconnectRoundJob {
        generation,
        round,
        account,
        opts,
        wifi_adapter_id,
        cfg,
        ble_filter,
        sink,
        tx,
    } = job;
    let mut used_ble = false;
    let mut lan = Vec::new();
    let mut outcomes = Vec::with_capacity(round.targets.len());
    let mut remaining = Vec::new();
    let mut lan_failed = HashSet::new();

    // Stage 1: Lightweight LAN mDNS probe; skip BLE completely if every due device reconnects on LAN.
    if let Some(lan_id) = cfg.lan_adapter_id.as_deref() {
        match discovery::discover_lan(lan_id, RECONNECT_LAN_SCAN, ble_filter).await {
            Ok(found) => lan = found,
            Err(err) => tracing::debug!("auto-reconnect LAN discovery failed: {err:#}"),
        }
        for saved in round.targets {
            if let Some(ep) = match_saved_lan(&saved, &lan, None, &cfg).cloned() {
                tracing::debug!(device = %saved.name, "auto-reconnect trying LAN endpoint");
                match connect_peer(account.clone(), opts.clone(), Peer::Lan(ep), sink.clone()).await
                {
                    Ok(session) => outcomes.push(ReconnectOutcome::Connected {
                        saved,
                        ble_address: None,
                        session,
                    }),
                    Err(err) if is_auth_rejection(&err) => {
                        outcomes.push(ReconnectOutcome::AuthRejected {
                            saved,
                            error: format!("{err:#}"),
                        });
                    }
                    Err(err) => {
                        tracing::debug!(device = %saved.name, "auto-reconnect LAN failed: {err:#}");
                        lan_failed.insert(saved.id.clone());
                        if round.allow_ble && ble_filter.is_some() {
                            remaining.push(saved);
                        } else {
                            outcomes.push(ReconnectOutcome::TransientFailure(saved));
                        }
                    }
                }
            } else {
                remaining.push(saved);
            }
        }
    } else {
        remaining = round.targets;
    }

    // Stage 2: On-demand BLE scan for targets not reached via LAN (hotspot, Direct, rotated MAC, BLE-only).
    if !remaining.is_empty()
        && round.allow_ble
        && let Some(filter) = ble_filter
    {
        used_ble = true;
        let ble = match discovery::scan_ble(RECONNECT_BLE_SCAN, filter).await {
            Ok(found) => found,
            Err(err) => {
                tracing::debug!("auto-reconnect BLE scan failed: {err:#}");
                Vec::new()
            }
        };
        for saved in remaining {
            if let Some(dev) = match_saved_ble(&saved, &ble).cloned() {
                let ep = (!lan_failed.contains(&saved.id))
                    .then(|| match_saved_lan(&saved, &lan, Some(&dev), &cfg).cloned())
                    .flatten();
                let ble_address = Some(dev.address.clone());
                let Some(peer) = Peer::nearby(ep.as_ref(), Some(&dev)) else {
                    outcomes.push(ReconnectOutcome::NotFound(saved));
                    continue;
                };
                tracing::debug!(device = %saved.name, "auto-reconnect trying BLE/nearby route");
                match connect_peer(account.clone(), opts.clone(), peer, sink.clone()).await {
                    Ok(session) => outcomes.push(ReconnectOutcome::Connected {
                        saved,
                        ble_address,
                        session,
                    }),
                    Err(err) if is_auth_rejection(&err) => {
                        outcomes.push(ReconnectOutcome::AuthRejected {
                            saved,
                            error: format!("{err:#}"),
                        });
                    }
                    Err(err) => {
                        tracing::debug!(
                            device = %saved.name,
                            "auto-reconnect BLE/nearby failed: {err:#}"
                        );
                        outcomes.push(ReconnectOutcome::TransientFailure(saved));
                    }
                }
            } else if lan_failed.contains(&saved.id) {
                outcomes.push(ReconnectOutcome::TransientFailure(saved));
            } else {
                outcomes.push(ReconnectOutcome::NotFound(saved));
            }
        }
    } else {
        for saved in remaining {
            if lan_failed.contains(&saved.id) {
                outcomes.push(ReconnectOutcome::TransientFailure(saved));
            } else {
                outcomes.push(ReconnectOutcome::NotFound(saved));
            }
        }
    }

    let _ = tx.send(InternalEvent::ReconnectRoundFinished {
        generation,
        used_ble,
        wifi_adapter_id,
        outcomes,
    });
}

async fn run_discovery_once(app: &AppState) -> (Vec<LanEndpoint>, Vec<BleDevice>) {
    let (lan, ble) = discover_all(app.config().lan_adapter_id.clone(), app.ble_filter()).await;
    (lan.unwrap_or_default(), ble.unwrap_or_default())
}

/// Decode a `data:image/...;base64,...` URL into raw bytes.
fn decode_data_url(data_url: &str) -> Option<Vec<u8>> {
    let (_, b64) = data_url.split_once(",")?;
    STANDARD.decode(b64.trim()).ok()
}

async fn check_github_release() -> UpdateStatus {
    let client = match reqwest::Client::builder()
        .user_agent(format!("HyperClix/{}", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => return UpdateStatus::Failed(e.to_string()),
    };
    let resp = match client.get(REPO_RELEASES_API).send().await {
        Ok(r) => r,
        Err(e) => return UpdateStatus::Failed(e.to_string()),
    };
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return UpdateStatus::NoRelease;
    }
    if !resp.status().is_success() {
        return UpdateStatus::Failed(format!("HTTP {}", resp.status()));
    }
    let json: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return UpdateStatus::Failed(e.to_string()),
    };
    let Some(tag) = json["tag_name"].as_str() else {
        return UpdateStatus::NoRelease;
    };
    let latest = tag.trim_start_matches('v');
    let current = env!("CARGO_PKG_VERSION");
    if is_newer_version(latest, current) {
        let url = json["html_url"]
            .as_str()
            .unwrap_or("https://github.com/ZeroFormStudio/HyperClix/releases")
            .to_owned();
        UpdateStatus::Available {
            version: latest.to_owned(),
            url,
        }
    } else {
        UpdateStatus::UpToDate
    }
}

fn is_newer_version(latest: &str, current: &str) -> bool {
    let parse = |v: &str| -> (u64, u64, u64, bool) {
        let (core, pre) = match v.split_once('-') {
            Some((c, _)) => (c, true),
            None => (v, false),
        };
        let mut parts = core.split('.').filter_map(|p| p.parse::<u64>().ok());
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            !pre,
        )
    };
    parse(latest) > parse(current)
}

#[cfg(test)]
mod tests {
    use super::{
        BleDevice, Config, LanEndpoint, Peer, SavedDevice, is_newer_version, match_saved_peer,
    };

    #[test]
    fn reconnect_preserves_ble_and_only_the_matching_lan_endpoint() {
        let mut cfg = Config {
            lan_adapter_id: Some("radio".into()),
            wifi_adapter_id: Some("radio".into()),
            ..Config::default()
        };
        let saved = SavedDevice {
            id: "phone".into(),
            name: "Phone".into(),
            ble_address: Some("AA:BB:CC:DD:EE:FF".into()),
            device_type: 1,
            auto_connect: true,
        };
        let ble = [BleDevice {
            address: saved.ble_address.clone().unwrap(),
            name: saved.name.clone(),
            device_type: 1,
            adapter_address: String::new(),
            adapter_address_type: String::new(),
            address_type: "random".into(),
            rssi: None,
            paired: false,
            same_account: Some(true),
            advertising_id: None,
        }];
        let mut lan = LanEndpoint::manual([192, 0, 2, 1].into(), 39880);
        let route = |cfg: &Config, endpoints: &[LanEndpoint]| {
            match_saved_peer(&saved, endpoints, &ble, cfg)
        };
        assert!(matches!(
            route(&cfg, &[]),
            Some((Peer::Nearby { lan: None, .. }, _))
        ));
        assert!(matches!(
            route(&cfg, std::slice::from_ref(&lan)),
            Some((Peer::Nearby { lan: None, .. }, _))
        ));
        lan.name = saved.name.clone();
        assert!(matches!(
            route(&cfg, std::slice::from_ref(&lan)),
            Some((Peer::Nearby { lan: Some(_), .. }, _))
        ));
        cfg.lan_adapter_id = None;
        assert!(matches!(
            route(&cfg, &[lan]),
            Some((Peer::Nearby { lan: None, .. }, _))
        ));
    }

    #[test]
    fn compares_semver_and_prerelease_versions() {
        assert!(is_newer_version("2.0.0", "2.0.0-alpha.1"));
        assert!(is_newer_version("2.1.0", "2.0.9"));
        assert!(!is_newer_version("2.0.0-alpha.1", "2.0.0"));
        assert!(!is_newer_version("2.0.0", "2.0.0"));
    }
}
