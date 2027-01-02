//! One application store. Core handles own their protocol tasks and publish to one sink.
use crate::{
    Lifecycle, TraySession, TraySnapshot,
    clipboard::ClipboardBridge,
    config::{self, Config},
    logs::{LogHub, LogReader, log_environment},
    media::{
        AudioHandoff, CallAudio, DualVirtualCameraSnapshot, MediaSession, PlaybackOptions,
        VcamEvent, VirtualCameraSink, dual_vcam::DualVirtualCamera,
    },
    notify::{self, Notifications},
    sys::{self, instance::Instance, tray::TrayHandle},
};
use anyhow::{Context, Result, ensure};
use hyperclix_core::{
    Account, AccountSummary, AppOptions, AudioHandoffController, AudioHandoffHub,
    AudioHandoffSnapshot, BleDevice, CallController, CallSnapshot, CameraOptions, CameraPreview,
    Clipboard, ClipboardContent, CoreEvent, LanEndpoint, LinkKind, MiShare, PhoneApp, PhoneControl,
    RelayApp, RelayContent, RelayMonitor, Screen, Session, SessionState, SessionSummary,
    TransferDirection, TransferEvent, TransferTask, WifiConcurrencyInfo, features::apps, net,
    paths, probe_wifi_concurrency,
};
use std::{collections::HashMap, net::Ipv4Addr, path::PathBuf, sync::Arc};
use tokio::sync::{broadcast, mpsc};

/// Human-readable device label derived from a `SessionSummary`.
pub fn device_display_name(summary: &SessionSummary) -> String {
    if !summary.display_name.is_empty() {
        summary.display_name.clone()
    } else if !summary.market_name.is_empty() {
        summary.market_name.clone()
    } else if !summary.device_id.is_empty() {
        summary.device_id.clone()
    } else {
        summary.session_id.clone()
    }
}

/// Establish an authenticated `Session` off the main actor loop without holding `AppState`.
pub(crate) async fn connect_peer(
    account: Account,
    opts: hyperclix_core::ConnectOptions,
    peer: Peer,
    sink: broadcast::Sender<CoreEvent>,
) -> Result<Session> {
    match peer {
        Peer::Nearby { lan, ble } => {
            Session::connect_nearby(account, lan.map(|ep| *ep), ble, opts, sink).await
        }
        Peer::Lan(ep) => Session::connect_lan(account, ep, opts, sink).await,
        Peer::Ble(dev) => Session::connect_ble(account, dev, opts, sink).await,
        Peer::BleToLan(dev) => Session::connect_ble_to_lan(account, dev, opts, sink).await,
        Peer::BleToDirect(dev) => Session::connect_ble_to_p2p(account, dev, opts, sink).await,
    }
}

/// Probe adapters, selected LAN/Wi-Fi readiness, and local desktop/media capabilities.
pub async fn probe_environment(
    lan_adapter_id: Option<String>,
    wifi_adapter_id: Option<String>,
    tray: bool,
    notifications: bool,
) -> Result<Environment> {
    let lan = match &lan_adapter_id {
        Some(id) => Some(net::check_lan(id).await),
        None => None,
    };
    let wifi = match &wifi_adapter_id {
        Some(id) => Some(probe_wifi_concurrency(id).await.map_err(Into::into)),
        None => None,
    };
    let adapters = net::adapters().await?;
    let (bluetooth, reason) = hyperclix_core::sys::ble::probe_available().await;
    if !bluetooth {
        tracing::info!(?reason, "Bluetooth unavailable");
    }
    let env = Environment {
        adapters,
        lan,
        wifi_adapter_id,
        wifi,
        bluetooth,
        system_clipboard: sys::clipboard::available().await,
        hw_decode: tokio::task::spawn_blocking(sys::hwaccel::probe)
            .await
            .ok()
            .flatten(),
        autostart: config::autostart(None).await,
        context_menu: sys::context_menu_status().await,
        tray,
        notifications,
    };
    log_environment(&env, lan_adapter_id.as_deref());
    Ok(env)
}

pub enum Peer {
    Nearby {
        lan: Option<Box<LanEndpoint>>,
        ble: BleDevice,
    },
    Lan(LanEndpoint),
    Ble(BleDevice),
    BleToLan(BleDevice),
    BleToDirect(BleDevice),
}

impl Peer {
    /// Preserve both discoveries until LAN reachability is known. Explicit menu
    /// actions use the single-transport variants instead.
    pub(crate) fn nearby(lan: Option<&LanEndpoint>, ble: Option<&BleDevice>) -> Option<Self> {
        match ble {
            Some(dev) => Some(Self::Nearby {
                lan: lan.cloned().map(Box::new),
                ble: dev.clone(),
            }),
            None => lan.cloned().map(Self::Lan),
        }
    }
}

pub struct Environment {
    pub adapters: Vec<net::Adapter>,
    pub lan: Option<Result<()>>,
    pub wifi_adapter_id: Option<String>,
    pub wifi: Option<Result<WifiConcurrencyInfo>>,
    pub bluetooth: bool,
    pub system_clipboard: bool,
    pub hw_decode: Option<String>,
    pub autostart: Result<bool>,
    pub context_menu: Option<sys::context_menu::ContextMenuStatus>,
    pub tray: bool,
    pub notifications: bool,
}

enum SessionHandle {
    Connecting(Box<SessionSummary>),
    Connected(Session),
}

pub struct Connection {
    handle: SessionHandle,
    wifi_adapter_id: Option<String>,
    last_lan_peer_ip: Option<Ipv4Addr>,
    phone: Option<PhoneControl>,
    clipboard: Option<Clipboard>,
    relay: Option<RelayMonitor>,
    calling: Option<CallController>,
    call_audio: Option<CallAudio>,
    audio_handoff: Option<AudioHandoffController>,
    audio_handoff_media: Option<AudioHandoff>,
    dual_vcam: Option<DualVirtualCamera>,
    pub media: HashMap<String, MediaSession>,
    pub apps: Vec<PhoneApp>,
    pub mirror_request: Option<(u64, bool)>,
    pub transfers: HashMap<String, TransferTask>,
    pub transfer_directions: HashMap<String, TransferDirection>,
    receive_task_id: Option<String>,
    receive_started: bool,
}

impl Connection {
    fn pending(summary: SessionSummary) -> Self {
        Self {
            handle: SessionHandle::Connecting(Box::new(summary)),
            wifi_adapter_id: None,
            last_lan_peer_ip: None,
            phone: None,
            clipboard: None,
            relay: None,
            calling: None,
            call_audio: None,
            audio_handoff: None,
            audio_handoff_media: None,
            dual_vcam: None,
            media: HashMap::new(),
            apps: vec![],
            mirror_request: None,
            transfers: HashMap::new(),
            transfer_directions: HashMap::new(),
            receive_task_id: None,
            receive_started: false,
        }
    }

    pub fn session(&self) -> Result<&Session> {
        match &self.handle {
            SessionHandle::Connecting(_) => anyhow::bail!("session is not ready"),
            SessionHandle::Connected(session) => Ok(session),
        }
    }

    pub fn summary(&self) -> SessionSummary {
        match &self.handle {
            SessionHandle::Connecting(summary) => (**summary).clone(),
            SessionHandle::Connected(session) => session.summary(),
        }
    }

    pub fn relay_app(&self) -> Option<RelayApp> {
        self.relay.as_ref()?.current_app()
    }
    pub fn relay_content(&self) -> Option<RelayContent> {
        self.relay.as_ref()?.current_content()
    }

    pub fn calling(&self) -> Result<&CallController> {
        self.calling.as_ref().context("calling disabled")
    }

    pub fn clipboard_enabled(&self) -> bool {
        self.clipboard.is_some()
    }

    pub fn relay_enabled(&self) -> bool {
        self.relay.is_some()
    }

    pub fn calling_enabled(&self) -> bool {
        self.calling.is_some()
    }

    pub fn audio_handoff_enabled(&self) -> bool {
        self.audio_handoff.is_some()
    }

    pub fn audio_handoff(&self) -> Result<&AudioHandoffController> {
        self.audio_handoff
            .as_ref()
            .context("audio handoff disabled")
    }

    pub fn audio_handoff_snapshot(&self) -> Option<AudioHandoffSnapshot> {
        self.audio_handoff.as_ref()?.current()
    }

    pub fn call_snapshot(&self) -> Option<CallSnapshot> {
        self.calling.as_ref()?.current()
    }

    pub fn dual_vcam_snapshot(&self) -> Option<DualVirtualCameraSnapshot> {
        self.dual_vcam.as_ref().map(DualVirtualCamera::snapshot)
    }

    pub fn dual_vcam_enabled(&self) -> bool {
        self.dual_vcam.is_some()
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.handle, SessionHandle::Connected(_))
    }

    pub fn find_desktop_media(&self) -> Option<&MediaSession> {
        self.media
            .values()
            .find(|m| !m.is_closed() && m.screen().is_some_and(|s| s.package().is_none()))
    }

    pub fn find_app_media(&self, package: &str) -> Option<&MediaSession> {
        self.media
            .values()
            .find(|m| !m.is_closed() && m.screen().is_some_and(|s| s.package() == Some(package)))
    }

    pub fn find_camera_media(&self) -> Option<&MediaSession> {
        self.media
            .values()
            .find(|m| !m.is_closed() && m.camera().is_some())
    }

    pub fn v4l2_vcam_active(&self) -> bool {
        self.media
            .values()
            .any(|m| !m.is_closed() && m.is_v4l2_vcam())
    }
}

pub enum Event {
    Core(Result<CoreEvent, broadcast::error::RecvError>),
    Clipboard(Result<ClipboardContent>),
    Notification(Result<(u32, Option<String>)>),
    VirtualCamera(VcamEvent),
    Lifecycle(Lifecycle),
}

/// Current UTC HH:MM:SS timestamp using only std (zero extra time crate).
pub(crate) fn short_time_label() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02} UTC")
}

/// Terminal transfers stay available after a device disconnects, until sign-out or exit.
pub struct TransferRecord {
    pub task_id: String,
    pub session_id: String,
    pub device_name: String,
    pub timestamp: String,
    pub direction: TransferDirection,
    pub event: TransferEvent,
}

pub struct AppState {
    config: Config,
    pub logs: LogHub,
    account: Option<Account>,
    sessions: HashMap<String, Connection>,
    pub(crate) transfer_history: Vec<Arc<TransferRecord>>,
    sink: broadcast::Sender<CoreEvent>,
    events: broadcast::Receiver<CoreEvent>,
    clipboard: ClipboardBridge,
    audio_handoff_hub: AudioHandoffHub,
    notifications: Option<Notifications>,
    tray: Option<TrayHandle>,
    vcam_tx: mpsc::UnboundedSender<VcamEvent>,
    vcam_rx: mpsc::UnboundedReceiver<VcamEvent>,
    lifecycle: mpsc::UnboundedReceiver<Lifecycle>,
    _instance: Instance,
}

impl AppState {
    /// A second invocation activates the running process and returns None.
    pub async fn start() -> Result<Option<Self>> {
        let (tx, lifecycle) = mpsc::unbounded_channel();
        let Some(instance) = Instance::acquire(tx.clone()).await? else {
            return Ok(None);
        };
        let config = Config::load(&paths::config_path()).await?;
        let logs = LogHub::install(config.level()?).await?;
        let account = if tokio::fs::try_exists(paths::account_dir()).await? {
            match Account::load(paths::account_dir()).await {
                Ok(a) => Some(a),
                Err(_) => {
                    tracing::warn!("saved account unavailable, sign in or refresh certificate");
                    None
                }
            }
        } else {
            None
        };
        let tray = TrayHandle::start(tx, config.language.resolved())
            .await
            .inspect_err(|e| tracing::warn!("tray unavailable: {e}"))
            .ok();
        let notifications = Notifications::new(&instance)
            .await
            .inspect_err(|e| tracing::warn!("notification service unavailable: {e}"))
            .ok();
        let (sink, events) = broadcast::channel(512);
        let (vcam_tx, vcam_rx) = mpsc::unbounded_channel();
        sys::sync_context_menu(&TraySnapshot::default(), config.language.resolved()).await;
        tracing::info!(
            signed_in = account.is_some(),
            device_type = account.as_ref().map(|a| a.device_type),
            region = account.as_ref().map(|a| a.region.as_str()),
            lan_selected = config.lan_adapter_id.is_some(),
            wifi_selected = config.wifi_adapter_id.is_some(),
            hw_decode_requested = config.hw_decode,
            auto_connect = config.auto_connect,
            tokio_workers = tokio::runtime::Handle::current().metrics().num_workers(),
            "application started"
        );
        Ok(Some(Self {
            config,
            logs,
            account,
            sessions: HashMap::new(),
            transfer_history: Vec::new(),
            sink,
            events,
            clipboard: ClipboardBridge::default(),
            audio_handoff_hub: AudioHandoffHub::default(),
            notifications,
            tray,
            vcam_tx,
            vcam_rx,
            lifecycle,
            _instance: instance,
        }))
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn log_reader(&self) -> LogReader {
        self.logs.reader()
    }

    pub fn ble_filter(&self) -> Option<[u8; 2]> {
        self.account.as_ref().map(Account::ble_account_filter)
    }

    pub fn tray_available(&self) -> bool {
        self.tray.is_some()
    }

    pub fn notifications_available(&self) -> bool {
        self.notifications.is_some()
    }

    pub fn tray_snapshot(&self) -> TraySnapshot {
        let mut sessions: Vec<TraySession> = self
            .sessions
            .values()
            .filter(|c| c.is_connected())
            .map(|c| {
                let s = c.summary();
                let name = device_display_name(&s);
                TraySession {
                    session_id: s.session_id,
                    device_name: name,
                    link_kind: s.link_kind,
                    clipboard_enabled: c.clipboard_enabled(),
                    relay_enabled: c.relay_enabled(),
                    calling_enabled: c.calling_enabled(),
                }
            })
            .collect();
        sessions.sort_by(|a, b| a.device_name.cmp(&b.device_name));
        TraySnapshot { sessions }
    }

    pub async fn sync_tray(&self) {
        let snapshot = self.tray_snapshot();
        if let Some(tray) = &self.tray {
            tray.set_snapshot(snapshot.clone()).await;
        }
        sys::sync_context_menu(&snapshot, self.config.language.resolved()).await;
    }

    pub async fn settings(&mut self, next: Config) -> Result<()> {
        let active = self
            .sessions
            .values()
            .any(Connection::is_connected)
            .then_some(&self.config);
        let prev_dir = self.config.received_dir.clone();
        let prev_flat = self.config.received_flat;
        let prev_vcam_cfg = (
            self.config.auto_virtual_camera,
            self.config.uses_native_virtual_camera(),
            self.config.virtual_camera_name.clone(),
            self.config.virtual_camera_resolution(),
            self.config.language,
        );
        self.config = next.save(&paths::config_path(), active).await?;
        self.logs.set_level(self.config.level()?)?;
        if let Some(tray) = &self.tray {
            tray.set_language(self.config.language.resolved()).await;
        }
        sys::sync_context_menu(&self.tray_snapshot(), self.config.language.resolved()).await;
        if prev_dir != self.config.received_dir || prev_flat != self.config.received_flat {
            self.rearm_idle_receivers();
        }
        let next_vcam_cfg = (
            self.config.auto_virtual_camera,
            self.config.uses_native_virtual_camera(),
            self.config.virtual_camera_name.clone(),
            self.config.virtual_camera_resolution(),
            self.config.language,
        );
        if prev_vcam_cfg != next_vcam_cfg {
            self.sync_dual_virtual_cameras(prev_vcam_cfg.0, prev_vcam_cfg.1)
                .await;
        }
        if !self.config.notify_on_transfer
            && let Some(n) = &mut self.notifications
        {
            let _ = n.clear_transfers(None).await;
        }
        Ok(())
    }

    async fn sync_dual_virtual_cameras(&mut self, prev_auto: bool, prev_native: bool) {
        let ids: Vec<String> = self.sessions.keys().cloned().collect();
        let native =
            self.config.uses_native_virtual_camera() && sys::virtual_camera_notice().is_none();
        for id in ids {
            let Some(conn) = self.sessions.get(&id) else {
                continue;
            };
            if !conn.is_connected() || conn.summary().link_kind == LinkKind::Ble {
                continue;
            }
            let currently_on = conn.dual_vcam_enabled();
            if !native {
                if currently_on {
                    let _ = self.set_dual_virtual_camera(&id, false).await;
                }
                continue;
            }
            if currently_on {
                let _ = self.set_dual_virtual_camera(&id, false).await;
                if let Err(err) = self.set_dual_virtual_camera(&id, true).await {
                    tracing::warn!("dual virtual camera re-registration failed: {err:#}");
                }
            } else if self.config.auto_virtual_camera
                && (!prev_auto || !prev_native)
                && let Err(err) = self.set_dual_virtual_camera(&id, true).await
            {
                tracing::warn!("dual virtual camera start failed: {err:#}");
            }
        }
    }

    pub fn account(&self) -> Option<AccountSummary> {
        self.account.as_ref().map(Account::summary)
    }

    pub fn set_account_profile(
        &mut self,
        user_id: &str,
        nickname: Option<String>,
        avatar_path: Option<PathBuf>,
    ) {
        if let Some(acc) = &mut self.account
            && acc.uid == user_id
        {
            if nickname.is_some() {
                acc.nickname = nickname;
            }
            if avatar_path.is_some() {
                acc.avatar_path = avatar_path;
            }
        }
    }

    fn identity(&self) -> Result<&Account> {
        self.account.as_ref().context("sign in first")
    }

    pub async fn finish_login(
        &mut self,
        creds: hyperclix_core::account::Credentials,
        device_type: u32,
        identity_seed: Option<&str>,
    ) -> Result<()> {
        self.disconnect_all().await;
        self.account = Some(
            Account::register(
                paths::account_dir(),
                Some(hyperclix_core::LoginRequest {
                    creds: &creds,
                    device_type,
                    identity_seed,
                }),
            )
            .await?,
        );
        self.transfer_history.clear();
        Ok(())
    }

    pub async fn refresh_certificate(&mut self) -> Result<()> {
        self.account = Some(Account::register(paths::account_dir(), None).await?);
        Ok(())
    }

    pub async fn remove_account(&mut self) -> Result<()> {
        self.disconnect_all().await;
        tokio::task::spawn_blocking(|| Account::remove(paths::account_dir())).await??;
        self.account = None;
        self.transfer_history.clear();
        Ok(())
    }

    pub fn sessions(&self) -> &HashMap<String, Connection> {
        &self.sessions
    }
    pub(crate) fn connected_summaries(&self) -> Vec<SessionSummary> {
        self.sessions
            .values()
            .filter(|c| c.is_connected())
            .map(Connection::summary)
            .collect()
    }
    pub fn connection(&self, id: &str) -> Result<&Connection> {
        self.sessions.get(id).context("unknown session")
    }
    fn connection_mut(&mut self, id: &str) -> Result<&mut Connection> {
        self.sessions.get_mut(id).context("unknown session")
    }

    pub(crate) fn prepare_connect(
        &self,
    ) -> Result<(
        Account,
        hyperclix_core::ConnectOptions,
        Option<String>,
        broadcast::Sender<CoreEvent>,
    )> {
        let account = self.identity()?.clone();
        let opts = self.config.connect_options();
        let wifi_adapter_id = opts.wifi_adapter(account.device_type).map(str::to_owned);
        Ok((account, opts, wifi_adapter_id, self.sink.clone()))
    }

    pub async fn connect(&mut self, peer: Peer) -> Result<String> {
        let (account, opts, wifi_adapter_id, sink) = self.prepare_connect()?;
        let future = connect_peer(account, opts, peer, sink);
        tokio::pin!(future);
        // Reduce the early Connecting and Authenticating updates before the handle is ready.
        let session = loop {
            tokio::select! {
                result = &mut future => break result?,
                event = self.events.recv() => self.process_core(event).await,
            }
        };
        self.adopt_session(session, wifi_adapter_id).await
    }

    pub(crate) async fn adopt_session(
        &mut self,
        session: Session,
        wifi_adapter_id: Option<String>,
    ) -> Result<String> {
        let summary = session.summary();
        ensure!(
            summary.state != SessionState::Disconnected,
            "session closed during authentication"
        );
        let id = summary.session_id.clone();
        if !summary.device_id.is_empty()
            && self.sessions.iter().any(|(other_id, c)| {
                other_id != &id && c.is_connected() && c.summary().device_id == summary.device_id
            })
        {
            let _ = session.close().await;
            self.forget(&id).await;
            anyhow::bail!("device is already connected");
        }
        let ip_link = summary.link_kind != LinkKind::Ble;
        let lan_peer_ip = (summary.link_kind == LinkKind::Lan)
            .then_some(summary.peer_ip)
            .flatten();
        let entry = self
            .sessions
            .entry(id.clone())
            .or_insert_with(|| Connection::pending(summary));
        entry.handle = SessionHandle::Connected(session);
        entry.wifi_adapter_id = wifi_adapter_id;
        if lan_peer_ip.is_some() {
            entry.last_lan_peer_ip = lan_peer_ip;
        }
        if self.config.auto_clipboard
            && let Err(e) = self.set_clipboard(&id, true).await
        {
            tracing::warn!("clipboard start failed: {e}");
        }
        if ip_link {
            self.start_ip_features(&id).await;
        }
        self.arm_receive(&id);
        self.sync_tray().await;
        Ok(id)
    }

    fn arm_receive(&mut self, id: &str) {
        let Ok(dest) = self.config.received_path() else {
            tracing::warn!("cannot arm automatic file receive: invalid received directory");
            return;
        };
        let flat = self.config.received_flat;
        let local_name = self.config.connect_options().name;
        let Some(conn) = self.sessions.get_mut(id) else {
            return;
        };
        if conn.receive_task_id.is_some() {
            return;
        }
        let Ok(session) = conn.session() else {
            return;
        };
        if session.summary().state == SessionState::Disconnected {
            return;
        }
        let task = MiShare::new(session.clone(), local_name).receive_files(dest, flat);
        let task_id = task.id().to_owned();
        conn.transfer_directions
            .insert(task_id.clone(), TransferDirection::Receive);
        conn.transfers.insert(task_id.clone(), task);
        conn.receive_task_id = Some(task_id);
        conn.receive_started = false;
    }

    fn rearm_idle_receivers(&mut self) {
        let ids: Vec<String> = self.sessions.keys().cloned().collect();
        for id in ids {
            let rearm = if let Some(conn) = self.sessions.get_mut(&id)
                && !conn.receive_started
                && let Some(task_id) = conn.receive_task_id.take()
            {
                if let Some(task) = conn.transfers.remove(&task_id) {
                    task.cancel();
                }
                conn.transfer_directions.remove(&task_id);
                true
            } else {
                false
            };
            if rearm {
                self.arm_receive(&id);
            }
        }
    }

    async fn start_ip_features(&mut self, id: &str) {
        if let Some(conn) = self.sessions.get_mut(id)
            && let Ok(session) = conn.session()
        {
            conn.phone = PhoneControl::start(session, self.config.connect_options().name);
        }
        if self.config.auto_relay
            && let Err(e) = self.set_relay(id, true).await
        {
            tracing::warn!("relay start failed: {e}");
        }
        if self.config.auto_calling
            && let Err(e) = self.set_calling(id, true).await
        {
            tracing::warn!("calling start failed: {e}");
        }
        if self.config.auto_audio_handoff
            && let Err(e) = self.set_audio_handoff(id, true).await
        {
            tracing::warn!("audio handoff start failed: {e}");
        }
        if self.config.auto_virtual_camera
            && self.config.uses_native_virtual_camera()
            && sys::virtual_camera_notice().is_none()
            && let Err(e) = self.set_dual_virtual_camera(id, true).await
        {
            tracing::warn!("dual virtual camera registration failed: {e:#}");
        }
    }

    pub async fn set_dual_virtual_camera(&mut self, id: &str, on: bool) -> Result<()> {
        if on {
            ensure!(
                self.config.uses_native_virtual_camera(),
                "dual virtual camera requires PipeWire or Windows 11 Media Foundation"
            );
            if let Some(notice) = sys::virtual_camera_notice() {
                anyhow::bail!("{}", self.config.language.text(notice));
            }
            let device_name = {
                let conn = self.connection(id)?;
                if conn.dual_vcam.is_some() {
                    return Ok(());
                }
                ensure!(
                    conn.summary().link_kind != LinkKind::Ble,
                    "virtual camera requires a LAN or Wi-Fi Direct connection"
                );
                device_display_name(&conn.summary())
            };
            let (width, height) = self.config.virtual_camera_resolution();
            let dual = DualVirtualCamera::register(
                id.to_owned(),
                &device_name,
                &self.config.virtual_camera_name,
                width,
                height,
                self.config.language,
                self.vcam_tx.clone(),
            )
            .await?;
            self.connection_mut(id)?.dual_vcam = Some(dual);
        } else {
            let active_media = {
                let conn = self.connection_mut(id)?;
                let Some(dual) = conn.dual_vcam.take() else {
                    return Ok(());
                };
                dual.active_media_id
                    .as_deref()
                    .and_then(|mid| conn.media.remove(mid))
            };
            if let Some(media) = active_media {
                let _ = media.close().await;
            }
        }
        Ok(())
    }

    pub async fn set_ringing(&self, id: &str, enabled: bool) -> Result<()> {
        self.connection(id)?
            .phone
            .as_ref()
            .context("phone control unavailable")?
            .set_ringing(enabled)
            .await
    }

    pub fn prepare_upgrade(&self, id: &str) -> Result<Session> {
        let conn = self.connection(id)?;
        ensure!(
            conn.summary().link_kind == LinkKind::Ble,
            "Wi-Fi Direct upgrade is only supported from a Bluetooth session"
        );
        ensure!(
            conn.wifi_adapter_id.is_some(),
            "Wi-Fi Direct requires a PC (4) identity and a selected adapter"
        );
        ensure!(
            conn.wifi_adapter_id == self.config.wifi_adapter_id,
            "Wi-Fi Direct adapter changed, reconnect before upgrading"
        );
        conn.session().cloned()
    }

    pub async fn upgrade(&self, id: &str) -> Result<()> {
        self.prepare_upgrade(id)?.upgrade_to_p2p().await
    }

    pub async fn disconnect(&mut self, id: &str) -> Result<()> {
        self.connection(id)?.session()?.close().await?;
        self.forget(id).await;
        self.sync_tray().await;
        Ok(())
    }

    pub async fn disconnect_all_sessions(&mut self) {
        self.disconnect_all().await;
        self.sync_tray().await;
    }

    async fn forget(&mut self, id: &str) {
        if let Some(mut conn) = self.sessions.remove(id) {
            for media in conn.media.drain().map(|(_, m)| m) {
                let _ = media.close().await;
            }
            for task in conn.transfers.values() {
                task.cancel();
            }
            if let Some(controller) = conn.calling {
                controller.stop().await;
            }
            if let Some(mut audio) = conn.call_audio {
                audio.stop();
            }
            if let Some(controller) = conn.audio_handoff {
                controller.stop().await;
            }
            if let Some(mut media) = conn.audio_handoff_media {
                media.stop();
            }
            if let Some(n) = &mut self.notifications {
                let _ = n.call(self.config.language, id, None).await;
                let _ = n.clear_transfers(Some(id)).await;
            }
            self.stop_unused_monitor();
        }
    }

    async fn disconnect_all(&mut self) {
        for id in self.sessions.keys().cloned().collect::<Vec<_>>() {
            if let Ok(s) = self.sessions[&id].session() {
                let _ = s.close().await;
            }
            self.forget(&id).await;
        }
    }

    pub async fn shutdown(mut self) {
        self.disconnect_all().await;
        sys::clear_context_menu(self.config.language.resolved()).await;
        if let Some(tray) = self.tray.take() {
            tray.shutdown().await;
        }
        tracing::info!("application stopped");
    }

    pub async fn fetch_apps(&mut self, id: &str) -> Result<&[PhoneApp]> {
        let c = self.connection_mut(id)?;
        c.apps = apps::fetch_recent_apps(c.session()?).await?;
        Ok(&c.apps)
    }

    pub async fn open_desktop(
        &mut self,
        id: &str,
        options: Option<PlaybackOptions>,
    ) -> Result<MediaSession> {
        if let Some(existing) = self.connection(id)?.find_desktop_media().cloned() {
            return Ok(existing);
        }
        self.prune_closed_media(id).await;
        let screen = Screen::open_desktop(self.connection(id)?.session()?).await?;
        let opts = options.unwrap_or_else(|| self.config.playback_options());
        self.register_media(id, MediaSession::open_screen(screen, opts).await?)
    }

    pub async fn attach_screen(
        &mut self,
        id: &str,
        options: Option<PlaybackOptions>,
    ) -> Result<MediaSession> {
        self.prune_closed_media(id).await;
        let screen = Screen::attach(self.connection(id)?.session()?).await?;
        let opts = options.unwrap_or_else(|| self.config.playback_options());
        self.register_media(id, MediaSession::open_screen(screen, opts).await?)
    }

    pub async fn open_app(
        &mut self,
        id: &str,
        package: &str,
        app_options: AppOptions,
        media_options: Option<PlaybackOptions>,
    ) -> Result<MediaSession> {
        if let Some(existing) = self.connection(id)?.find_app_media(package).cloned() {
            return Ok(existing);
        }
        self.prune_closed_media(id).await;
        let screen =
            Screen::open_app(self.connection(id)?.session()?, package, app_options).await?;
        let opts = media_options.unwrap_or_else(|| self.config.playback_options());
        self.register_media(id, MediaSession::open_screen(screen, opts).await?)
    }

    pub async fn open_camera(&mut self, id: &str, options: CameraOptions) -> Result<MediaSession> {
        if let Some(existing) = self.connection(id)?.find_camera_media().cloned() {
            return Ok(existing);
        }
        self.prune_closed_media(id).await;
        let preview = CameraPreview::open(self.connection(id)?.session()?, options).await?;
        let opts = self.config.playback_options();
        self.register_media(id, MediaSession::open_camera(preview, opts).await?)
    }

    pub async fn set_v4l2_virtual_camera(
        &mut self,
        id: &str,
        target: Option<(CameraOptions, PathBuf)>,
    ) -> Result<()> {
        self.prune_closed_media(id).await;
        let Some((options, device)) = target else {
            let active = self
                .connection(id)?
                .media
                .values()
                .find(|m| !m.is_closed() && m.is_v4l2_vcam())
                .cloned();
            if let Some(media) = active {
                media.set_virtual_camera(None);
                if media.viewer_count() == 0 {
                    let mid = media.id().to_owned();
                    if let Ok(conn) = self.connection_mut(id) {
                        conn.media.remove(&mid);
                    }
                    let _ = media.close().await;
                }
            }
            return Ok(());
        };

        #[cfg(target_os = "linux")]
        sys::vcam::validate_v4l2_device(&device)?;
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (options, device);
            anyhow::bail!("V4L2 virtual camera output is only supported on Linux");
        }

        #[cfg(target_os = "linux")]
        {
            let sink = VirtualCameraSink::Owned(crate::media::VirtualCameraTarget::V4l2 { device });
            if let Some(existing) = self.connection(id)?.find_camera_media().cloned() {
                ensure!(
                    !existing.is_shared_vcam(),
                    "camera stream is currently owned by the system virtual camera"
                );
                existing.set_virtual_camera(Some(sink));
                return Ok(());
            }
            let preview = CameraPreview::open(self.connection(id)?.session()?, options).await?;
            let mut opts = self.config.playback_options();
            opts.virtual_camera = Some(sink);
            let media = MediaSession::open_camera(preview, opts).await?;
            let media_id = media.id().to_owned();
            let mut closed_rx = media.subscribe_closed();
            let vcam_tx = self.vcam_tx.clone();
            let sid_watch = id.to_owned();
            tokio::spawn(async move {
                if closed_rx.wait_for(|&closed| closed).await.is_ok() {
                    let _ = vcam_tx.send(VcamEvent::StreamClosed {
                        session_id: sid_watch,
                        media_id,
                    });
                }
            });
            self.register_media(id, media)?;
            Ok(())
        }
    }

    async fn start_dual_vcam_stream(&mut self, id: &str, camera_id: u32) -> Result<()> {
        self.prune_closed_media(id).await;
        let (session, width, height, sink) = {
            let conn = self.connection(id)?;
            let dual = conn
                .dual_vcam
                .as_ref()
                .context("dual virtual camera is not registered")?;
            (
                conn.session()?.clone(),
                dual.width(),
                dual.height(),
                dual.sink(camera_id),
            )
        };
        let preview = CameraPreview::open(
            &session,
            CameraOptions {
                camera_id,
                width,
                height,
                ..CameraOptions::default()
            },
        )
        .await?;
        let mut opts = self.config.playback_options();
        opts.virtual_camera = Some(VirtualCameraSink::Shared(sink));
        let media = MediaSession::open_camera(preview, opts).await?;
        let media_id = media.id().to_owned();
        let mut closed_rx = media.subscribe_closed();
        let vcam_tx = self.vcam_tx.clone();
        let sid_watch = id.to_owned();
        let mid_watch = media_id.clone();
        tokio::spawn(async move {
            if closed_rx.wait_for(|&closed| closed).await.is_ok() {
                let _ = vcam_tx.send(VcamEvent::StreamClosed {
                    session_id: sid_watch,
                    media_id: mid_watch,
                });
            }
        });
        let conn = self.connection_mut(id)?;
        conn.media.insert(media_id.clone(), media);
        if let Some(dual) = conn.dual_vcam.as_mut() {
            dual.active_camera_id = Some(camera_id);
            dual.active_media_id = Some(media_id);
        }
        Ok(())
    }

    async fn handle_vcam_event(&mut self, event: VcamEvent) {
        const START_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(250);
        const STOP_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(1500);

        match event {
            VcamEvent::Demand {
                session_id,
                camera_id,
                active,
            } => {
                let vcam_tx = self.vcam_tx.clone();
                let Some(dual) = self
                    .sessions
                    .get_mut(&session_id)
                    .and_then(|c| c.dual_vcam.as_mut())
                else {
                    return;
                };
                dual.note_demand(camera_id, active);
                let desired = dual.desired_camera();
                if desired == dual.active_camera_id {
                    dual.cancel_reconcile();
                } else {
                    let delay = if desired.is_some() {
                        START_DEBOUNCE
                    } else {
                        STOP_DEBOUNCE
                    };
                    dual.schedule_reconcile(session_id, delay, vcam_tx);
                }
            }
            VcamEvent::Reconcile { session_id, seq } => {
                self.prune_closed_media(&session_id).await;
                let action = {
                    let Some(conn) = self.sessions.get_mut(&session_id) else {
                        return;
                    };
                    let Some(dual) = conn.dual_vcam.as_mut() else {
                        return;
                    };
                    if dual.debounce_seq != seq {
                        return;
                    }
                    if let Some(mid) = dual.active_media_id.as_deref()
                        && !conn.media.contains_key(mid)
                    {
                        dual.active_media_id = None;
                        dual.active_camera_id = None;
                    }
                    let desired = dual.desired_camera();
                    let active_id = dual.active_camera_id;
                    let active_media = dual
                        .active_media_id
                        .as_deref()
                        .and_then(|mid| conn.media.get(mid).cloned());
                    (desired, active_id, active_media)
                };
                match action {
                    (None, _, Some(media)) => {
                        let mid = media.id().to_owned();
                        if let Some(conn) = self.sessions.get_mut(&session_id) {
                            conn.media.remove(&mid);
                            if let Some(dual) = conn.dual_vcam.as_mut() {
                                dual.active_camera_id = None;
                                dual.active_media_id = None;
                                dual.clear_all();
                            }
                        }
                        let _ = media.close().await;
                    }
                    (Some(target), Some(prev), Some(media)) if target != prev => {
                        let next_sink = self
                            .sessions
                            .get(&session_id)
                            .and_then(|c| c.dual_vcam.as_ref())
                            .map(|d| {
                                d.clear_sink(prev);
                                d.sink(target)
                            });
                        let Some(next_sink) = next_sink else {
                            return;
                        };
                        match media
                            .switch_camera(target, Some(VirtualCameraSink::Shared(next_sink)))
                            .await
                        {
                            Ok(()) => {
                                if let Some(dual) = self
                                    .sessions
                                    .get_mut(&session_id)
                                    .and_then(|c| c.dual_vcam.as_mut())
                                {
                                    dual.active_camera_id = Some(target);
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    from = prev,
                                    to = target,
                                    "in-place camera switch failed ({err:#}); reopening camera"
                                );
                                let mid = media.id().to_owned();
                                if let Some(conn) = self.sessions.get_mut(&session_id) {
                                    conn.media.remove(&mid);
                                    if let Some(dual) = conn.dual_vcam.as_mut() {
                                        dual.active_camera_id = None;
                                        dual.active_media_id = None;
                                    }
                                }
                                let _ = media.close().await;
                                if let Err(open_err) =
                                    self.start_dual_vcam_stream(&session_id, target).await
                                {
                                    tracing::warn!(
                                        camera_id = target,
                                        "fallback dual virtual camera open failed: {open_err:#}"
                                    );
                                }
                            }
                        }
                    }
                    (Some(target), None, _) | (Some(target), _, None) => {
                        if let Err(err) = self.start_dual_vcam_stream(&session_id, target).await {
                            tracing::warn!(
                                camera_id = target,
                                "on-demand dual virtual camera start failed: {err:#}"
                            );
                        }
                    }
                    _ => {}
                }
            }
            VcamEvent::StreamClosed {
                session_id,
                media_id,
            } => {
                let Some(conn) = self.sessions.get_mut(&session_id) else {
                    return;
                };
                if conn
                    .dual_vcam
                    .as_ref()
                    .and_then(|d| d.active_media_id.as_deref())
                    == Some(media_id.as_str())
                    && let Some(dual) = conn.dual_vcam.as_mut()
                {
                    dual.active_camera_id = None;
                    dual.active_media_id = None;
                    dual.clear_all();
                }
                conn.media.remove(&media_id);
            }
        }
    }

    async fn prune_closed_media(&mut self, id: &str) {
        let stale: Vec<MediaSession> = self
            .sessions
            .get_mut(id)
            .map(|c| {
                let ids: Vec<String> = c
                    .media
                    .iter()
                    .filter(|(_, m)| m.is_closed())
                    .map(|(k, _)| k.clone())
                    .collect();
                ids.into_iter().filter_map(|k| c.media.remove(&k)).collect()
            })
            .unwrap_or_default();
        for media in stale {
            let _ = media.close().await;
        }
    }

    fn register_media(&mut self, id: &str, media: MediaSession) -> Result<MediaSession> {
        self.connection_mut(id)?
            .media
            .insert(media.id().to_owned(), media.clone());
        Ok(media)
    }

    pub async fn close_media(&mut self, session_id: &str, media_id: &str) -> Result<()> {
        let conn = self.connection_mut(session_id)?;
        if conn
            .dual_vcam
            .as_ref()
            .and_then(|d| d.active_media_id.as_deref())
            == Some(media_id)
            || conn.media.get(media_id).is_some_and(MediaSession::has_vcam)
        {
            return Ok(());
        }
        let media = conn
            .media
            .remove(media_id)
            .context("unknown media session")?;
        media.close().await
    }

    pub fn transfer(&mut self, id: &str, paths: Option<Vec<PathBuf>>) -> Result<TransferTask> {
        let conn = self.connection(id)?;
        let session = conn.session()?;
        if session.link_kind() == LinkKind::Ble {
            ensure!(paths.is_none(), "file sending requires an IP link");
            ensure!(
                conn.wifi_adapter_id.is_some(),
                "Wi-Fi Direct requires a PC (4) identity and a selected adapter"
            );
            ensure!(
                conn.wifi_adapter_id == self.config.wifi_adapter_id,
                "Wi-Fi Direct adapter changed, reconnect before receiving over BLE"
            );
        }
        let share = MiShare::new(session.clone(), self.config.connect_options().name);
        let direction = if paths.is_some() {
            TransferDirection::Send
        } else {
            TransferDirection::Receive
        };
        let task = match paths {
            Some(paths) => {
                ensure!(!paths.is_empty(), "no files selected");
                share.send_files(paths)
            }
            None => share.receive_files(self.config.received_path()?, self.config.received_flat),
        };
        let conn = self.connection_mut(id)?;
        conn.transfer_directions
            .insert(task.id().to_owned(), direction);
        conn.transfers.insert(task.id().to_owned(), task.clone());
        Ok(task)
    }

    pub fn cancel_transfer(&self, session_id: &str, task_id: &str) {
        if let Some(task) = self
            .sessions
            .get(session_id)
            .and_then(|c| c.transfers.get(task_id))
        {
            task.cancel();
        }
    }

    pub async fn set_calling(&mut self, id: &str, on: bool) -> Result<()> {
        let c = self.connection_mut(id)?;
        if on && c.calling.is_none() {
            let (mut call_audio, audio_tx) = CallAudio::start();
            match CallController::start(c.session()?, Some(audio_tx)).await {
                Ok(controller) => {
                    c.calling = Some(controller);
                    c.call_audio = Some(call_audio);
                }
                Err(err) => {
                    call_audio.stop();
                    return Err(err);
                }
            }
        } else if !on && let Some(ctrl) = c.calling.take() {
            ctrl.stop().await;
            if let Some(mut audio) = c.call_audio.take() {
                audio.stop();
            }
            if let Some(n) = &mut self.notifications {
                n.call(self.config.language, id, None).await?;
            }
        }
        self.sync_tray().await;
        Ok(())
    }

    pub async fn set_audio_handoff(&mut self, id: &str, on: bool) -> Result<()> {
        let local_name = self.config.connect_options().name;
        let lan_adapter_id = self.config.lan_adapter_id.clone();
        let hub = self.audio_handoff_hub.clone();
        let c = self.connection_mut(id)?;
        let peer_lan_hint = c.last_lan_peer_ip;
        if on && c.audio_handoff.is_none() {
            let (mut media, media_tx) = AudioHandoff::start();
            match AudioHandoffController::start(
                c.session()?,
                &hub,
                Some(media_tx),
                local_name,
                lan_adapter_id.as_deref(),
                peer_lan_hint,
            )
            .await
            {
                Ok(controller) => {
                    c.audio_handoff = Some(controller);
                    c.audio_handoff_media = Some(media);
                }
                Err(err) => {
                    media.stop();
                    return Err(err);
                }
            }
        } else if !on && let Some(ctrl) = c.audio_handoff.take() {
            ctrl.stop().await;
            if let Some(mut media) = c.audio_handoff_media.take() {
                media.stop();
            }
        }
        Ok(())
    }

    pub async fn set_relay(&mut self, id: &str, on: bool) -> Result<()> {
        let c = self.connection_mut(id)?;
        if on && c.relay.is_none() {
            c.relay = Some(RelayMonitor::start(c.session()?).await?);
        } else if !on && let Some(monitor) = c.relay.take() {
            monitor.stop().await;
            c.mirror_request = None;
        }
        self.sync_tray().await;
        Ok(())
    }

    /// Only explicit user actions may launch a relayed resource.
    pub async fn open_relay(&mut self, id: &str) -> Result<Option<MediaSession>> {
        let selected = self
            .connection(id)?
            .relay
            .as_ref()
            .context("relay disabled")?
            .snapshot();
        match selected.content {
            Some(RelayContent::Browser { url, .. } | RelayContent::Intent { uri: url, .. }) => {
                notify::open_url(&url).await?
            }
            Some(office @ RelayContent::Office { .. }) => {
                let relay = self
                    .connection(id)?
                    .relay
                    .as_ref()
                    .context("relay disabled")?;
                notify::open_path(relay.download_office(office).await?).await?
            }
            None => {
                let app = selected.app.context("no active relay app")?;
                return self
                    .open_app(id, &app.package, AppOptions::default(), None)
                    .await
                    .map(Some);
            }
        }
        Ok(None)
    }

    pub async fn set_clipboard(&mut self, id: &str, on: bool) -> Result<()> {
        let c = self.connection_mut(id)?;
        if on && c.clipboard.is_none() {
            let session = c.session()?.clone();
            let _ = self.clipboard.start().await;
            let result =
                Clipboard::start(&session, paths::cache_dir().join("clipboard").join(id)).await;
            match result {
                Ok(engine) => self.connection_mut(id)?.clipboard = Some(engine),
                Err(e) => {
                    self.stop_unused_monitor();
                    return Err(e);
                }
            }
        } else if !on && let Some(engine) = c.clipboard.take() {
            self.stop_unused_monitor();
            engine.close().await?;
        }
        self.sync_tray().await;
        Ok(())
    }

    fn stop_unused_monitor(&mut self) {
        if self.sessions.values().all(|c| c.clipboard.is_none()) {
            self.clipboard.stop();
        }
    }

    pub async fn publish(&self, id: &str, content: &ClipboardContent) -> Result<()> {
        self.connection(id)?
            .clipboard
            .as_ref()
            .context("clipboard disabled")?
            .publish(content)
            .await
    }

    /// Receiving is cancellation-safe. Apply the selected event outside the caller's select.
    pub async fn next_event(&mut self) -> Event {
        tokio::select! {
            Some(action) = self.lifecycle.recv() => Event::Lifecycle(action),
            Some(vcam) = self.vcam_rx.recv() => Event::VirtualCamera(vcam),
            event = self.events.recv() => Event::Core(event),
            content = self.clipboard.next() => Event::Clipboard(content),
            action = async {
                match &mut self.notifications {
                    Some(n) => n.next().await,
                    None => std::future::pending().await,
                }
            } => Event::Notification(action),
        }
    }

    pub async fn handle(&mut self, event: Event) -> Result<Option<Lifecycle>> {
        match event {
            Event::Lifecycle(action) => return Ok(Some(action)),
            Event::VirtualCamera(vcam) => self.handle_vcam_event(vcam).await,
            Event::Core(event) => self.process_core(event).await,
            Event::Clipboard(content) => {
                let content = content?;
                for c in self.sessions.values() {
                    if let Some(engine) = &c.clipboard
                        && let Err(e) = engine.publish(&content).await
                    {
                        tracing::warn!("clipboard publish failed: {e}");
                    }
                }
            }
            Event::Notification(Ok((id, action))) => {
                let cancel = if let Some(n) = &mut self.notifications {
                    n.handle(id, action, |s| self.sessions.get(s)?.calling.clone())
                        .await?
                } else {
                    None
                };
                if let Some((session_id, task_id)) = cancel {
                    self.cancel_transfer(&session_id, &task_id);
                }
            }
            Event::Notification(Err(e)) => {
                self.notifications = None;
                return Err(e);
            }
        }
        Ok(None)
    }

    async fn process_core(&mut self, event: Result<CoreEvent, broadcast::error::RecvError>) {
        match event {
            Ok(event) => {
                if let Err(e) = self.reduce(event).await {
                    tracing::warn!("core event handling failed: {e}");
                }
            }
            Err(e) => tracing::warn!("core event stream: {e}"),
        }
    }

    async fn reduce(&mut self, event: CoreEvent) -> Result<()> {
        match event {
            CoreEvent::SessionUpdated(summary) => {
                let id = summary.session_id.clone();
                if summary.state == SessionState::Disconnected {
                    self.forget(&id).await;
                    self.sync_tray().await;
                } else if let Some(c) = self.sessions.get_mut(&id) {
                    if let SessionHandle::Connecting(pending) = &mut c.handle {
                        **pending = summary;
                        return Ok(());
                    }
                    let current = c.summary();
                    if !current.relay_enabled {
                        c.relay = None;
                        c.mirror_request = None;
                    }
                    if !current.clipboard_enabled {
                        c.clipboard = None;
                        self.stop_unused_monitor();
                    }
                    self.sync_tray().await;
                } else {
                    self.sessions.insert(id, Connection::pending(summary));
                }
            }
            CoreEvent::Disconnected { session_id, .. } => {
                self.forget(&session_id).await;
                self.sync_tray().await;
            }
            CoreEvent::TransferUpdated {
                session_id,
                task_id,
                direction,
                event,
            } => {
                let mut should_rearm = false;
                let mut notify_event: Option<(String, TransferEvent)> = None;
                {
                    let Some(c) = self.sessions.get_mut(&session_id) else {
                        return Ok(());
                    };
                    let is_auto_receive = direction == TransferDirection::Receive
                        && c.receive_task_id.as_deref() == Some(task_id.as_str());
                    if is_auto_receive
                        && matches!(
                            event,
                            TransferEvent::Offer { .. }
                                | TransferEvent::Progress { .. }
                                | TransferEvent::FileComplete(_)
                                | TransferEvent::Complete(_)
                        )
                    {
                        c.receive_started = true;
                    }
                    let terminal = matches!(
                        event,
                        TransferEvent::Cancelled
                            | TransferEvent::Complete(_)
                            | TransferEvent::Failed { .. }
                    );
                    if terminal {
                        // A rearmed idle receiver can still emit its cancellation event.
                        if c.transfers.remove(&task_id).is_none() {
                            return Ok(());
                        }
                        c.transfer_directions.remove(&task_id);
                        let suppress_idle_cancel = is_auto_receive
                            && !c.receive_started
                            && matches!(
                                event,
                                TransferEvent::Cancelled | TransferEvent::Failed { .. }
                            );
                        if is_auto_receive {
                            c.receive_task_id = None;
                            c.receive_started = false;
                            should_rearm =
                                c.is_connected() && c.summary().state != SessionState::Disconnected;
                        }
                        if !suppress_idle_cancel {
                            notify_event = Some((task_id.clone(), event.clone()));
                            let record = Arc::new(TransferRecord {
                                session_id: session_id.clone(),
                                task_id,
                                device_name: device_display_name(&c.summary()),
                                timestamp: short_time_label(),
                                direction,
                                event,
                            });
                            self.transfer_history.insert(0, record);
                            self.transfer_history.truncate(50);
                        }
                    } else if c.transfers.contains_key(&task_id) {
                        c.transfer_directions.insert(task_id.clone(), direction);
                        notify_event = Some((task_id, event));
                    }
                }
                if should_rearm {
                    self.arm_receive(&session_id);
                }
                if self.config.notify_on_transfer
                    && let Some((tid, ev)) = notify_event
                    && let Some(n) = &mut self.notifications
                {
                    n.transfer(self.config.language, &session_id, &tid, direction, &ev)
                        .await?;
                }
            }
            CoreEvent::RelayScreenRequested {
                session_id,
                mirror_session_id,
                attach,
            } => {
                if let Some(c) = self.sessions.get_mut(&session_id)
                    && c.relay.is_some()
                {
                    c.mirror_request = Some((mirror_session_id, attach));
                }
            }
            CoreEvent::ClipboardReceived {
                session_id,
                content,
            } => {
                if self
                    .sessions
                    .get(&session_id)
                    .is_some_and(|c| c.clipboard.is_some())
                {
                    self.clipboard.write(content).await?;
                }
            }
            CoreEvent::CallUpdated { session_id, .. } => {
                if let Some(controller) = self
                    .sessions
                    .get(&session_id)
                    .and_then(|c| c.calling.as_ref())
                    && let Some(n) = &mut self.notifications
                {
                    n.call(
                        self.config.language,
                        &session_id,
                        controller.current().as_ref(),
                    )
                    .await?;
                }
            }
            CoreEvent::LinkChanged {
                session_id,
                link_kind,
                peer_ip,
                ..
            } => {
                // An upgrade during connect is handled when the session handle is installed.
                if link_kind == LinkKind::Lan
                    && let Some(connection) = self.sessions.get_mut(&session_id)
                    && peer_ip.is_some()
                {
                    connection.last_lan_peer_ip = peer_ip;
                }
                if link_kind != LinkKind::Ble
                    && let Some(connection) = self.sessions.get(&session_id)
                    && let Ok(session) = connection.session()
                    && session.summary().state == SessionState::Ready
                {
                    let restart_audio = connection.audio_handoff_enabled();
                    if restart_audio {
                        let _ = self.set_audio_handoff(&session_id, false).await;
                    }
                    self.start_ip_features(&session_id).await;
                    if restart_audio && !self.config.auto_audio_handoff {
                        let _ = self.set_audio_handoff(&session_id, true).await;
                    }
                }
                self.sync_tray().await;
            }
            // RelayMonitor already holds the app/content snapshots. Networking data goes to Core engines.
            CoreEvent::RelayAppChanged { .. }
            | CoreEvent::RelayContentReceived { .. }
            | CoreEvent::NetworkingData { .. }
            | CoreEvent::AudioHandoffUpdated { .. } => {}
        }
        Ok(())
    }
}
