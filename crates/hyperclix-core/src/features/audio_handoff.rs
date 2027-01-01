//! Phone-to-PC audio handoff controller: `smartplay` service, shared TCP 8899 dispatch,
//! SafetyData v1 control handshake, and flat signaling to the in-process media layer.
use crate::{
    net::{self, LanAdapter, NetBindTarget},
    session::{ChannelEvent, CoreEvent, Session},
    transport::{discovery, link::LinkKind},
};
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream::FuturesUnordered};
use hyperclix_proto::{
    messages::{
        audio_control::{
            CMD_AUTH_ACK, CMD_CLOSE, CMD_CLOSE_ACK, CMD_DEVICE_ID, CMD_GET_DEVICE_INFO,
            CMD_GET_DEVICE_INFO_ACK, CMD_GET_MEDIA_INFO, CMD_GET_MIRROR_MODE,
            CMD_GET_MIRROR_MODE_ACK, CMD_GET_STATE, CMD_GET_STATE_ACK, CMD_GET_VERSION,
            CMD_GET_VERSION_ACK, CMD_GET_VOLUME, CMD_GET_VOLUME_ACK, CMD_HEARTBEAT,
            CMD_HEARTBEAT_ACK, CMD_NOTIFY, CMD_OPEN, CMD_OPEN_ACK, CMD_PAUSE, CMD_PAUSE_ACK,
            CMD_PLAYER_GET_STATE, CMD_PLAYER_GET_STATE_ACK, CMD_PLAYER_SET_MEDIA_INFO,
            CMD_PLAYER_SET_MEDIA_INFO_ACK, CMD_PLAYER_SET_STATE, CMD_PLAYER_SET_STATE_ACK,
            CMD_RESUME, CMD_RESUME_ACK, CMD_SAFETY_AUTH, CMD_SAFETY_AUTH_ACK, CMD_SAFETY_INFO,
            CMD_SAFETY_INFO_ACK, CMD_SET_DEVICE_INFO, CMD_SET_DEVICE_INFO_ACK, CMD_SET_MEDIA_INFO,
            CMD_SET_MEDIA_INFO_ACK, CMD_SET_MEDIA_STATE, CMD_SET_MEDIA_STATE_ACK,
            CMD_SET_MIRROR_KEY, CMD_SET_MIRROR_KEY_ACK, CMD_SET_PLAY_SOURCE,
            CMD_SET_PLAY_SOURCE_ACK, CMD_SET_POSITION, CMD_SET_POSITION_ACK, CMD_SET_VOLUME,
            CMD_SET_VOLUME_ACK, ControlFrame, EMPTY_MEDIA_INFO_EX_NOTIFY, FRAME_HEADER_LEN,
            MOBILE_AUDIO_MODE, PlaybackAction, STATE_IDLE, STATE_PAUSED, STATE_PLAYING,
            encode_device_info_ack, encode_first_audio_pcm_notify, encode_frame, encode_kv_u8,
            scalar_ack,
        },
        audio_handoff::{
            AudioDiscoveryIdentity, AudioMediaMetadata, CONTROL_PORT, MirrorKey, OpenTarget,
            RECEIVER_VERSION, SafetyCipher, build_safety_selection_json, decode_safety_envelope,
            derive_control_auth_key, derive_receiver_device_id, encode_safety_auth_ack_json,
            encode_safety_auth_json, encode_safety_envelope, hmac_sha256_hex, is_safety_frame,
            parse_playback_state, parse_safety_auth_ack, parse_safety_auth_msg,
        },
        device::NetworkDeviceExt as _,
    },
    service,
};
use rand::RngCore;
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex as StdMutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{broadcast, mpsc, watch},
    task::JoinHandle,
};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioHandoffPhase {
    Standby,
    Connected,
    Buffering,
    Playing,
    Paused,
}

impl AudioHandoffPhase {
    fn wire_state(self) -> u8 {
        match self {
            Self::Standby | Self::Connected => STATE_IDLE,
            Self::Buffering | Self::Playing => STATE_PLAYING,
            Self::Paused => STATE_PAUSED,
        }
    }
}

/// Live UI-facing audio handoff status snapshot (zero DTO mirror).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioHandoffSnapshot {
    pub phase: AudioHandoffPhase,
    pub volume: u32,
    pub position_ms: u64,
    pub metadata: AudioMediaMetadata,
}

impl Default for AudioHandoffSnapshot {
    fn default() -> Self {
        Self {
            phase: AudioHandoffPhase::Standby,
            volume: 80,
            position_ms: 0,
            metadata: AudioMediaMetadata::default(),
        }
    }
}

/// Flat signaling commands emitted by `AudioHandoffController` to the app media receiver.
pub enum AudioHandoffRequest {
    Start {
        local_ip: Ipv4Addr,
        bind_target: NetBindTarget,
        peer_ip: Ipv4Addr,
        rtsp_port: u16,
        stream_key: Option<Zeroizing<[u8; 16]>>,
        rtsp_auth_key: Zeroizing<String>,
        fallback_auth_key: Zeroizing<String>,
        volume: u32,
        /// Send the initial PCM delay once, then keep this open until the decoder exits.
        pcm_tx: mpsc::Sender<u32>,
    },
    UpdateStreamKey(Zeroizing<[u8; 16]>),
    SetPaused(bool),
    SetVolume(u32),
    Stop,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ListenerKey {
    local_ip: Ipv4Addr,
    adapter_id: Option<String>,
}

type IncomingControl = (TcpStream, SocketAddr);
type PeerRouteMap = Arc<StdMutex<HashMap<Ipv4Addr, mpsc::Sender<IncomingControl>>>>;

struct ListenerSlot {
    local_port: u16,
    routes: PeerRouteMap,
    task: JoinHandle<()>,
}

impl Drop for ListenerSlot {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Shared TCP 8899 listener registry routing inbound control sockets by authenticated `peer_ip`.
#[derive(Clone)]
pub struct AudioHandoffHub {
    port: u16,
    listeners: Arc<StdMutex<HashMap<ListenerKey, ListenerSlot>>>,
}

impl Default for AudioHandoffHub {
    fn default() -> Self {
        Self::with_port(CONTROL_PORT)
    }
}

impl AudioHandoffHub {
    pub fn with_port(port: u16) -> Self {
        Self {
            port,
            listeners: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    fn register(
        &self,
        local_ip: Ipv4Addr,
        bind_target: &NetBindTarget,
        peer_ip: Ipv4Addr,
    ) -> Result<(RegistrationGuard, mpsc::Receiver<IncomingControl>, u16)> {
        let key = ListenerKey {
            local_ip,
            adapter_id: bind_target.name.clone(),
        };
        let (tx, rx) = mpsc::channel(4);
        let mut listeners = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
        let bound_port = if let Some(slot) = listeners.get(&key) {
            slot.routes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(peer_ip, tx);
            slot.local_port
        } else {
            let bind_opt = bind_target.name.as_ref().map(|_| bind_target);
            let listener =
                net::bind_tcp_listener(local_ip, self.port, bind_opt).with_context(|| {
                    format!(
                        "bind audio handoff TCP listener on {local_ip}:{}",
                        self.port
                    )
                })?;
            let bound_port = listener.local_addr()?.port();
            let routes: PeerRouteMap = Arc::new(StdMutex::new(HashMap::from([(peer_ip, tx)])));
            let accept_routes = Arc::clone(&routes);
            let task = tokio::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok((socket, addr)) => {
                            let IpAddr::V4(ip) = addr.ip() else {
                                continue;
                            };
                            let target = accept_routes
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&ip)
                                .cloned();
                            if let Some(route) = target {
                                if route.send((socket, addr)).await.is_err() {
                                    tracing::debug!(%ip, "audio handoff session route closed");
                                }
                            } else {
                                tracing::debug!(
                                    %ip,
                                    "ignoring audio handoff TCP connection from unauthenticated peer"
                                );
                            }
                        }
                        Err(err) => {
                            tracing::warn!("audio handoff TCP accept failed: {err}");
                            break;
                        }
                    }
                }
            });
            listeners.insert(
                key.clone(),
                ListenerSlot {
                    local_port: bound_port,
                    routes,
                    task,
                },
            );
            bound_port
        };
        Ok((
            RegistrationGuard {
                hub: self.clone(),
                key,
                peer_ip,
            },
            rx,
            bound_port,
        ))
    }

    fn unregister(&self, key: &ListenerKey, peer_ip: Ipv4Addr) {
        let mut listeners = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
        let remove = if let Some(slot) = listeners.get(key) {
            let mut routes = slot.routes.lock().unwrap_or_else(|e| e.into_inner());
            routes.remove(&peer_ip);
            routes.is_empty()
        } else {
            false
        };
        if remove {
            listeners.remove(key);
        }
    }
}

struct RegistrationGuard {
    hub: AudioHandoffHub,
    key: ListenerKey,
    peer_ip: Ipv4Addr,
}

impl Drop for RegistrationGuard {
    fn drop(&mut self) {
        self.hub.unregister(&self.key, self.peer_ip);
    }
}

/// Control connection liveness window (phone heartbeats every 5s; 3 missed heartbeats = stale).
const PRIMARY_CONTROL_STALE: Duration = Duration::from_secs(15);
/// Grace window after sending `key-pause` so the phone pauses playback before RTSP disconnects.
const STOP_PAUSE_DELAY: Duration = Duration::from_millis(80);

enum ControlCommand {
    Action(PlaybackAction),
    StopStream,
}

/// Active per-session audio handoff receiver controller.
#[derive(Clone)]
pub struct AudioHandoffController {
    inner: Arc<ControllerInner>,
}

struct ControllerInner {
    session: Session,
    local_name: String,
    device_id: String,
    state: watch::Sender<Option<AudioHandoffSnapshot>>,
    media_tx: Option<mpsc::Sender<AudioHandoffRequest>>,
    controls: StdMutex<Option<mpsc::Sender<ControlCommand>>>,
    primary_control: StdMutex<Option<(u64, Instant)>>,
    next_conn_id: AtomicU64,
    mdns_stop: watch::Sender<bool>,
    prefetched_key: StdMutex<Option<MirrorKey>>,
    _registrations: StdMutex<Vec<RegistrationGuard>>,
    tasks: StdMutex<Vec<JoinHandle<()>>>,
}

impl Drop for ControllerInner {
    fn drop(&mut self) {
        let _ = self.mdns_stop.send(true);
        self._registrations
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let tasks = self.tasks.get_mut().unwrap_or_else(|e| e.into_inner());
        for t in tasks.drain(..) {
            t.abort();
        }
        if let Some(tx) = &self.media_tx {
            let _ = tx.try_send(AudioHandoffRequest::Stop);
        }
        self.session
            .update_summary(|s| s.audio_handoff_enabled = false);
    }
}

impl AudioHandoffController {
    /// Publish `smartplay`, start active discovery advertisements, and register on TCP 8899.
    /// When the session is on Wi-Fi Direct (`LinkKind::Direct`) and the user also selected a
    /// working LAN adapter with a known peer LAN IP, also keep a companion LAN receiver active
    /// because Android phone audio handoff routes over Wi-Fi STA rather than the P2P interface.
    pub async fn start(
        session: &Session,
        hub: &AudioHandoffHub,
        media_tx: Option<mpsc::Sender<AudioHandoffRequest>>,
        local_name: String,
        lan_adapter_id: Option<&str>,
        peer_lan_hint: Option<Ipv4Addr>,
    ) -> Result<Self> {
        let local_ip = session
            .local_ip()
            .context("audio handoff requires an IP session")?;
        let peer_ip = session
            .peer_ip()
            .context("audio handoff requires a peer IPv4 address")?;
        let bind_target = session.bind_target().unwrap_or_default();
        let (registration, rx, bound_port) = hub.register(local_ip, &bind_target, peer_ip)?;

        let mut registrations = vec![registration];
        let mut companion = None;
        if session.link_kind() == LinkKind::Direct
            && let Some(lan_id) = lan_adapter_id.map(str::trim).filter(|id| !id.is_empty())
            && let Some(peer_lan_ip) = session
                .peer_network_device()
                .and_then(|dev| dev.lan_ip_addr())
                .or(peer_lan_hint)
        {
            match LanAdapter::resolve(lan_id).await {
                Ok(lan) if lan.address != local_ip => {
                    match hub.register(lan.address, &lan.target, peer_lan_ip) {
                        Ok((lan_reg, lan_rx, lan_port)) => {
                            registrations.push(lan_reg);
                            companion = Some((
                                lan_id.to_owned(),
                                lan.address,
                                lan.target,
                                lan_rx,
                                lan_port,
                            ));
                        }
                        Err(err) => {
                            tracing::debug!(
                                lan_id,
                                local_ip = %lan.address,
                                "audio handoff companion LAN listener skipped: {err:#}"
                            );
                        }
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::debug!(
                        lan_id,
                        "audio handoff companion LAN adapter unavailable: {err:#}"
                    );
                }
            }
        }

        let (app, name) = service::parts(service::SMARTPLAY);
        session.set_service(app, name, Some(Vec::new())).await?;
        session.update_summary(|s| s.audio_handoff_enabled = true);

        let initial = AudioHandoffSnapshot::default();
        let (state, _) = watch::channel(Some(initial.clone()));
        let (mdns_stop, mdns_stop_rx) = watch::channel(false);
        let device_id = derive_receiver_device_id(&session.account().full_id());
        let inner = Arc::new(ControllerInner {
            session: session.clone(),
            local_name: local_name.clone(),
            device_id,
            state,
            media_tx,
            controls: StdMutex::new(None),
            primary_control: StdMutex::new(None),
            next_conn_id: AtomicU64::new(0),
            mdns_stop,
            prefetched_key: StdMutex::new(None),
            _registrations: StdMutex::new(registrations),
            tasks: StdMutex::new(Vec::new()),
        });
        session.emit(CoreEvent::AudioHandoffUpdated {
            session_id: session.id().to_owned(),
            state: Some(initial),
        });

        let identity = AudioDiscoveryIdentity::new(&session.account().short_id(), &local_name);
        let mut tasks = Vec::new();
        // Publish `_mi-connect._udp` and UDP 5355 `_miplay_lan._tcp` under the PC's stable
        // `short_id` without broadcasting `_lyra-mdns._udp` (whose speaker device_type would
        // overwrite the PC's Lyra peer type, while a separate ID creates duplicate receiver entries).
        if let Some(adapter_id) = bind_target.name.clone() {
            let primary_identity = identity.clone();
            let stop_rx = mdns_stop_rx.clone();
            tasks.push(tokio::spawn(async move {
                if let Err(err) = discovery::advertise_audio_lan(
                    &adapter_id,
                    &primary_identity,
                    bound_port,
                    stop_rx,
                )
                .await
                {
                    tracing::warn!("audio handoff discovery advertisement ended: {err:#}");
                }
            }));
        }

        // Channel A (`com.milink.service:smartplay`) acceptor: drain pre-sent key payloads.
        tasks.push(tokio::spawn(accept_smartplay_channels(
            session.clone(),
            Arc::downgrade(&inner),
        )));

        // Channel B (TCP 8899) control connection loop.
        tasks.push(tokio::spawn(run_control_dispatch(
            rx,
            local_ip,
            bind_target,
            Arc::downgrade(&inner),
        )));

        if let Some((lan_id, lan_ip, lan_target, lan_rx, lan_port)) = companion {
            let lan_adapter = lan_id.clone();
            tasks.push(tokio::spawn(async move {
                if let Err(err) =
                    discovery::advertise_audio_lan(&lan_adapter, &identity, lan_port, mdns_stop_rx)
                        .await
                {
                    tracing::warn!("audio handoff companion LAN discovery ended: {err:#}");
                }
            }));
            tasks.push(tokio::spawn(run_control_dispatch(
                lan_rx,
                lan_ip,
                lan_target,
                Arc::downgrade(&inner),
            )));
            tracing::info!(
                session = %session.id(),
                adapter = %lan_id,
                local_ip = %lan_ip,
                port = lan_port,
                "audio handoff companion LAN receiver started for Direct session"
            );
        }

        inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(tasks);
        tracing::info!(
            session = %session.id(),
            %local_ip,
            port = bound_port,
            "audio handoff receiver started"
        );
        Ok(Self { inner })
    }

    pub fn current(&self) -> Option<AudioHandoffSnapshot> {
        self.inner.state.borrow().clone()
    }

    /// Queue a receiver notification on the connection that opened the stream.
    pub fn control(&self, action: PlaybackAction) -> Result<()> {
        self.inner
            .controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .context("no active audio handoff stream")?
            .try_send(ControlCommand::Action(action))
            .context("queue audio handoff control")
    }

    /// Pause phone playback first (when connected), then stop the local stream while keeping the
    /// control channel and receiver listening.
    pub fn stop_playback(&self) {
        let tx = self
            .inner
            .controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(tx) = tx
            && tx.try_send(ControlCommand::StopStream).is_ok()
        {
            return;
        }
        self.inner.stop_playback_local();
    }

    pub async fn stop(&self) {
        let _ = self.inner.mdns_stop.send(true);
        self.inner
            ._registrations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let tasks: Vec<_> = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for t in tasks {
            t.abort();
            let _ = t.await;
        }
        if let Some(tx) = &self.inner.media_tx {
            let _ = tx.send(AudioHandoffRequest::Stop).await;
        }
        self.inner.state.send_replace(None);
        self.inner.session.emit(CoreEvent::AudioHandoffUpdated {
            session_id: self.inner.session.id().to_owned(),
            state: None,
        });
        self.inner
            .session
            .update_summary(|s| s.audio_handoff_enabled = false);
        let (app, name) = service::parts(service::SMARTPLAY);
        let _ = self.inner.session.set_service(app, name, None).await;
    }
}

impl ControllerInner {
    fn claim_primary_control(&self, conn_id: u64) -> bool {
        let now = Instant::now();
        let mut slot = self
            .primary_control
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match *slot {
            Some((owner, _)) if owner == conn_id => {
                *slot = Some((conn_id, now));
                true
            }
            Some((_, last_rx)) if now.duration_since(last_rx) < PRIMARY_CONTROL_STALE => false,
            _ => {
                *slot = Some((conn_id, now));
                true
            }
        }
    }

    fn touch_primary_control(&self, conn_id: u64) {
        let mut slot = self
            .primary_control
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((owner, last_rx)) = slot.as_mut()
            && *owner == conn_id
        {
            *last_rx = Instant::now();
        }
    }

    fn release_primary_control(&self, conn_id: u64) {
        let mut slot = self
            .primary_control
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if matches!(*slot, Some((owner, _)) if owner == conn_id) {
            *slot = None;
            drop(slot);
            if self.phase() == AudioHandoffPhase::Connected {
                update_snapshot(self, |snap| snap.phase = AudioHandoffPhase::Standby);
            }
        }
    }

    fn phase(&self) -> AudioHandoffPhase {
        self.state
            .borrow()
            .as_ref()
            .map_or(AudioHandoffPhase::Standby, |s| s.phase)
    }

    fn volume(&self) -> u32 {
        self.state.borrow().as_ref().map_or(0, |s| s.volume)
    }

    fn stop_playback_local(&self) {
        self.controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(tx) = &self.media_tx {
            let _ = tx.try_send(AudioHandoffRequest::Stop);
        }
        update_snapshot(self, |snap| {
            snap.phase = AudioHandoffPhase::Standby;
            snap.position_ms = 0;
            snap.metadata = AudioMediaMetadata::default();
        });
    }

    async fn set_volume(&self, volume: u32) {
        if let Some(tx) = &self.media_tx {
            let _ = tx.send(AudioHandoffRequest::SetVolume(volume)).await;
        }
        update_snapshot(self, |snap| snap.volume = volume);
    }

    async fn set_paused(&self, paused: bool) {
        let phase = if paused {
            AudioHandoffPhase::Paused
        } else {
            AudioHandoffPhase::Playing
        };
        let current = self.phase();
        if current.wire_state() == STATE_IDLE || current == phase {
            return;
        }
        if let Some(tx) = &self.media_tx {
            let _ = tx.send(AudioHandoffRequest::SetPaused(paused)).await;
        }
        update_snapshot(self, |snap| snap.phase = phase);
    }
}

fn update_snapshot(inner: &ControllerInner, f: impl FnOnce(&mut AudioHandoffSnapshot)) {
    let mut updated = None;
    inner.state.send_modify(|slot| {
        if let Some(snap) = slot.as_mut() {
            f(snap);
            updated = Some(snap.clone());
        }
    });
    if let Some(snap) = updated {
        inner.session.emit(CoreEvent::AudioHandoffUpdated {
            session_id: inner.session.id().to_owned(),
            state: Some(snap),
        });
    }
}

async fn accept_smartplay_channels(session: Session, weak: Weak<ControllerInner>) {
    while let Ok(ch) = session.accept_channel(service::SMARTPLAY).await {
        let Some(inner) = weak.upgrade() else {
            ch.close();
            break;
        };
        let weak_inner = Arc::downgrade(&inner);
        drop(inner);
        tokio::spawn(async move {
            let mut rx = ch.subscribe();
            let mut total_bytes = 0usize;
            loop {
                match rx.recv().await {
                    Ok(ChannelEvent::Data(data)) => {
                        total_bytes += data.len();
                        if let Ok(key) = MirrorKey::parse(&data)
                            && let Some(inner) = weak_inner.upgrade()
                        {
                            *inner
                                .prefetched_key
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = Some(key);
                        }
                    }
                    Ok(ChannelEvent::Closed(_)) | Err(broadcast::error::RecvError::Closed) => {
                        break;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
            tracing::debug!(bytes = total_bytes, "smartplay channel A drained");
        });
    }
}

async fn run_control_dispatch(
    mut rx: mpsc::Receiver<IncomingControl>,
    local_ip: Ipv4Addr,
    bind_target: NetBindTarget,
    weak: Weak<ControllerInner>,
) {
    // A phone may use a separate connection for track updates. Only OPEN takes
    // ownership of playback. Dropping the dispatcher closes all its connections.
    let mut connections = FuturesUnordered::new();
    loop {
        let (socket, peer_addr) = tokio::select! {
            next = rx.recv() => match next {
                Some(next) => next,
                None => break,
            },
            Some(()) = connections.next() => continue,
        };
        let Some(inner) = weak.upgrade() else {
            break;
        };
        let (IpAddr::V4(peer_ip), Ok(local_addr)) = (peer_addr.ip(), socket.local_addr()) else {
            continue;
        };
        let _ = socket.set_nodelay(true);
        let (reader, writer) = socket.into_split();
        let conn_id = inner.next_conn_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut ctrl = ControlSession::new(
            conn_id,
            writer,
            local_ip,
            local_addr.port(),
            peer_ip,
            peer_addr.port(),
            bind_target.clone(),
        );
        connections.push(async move {
            tracing::info!(%peer_addr, local_port = local_addr.port(), conn_id, "audio handoff control connected");
            if inner.phase() == AudioHandoffPhase::Standby {
                update_snapshot(&inner, |snap| snap.phase = AudioHandoffPhase::Connected);
            }
            if let Err(err) = serve_control_connection(&mut ctrl, reader, &inner).await {
                tracing::info!(%peer_addr, conn_id, "audio handoff control session ended: {err:#}");
            }
            ctrl.finish_stream(&inner);
            inner.release_primary_control(conn_id);
        });
    }
}

struct ControlSession {
    conn_id: u64,
    writer: OwnedWriteHalf,
    local_ip: Ipv4Addr,
    bind_target: NetBindTarget,
    auth_key: Zeroizing<String>,
    local_auth_msg: String,
    tx_cipher: Option<SafetyCipher>,
    rx_cipher: Option<SafetyCipher>,
    encrypted: bool,
    pending_auth_ack: Option<(String, u16)>,
    notify_seq: u16,
    mirror_key: Option<MirrorKey>,
    controls: Option<mpsc::Receiver<ControlCommand>>,
    pcm: Option<mpsc::Receiver<u32>>,
}

impl ControlSession {
    fn new(
        conn_id: u64,
        writer: OwnedWriteHalf,
        local_ip: Ipv4Addr,
        local_port: u16,
        peer_ip: Ipv4Addr,
        peer_port: u16,
        bind_target: NetBindTarget,
    ) -> Self {
        let auth_key = derive_control_auth_key(local_ip, local_port, peer_ip, peer_port);
        let mut rnd = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut rnd);
        Self {
            conn_id,
            writer,
            local_ip,
            bind_target,
            auth_key,
            local_auth_msg: hex::encode(rnd),
            tx_cipher: None,
            rx_cipher: None,
            encrypted: false,
            pending_auth_ack: None,
            notify_seq: 8,
            mirror_key: None,
            controls: None,
            pcm: None,
        }
    }

    fn is_active(&self) -> bool {
        self.controls.as_ref().is_some_and(|rx| !rx.is_closed())
    }

    fn finish_stream(&mut self, inner: &ControllerInner) {
        self.pcm = None;
        if self.is_active() {
            self.controls = None;
            inner.stop_playback_local();
        }
    }

    fn init_ciphers(&mut self) {
        let raw = self.auth_key.as_bytes();
        let mut key_iv = [0u8; 16];
        key_iv.copy_from_slice(&raw[..16]);
        self.tx_cipher = Some(SafetyCipher::new(key_iv, key_iv));
        self.rx_cipher = Some(SafetyCipher::new(key_iv, key_iv));
    }

    async fn send_plain(&mut self, cmd: u16, seq: u16, payload: &[u8]) -> Result<()> {
        let wire = encode_frame(cmd, seq, payload);
        self.writer.write_all(&wire).await?;
        Ok(())
    }

    async fn send_encrypted(&mut self, cmd: u16, seq: u16, payload: &[u8]) -> Result<()> {
        let cipher = self
            .tx_cipher
            .as_mut()
            .context("SafetyCipher not initialized")?;
        let wrapped = cipher.encrypt(payload);
        self.send_plain(cmd, seq, &wrapped).await
    }

    async fn send_auto(&mut self, cmd: u16, seq: u16, payload: &[u8]) -> Result<()> {
        if self.encrypted {
            self.send_encrypted(cmd, seq, payload).await
        } else {
            self.send_plain(cmd, seq, payload).await
        }
    }

    async fn notify(&mut self, body: &[u8]) -> Result<()> {
        let seq = self.notify_seq;
        self.notify_seq = self.notify_seq.wrapping_add(1).max(8);
        self.send_auto(CMD_NOTIFY, seq, body).await
    }

    async fn send_control(
        &mut self,
        inner: &ControllerInner,
        action: PlaybackAction,
    ) -> Result<()> {
        self.notify(&action.notification_payload()).await?;
        match action {
            PlaybackAction::Volume(percent) => inner.set_volume(percent.min(100)).await,
            PlaybackAction::Pause => inner.set_paused(true).await,
            PlaybackAction::Resume => inner.set_paused(false).await,
            PlaybackAction::Previous | PlaybackAction::Next | PlaybackAction::Seek(_) => {}
        }
        Ok(())
    }
}

async fn read_control_frame(socket: &mut (impl AsyncRead + Unpin)) -> Result<Option<ControlFrame>> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    match socket.read_exact(&mut header).await {
        Ok(_) => {}
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            ) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err.into()),
    }
    let (command, sequence, len) = ControlFrame::decode_header(&header)?;
    let mut payload = vec![0u8; len];
    if len > 0 {
        socket.read_exact(&mut payload).await?;
    }
    Ok(Some(ControlFrame {
        command,
        sequence,
        payload,
    }))
}

async fn serve_control_connection(
    ctrl: &mut ControlSession,
    mut reader: OwnedReadHalf,
    inner: &ControllerInner,
) -> Result<()> {
    // Step 0: send 14-digit receiver device ID immediately after accept.
    ctrl.send_plain(CMD_DEVICE_ID, 4, inner.device_id.as_bytes())
        .await?;

    loop {
        // Keep read_exact alive across outgoing notifications, even mid-header or mid-payload.
        let mut read = std::pin::pin!(read_control_frame(&mut reader));
        let maybe_frame = loop {
            tokio::select! {
                cmd = async { ctrl.controls.as_mut().unwrap().recv().await }, if ctrl.controls.is_some() => {
                    match cmd {
                        Some(ControlCommand::Action(action)) => {
                            ctrl.send_control(inner, action).await?;
                        }
                        Some(ControlCommand::StopStream) => {
                            ctrl.notify(&PlaybackAction::Pause.notification_payload())
                                .await?;
                            tokio::time::sleep(STOP_PAUSE_DELAY).await;
                            ctrl.controls = None;
                            ctrl.pcm = None;
                            inner.stop_playback_local();
                            ctrl.notify(&encode_kv_u8("state", STATE_IDLE)).await?;
                        }
                        None => {
                            ctrl.controls = None;
                            ctrl.pcm = None;
                            ctrl.notify(&encode_kv_u8("state", STATE_IDLE)).await?;
                        }
                    }
                }
                pcm = async { ctrl.pcm.as_mut().unwrap().recv().await }, if ctrl.pcm.is_some() => {
                    if let Some(buffer_us) = pcm && ctrl.is_active() {
                        ctrl.notify(&encode_first_audio_pcm_notify(buffer_us)).await?;
                        ctrl.notify(&EMPTY_MEDIA_INFO_EX_NOTIFY).await?;
                        if inner.phase() == AudioHandoffPhase::Buffering {
                            update_snapshot(inner, |snap| snap.phase = AudioHandoffPhase::Playing);
                        }
                        ctrl.notify(&encode_kv_u8("state", inner.phase().wire_state())).await?;
                        tracing::info!(buffer_us, "audio handoff first PCM reported");
                    } else {
                        // RTSP can end while the phone keeps this socket for the next OPEN.
                        ctrl.finish_stream(inner);
                    }
                }
                frame = &mut read => break frame?,
            }
        };
        let Some(frame) = maybe_frame else {
            break;
        };
        inner.touch_primary_control(ctrl.conn_id);

        // Always decrypt SafetyData v1 frames so the chained CBC IV never desynchronizes.
        let payload = if is_safety_frame(&frame.payload) {
            let rx = ctrl
                .rx_cipher
                .as_mut()
                .context("received encrypted frame before SafetyInfo")?;
            rx.decrypt(&frame.payload)?
        } else {
            frame.payload
        };

        if matches!(
            frame.command,
            CMD_GET_VERSION | CMD_AUTH_ACK | CMD_SAFETY_INFO | CMD_GET_DEVICE_INFO
        ) && !inner.claim_primary_control(ctrl.conn_id)
        {
            tracing::info!(
                conn_id = ctrl.conn_id,
                cmd = format_args!("{:#06x}", frame.command),
                "closing duplicate audio handoff control connection while primary is active"
            );
            break;
        }

        handle_command(ctrl, inner, frame.command, frame.sequence, &payload).await?;
    }
    Ok(())
}

async fn handle_command(
    ctrl: &mut ControlSession,
    inner: &ControllerInner,
    cmd: u16,
    seq: u16,
    payload: &[u8],
) -> Result<()> {
    match cmd {
        CMD_GET_VERSION => {
            let mut body = RECEIVER_VERSION.as_bytes().to_vec();
            body.push(0);
            ctrl.send_plain(CMD_GET_VERSION_ACK, seq, &body).await?;
        }
        CMD_AUTH_ACK => {
            // Do not overwrite `local_auth_msg` with the peer's auth token.
            ctrl.send_plain(CMD_NOTIFY, 5, &encode_kv_u8("mode", 2))
                .await?;
            ctrl.send_plain(CMD_NOTIFY, 6, &EMPTY_MEDIA_INFO_EX_NOTIFY)
                .await?;
            ctrl.send_plain(CMD_NOTIFY, 7, &encode_kv_u8("state", STATE_IDLE))
                .await?;
        }
        CMD_SAFETY_INFO => {
            let offer_json = decode_safety_envelope(payload)
                .map(|(_, body)| body)
                .unwrap_or(payload);
            let (selection, key_type) = build_safety_selection_json(offer_json);
            tracing::debug!(aes_key_type = key_type, "negotiated audio SafetyInfo");
            let ack_env = encode_safety_envelope(true, selection.as_bytes())?;
            ctrl.send_plain(CMD_SAFETY_INFO_ACK, seq, &ack_env).await?;

            ctrl.init_ciphers();
            let challenge_json = encode_safety_auth_json(&ctrl.local_auth_msg);
            let challenge_env = encode_safety_envelope(false, challenge_json.as_bytes())?;
            ctrl.send_encrypted(CMD_SAFETY_AUTH, 0, &challenge_env)
                .await?;
        }
        CMD_SAFETY_AUTH => {
            let json = decode_safety_envelope(payload)
                .map(|(_, body)| body)
                .unwrap_or(payload);
            let peer_auth_msg = parse_safety_auth_msg(json)?;
            let ack_hex = hmac_sha256_hex(ctrl.auth_key.as_bytes(), peer_auth_msg.as_bytes());
            ctrl.pending_auth_ack = Some((ack_hex, seq));
        }
        CMD_SAFETY_AUTH_ACK => {
            let (_, json) = decode_safety_envelope(payload)?;
            let peer_ack = parse_safety_auth_ack(json)?;
            let expected =
                hmac_sha256_hex(ctrl.auth_key.as_bytes(), ctrl.local_auth_msg.as_bytes());
            ensure!(peer_ack == expected, "audio SafetyAuthAck HMAC mismatch");
            if let Some((ack_hex, peer_seq)) = ctrl.pending_auth_ack.take() {
                let ack_json = encode_safety_auth_ack_json(&ack_hex);
                let ack_env = encode_safety_envelope(true, ack_json.as_bytes())?;
                ctrl.send_encrypted(CMD_SAFETY_AUTH_ACK, peer_seq, &ack_env)
                    .await?;
            }
            ctrl.encrypted = true;
            ctrl.notify(&EMPTY_MEDIA_INFO_EX_NOTIFY).await?;
            tracing::info!("audio handoff mutual SafetyAuth complete");
        }
        CMD_GET_DEVICE_INFO => {
            let body =
                encode_device_info_ack(&inner.device_id, &inner.local_name, RECEIVER_VERSION);
            ctrl.send_auto(CMD_GET_DEVICE_INFO_ACK, seq, &body).await?;
        }
        CMD_SET_DEVICE_INFO => {
            ctrl.send_auto(CMD_SET_DEVICE_INFO_ACK, seq, &[]).await?;
        }
        CMD_GET_MIRROR_MODE => {
            // Keep mobile audio mode enabled so the phone always honors reverse transport controls
            // (`key-prev`, `key-next`, `key-pause`, `key-resume`), including after reconnects.
            ctrl.send_auto(CMD_GET_MIRROR_MODE_ACK, seq, &scalar_ack(MOBILE_AUDIO_MODE))
                .await?;
        }
        CMD_GET_VOLUME => {
            ctrl.send_auto(CMD_GET_VOLUME_ACK, seq, &scalar_ack(inner.volume()))
                .await?;
        }
        CMD_GET_MEDIA_INFO => {
            ctrl.notify(&EMPTY_MEDIA_INFO_EX_NOTIFY).await?;
        }
        CMD_GET_STATE | CMD_PLAYER_GET_STATE => {
            let ack = if cmd == CMD_GET_STATE {
                CMD_GET_STATE_ACK
            } else {
                CMD_PLAYER_GET_STATE_ACK
            };
            let state = inner.phase().wire_state();
            ctrl.send_auto(ack, seq, &scalar_ack(state.into())).await?;
        }
        CMD_HEARTBEAT => {
            ctrl.send_auto(CMD_HEARTBEAT_ACK, seq, &[]).await?;
        }
        CMD_SET_PLAY_SOURCE => {
            ctrl.send_auto(CMD_SET_PLAY_SOURCE_ACK, seq, &[]).await?;
        }
        CMD_SET_MIRROR_KEY => {
            match MirrorKey::parse(payload) {
                Ok(key) => {
                    if ctrl.is_active()
                        && let Ok(stream_key) = key.stream_key_bytes()
                        && let Some(tx) = &inner.media_tx
                    {
                        let _ = tx.try_send(AudioHandoffRequest::UpdateStreamKey(stream_key));
                    }
                    ctrl.mirror_key = Some(key);
                }
                Err(err) => {
                    tracing::warn!("failed to parse SetMirrorKey: {err:#}");
                }
            }
            ctrl.send_auto(CMD_SET_MIRROR_KEY_ACK, seq, &[0]).await?;
        }
        CMD_OPEN => {
            let target = OpenTarget::parse(payload)?;
            ctrl.send_auto(CMD_OPEN_ACK, seq, &[0, 0, 0, 0, 0]).await?;
            ctrl.notify(&encode_kv_u8("mode", target.mirror_mode))
                .await?;
            ctrl.notify(&EMPTY_MEDIA_INFO_EX_NOTIFY).await?;
            let (tx, rx) = mpsc::channel(16);
            *inner.controls.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
            ctrl.controls = Some(rx);

            let key = ctrl.mirror_key.clone().or_else(|| {
                inner
                    .prefetched_key
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            });
            let stream_key = key.as_ref().and_then(|mk| mk.stream_key_bytes().ok());
            let rtsp_auth_key = key
                .as_ref()
                .filter(|mk| !mk.auth_key.is_empty())
                .map(|mk| Zeroizing::new(mk.auth_key.clone()))
                .unwrap_or_else(|| ctrl.auth_key.clone());
            if let Some(tx) = &inner.media_tx {
                let (pcm_tx, pcm_rx) = mpsc::channel(1);
                ctrl.pcm = Some(pcm_rx);
                let _ = tx
                    .send(AudioHandoffRequest::Start {
                        local_ip: ctrl.local_ip,
                        bind_target: ctrl.bind_target.clone(),
                        peer_ip: target.host_ip,
                        rtsp_port: target.port,
                        stream_key,
                        rtsp_auth_key,
                        fallback_auth_key: ctrl.auth_key.clone(),
                        volume: inner.volume(),
                        pcm_tx,
                    })
                    .await;
            }
            update_snapshot(inner, |snap| {
                snap.phase = AudioHandoffPhase::Buffering;
            });
            tracing::info!(
                peer = %target.host_ip,
                port = target.port,
                encrypted_stream = key.is_some(),
                "audio handoff stream opening"
            );
        }
        CMD_CLOSE => {
            ctrl.send_auto(CMD_CLOSE_ACK, seq, &[]).await?;
            ctrl.finish_stream(inner);
        }
        CMD_PAUSE | CMD_RESUME => {
            let paused = cmd == CMD_PAUSE;
            let ack = if paused {
                CMD_PAUSE_ACK
            } else {
                CMD_RESUME_ACK
            };
            ctrl.send_auto(ack, seq, &[]).await?;
            inner.set_paused(paused).await;
            ctrl.notify(&encode_kv_u8("state", inner.phase().wire_state()))
                .await?;
        }
        CMD_SET_VOLUME => {
            ctrl.send_auto(CMD_SET_VOLUME_ACK, seq, &[]).await?;
            if let Some(bytes) = payload.first_chunk() {
                ctrl.send_control(inner, PlaybackAction::Volume(u32::from_be_bytes(*bytes)))
                    .await?;
            }
        }
        CMD_SET_MEDIA_INFO | CMD_PLAYER_SET_MEDIA_INFO | CMD_NOTIFY => {
            match cmd {
                CMD_SET_MEDIA_INFO => ctrl.send_auto(CMD_SET_MEDIA_INFO_ACK, seq, &[]).await?,
                CMD_PLAYER_SET_MEDIA_INFO => {
                    ctrl.send_auto(CMD_PLAYER_SET_MEDIA_INFO_ACK, seq, &[])
                        .await?
                }
                _ => {}
            }
            if let Some(meta) = AudioMediaMetadata::parse(payload) {
                tracing::debug!(
                    cmd = format_args!("{cmd:#06x}"),
                    has_title = !meta.title.is_empty(),
                    has_artist = !meta.artist.is_empty(),
                    has_album = !meta.album.is_empty(),
                    duration_ms = meta.duration_ms,
                    cover_bytes = meta.cover_art.as_ref().map_or(0, Vec::len),
                    has_cover_url = meta.cover_url.is_some(),
                    "audio handoff media metadata received"
                );
                update_snapshot(inner, |snap| {
                    if snap.metadata.merge_from(meta) {
                        snap.position_ms = 0;
                    }
                });
            } else if cmd != CMD_NOTIFY {
                tracing::debug!(
                    cmd,
                    seq,
                    len = payload.len(),
                    "audio handoff media info has no track fields"
                );
            }
        }
        CMD_SET_POSITION => {
            if payload.len() >= 8 {
                let pos_ms = u64::from_be_bytes(payload[..8].try_into().unwrap());
                update_snapshot(inner, |snap| {
                    snap.position_ms = pos_ms;
                });
            }
            ctrl.send_auto(CMD_SET_POSITION_ACK, seq, &[]).await?;
        }
        CMD_SET_MEDIA_STATE | CMD_PLAYER_SET_STATE => {
            let ack = if cmd == CMD_SET_MEDIA_STATE {
                CMD_SET_MEDIA_STATE_ACK
            } else {
                CMD_PLAYER_SET_STATE_ACK
            };
            ctrl.send_auto(ack, seq, &[]).await?;
            if let Some(state) = parse_playback_state(payload) {
                inner.set_paused(state == STATE_PAUSED).await;
            }
        }
        other => {
            tracing::debug!(
                cmd = format_args!("{other:#06x}"),
                seq,
                len = payload.len(),
                "unhandled audio handoff command"
            );
            if other < 0x1000 && other % 2 == 0 {
                let _ = ctrl.send_auto(other + 1, seq, &[]).await;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn encrypted_handoff_exchanges_playback_controls_and_volume() -> Result<()> {
        let (session, _peer) = crate::session::tests::ready_lan_pair().await;
        let hub = AudioHandoffHub::with_port(0);
        let (media_tx, mut media_rx) = mpsc::channel(8);
        let controller = AudioHandoffController::start(
            &session,
            &hub,
            Some(media_tx),
            "HyperClix Test".into(),
            None,
            None,
        )
        .await?;
        let port = {
            let listeners = hub.listeners.lock().unwrap();
            listeners.values().next().unwrap().local_port
        };

        // Simulate the phone connecting to TCP control port and running the full handshake.
        let mut phone = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        let local_addr = phone.local_addr()?;
        let auth_key = derive_control_auth_key(
            Ipv4Addr::LOCALHOST,
            port,
            Ipv4Addr::LOCALHOST,
            local_addr.port(),
        );
        let mut key_iv = [0u8; 16];
        key_iv.copy_from_slice(&auth_key.as_bytes()[..16]);
        let mut phone_tx = SafetyCipher::new(key_iv, key_iv);
        let mut phone_rx = SafetyCipher::new(key_iv, key_iv);

        // 0: receive 0x0028 DeviceId
        let dev_id = read_control_frame(&mut phone).await?.unwrap();
        assert_eq!(dev_id.command, CMD_DEVICE_ID);
        assert_eq!(dev_id.payload.len(), 14);

        // 1: GetVersion -> GetVersionAck
        phone
            .write_all(&encode_frame(CMD_GET_VERSION, 1, b"3.2.6051414\0"))
            .await?;
        let ver_ack = read_control_frame(&mut phone).await?.unwrap();
        assert_eq!(ver_ack.command, CMD_GET_VERSION_ACK);
        assert!(ver_ack.payload.starts_with(RECEIVER_VERSION.as_bytes()));

        // 2: AuthAck -> 3 plaintext NOTIFYs (seq 5, 6, 7)
        phone
            .write_all(&encode_frame(CMD_AUTH_ACK, 2, &[b'a'; 40]))
            .await?;
        for expected_seq in [5, 6, 7] {
            let n = read_control_frame(&mut phone).await?.unwrap();
            assert_eq!(n.command, CMD_NOTIFY);
            assert_eq!(n.sequence, expected_seq);
        }

        // 3: SafetyInfo -> plain SafetyInfoAck + encrypted SafetyAuth
        let offer = encode_safety_envelope(false, br#"{"aesKeyType":"1,2"}"#)?;
        phone
            .write_all(&encode_frame(CMD_SAFETY_INFO, 3, &offer))
            .await?;
        let info_ack = read_control_frame(&mut phone).await?.unwrap();
        assert_eq!(info_ack.command, CMD_SAFETY_INFO_ACK);
        let (_, sel_json) = decode_safety_envelope(&info_ack.payload)?;
        assert!(std::str::from_utf8(sel_json)?.contains(r#""aesKeyType":"2""#));

        let chal = read_control_frame(&mut phone).await?.unwrap();
        assert_eq!(chal.command, CMD_SAFETY_AUTH);
        let chal_plain = phone_rx.decrypt(&chal.payload)?;
        let (_, chal_json) = decode_safety_envelope(&chal_plain)?;
        let receiver_auth_msg = parse_safety_auth_msg(chal_json)?;

        // 4: Phone sends encrypted SafetyAuth (seq=9) and SafetyAuthAck
        let phone_auth_msg = "0123456789abcdef0123456789abcdef";
        let phone_auth_env =
            encode_safety_envelope(false, encode_safety_auth_json(phone_auth_msg).as_bytes())?;
        phone
            .write_all(&encode_frame(
                CMD_SAFETY_AUTH,
                9,
                &phone_tx.encrypt(&phone_auth_env),
            ))
            .await?;
        let ack_for_receiver = hmac_sha256_hex(auth_key.as_bytes(), receiver_auth_msg.as_bytes());
        let phone_ack_env = encode_safety_envelope(
            true,
            encode_safety_auth_ack_json(&ack_for_receiver).as_bytes(),
        )?;
        phone
            .write_all(&encode_frame(
                CMD_SAFETY_AUTH_ACK,
                10,
                &phone_tx.encrypt(&phone_ack_env),
            ))
            .await?;

        // 5: Receiver replies encrypted SafetyAuthAck (seq=9!) + empty mediaInfoEx NOTIFY
        let recv_ack = read_control_frame(&mut phone).await?.unwrap();
        assert_eq!(recv_ack.command, CMD_SAFETY_AUTH_ACK);
        assert_eq!(recv_ack.sequence, 9);
        let recv_ack_plain = phone_rx.decrypt(&recv_ack.payload)?;
        let (_, recv_ack_json) = decode_safety_envelope(&recv_ack_plain)?;
        assert_eq!(
            parse_safety_auth_ack(recv_ack_json)?,
            hmac_sha256_hex(auth_key.as_bytes(), phone_auth_msg.as_bytes())
        );
        let (mut incoming, mut phone) = phone.into_split();
        let mut expect = async |command: u16, seq: u16, body: &[u8]| -> Result<()> {
            let frame =
                tokio::time::timeout(Duration::from_secs(2), read_control_frame(&mut incoming))
                    .await??
                    .context("receiver closed control channel")?;
            assert_eq!((frame.command, frame.sequence), (command, seq));
            assert_eq!(phone_rx.decrypt(&frame.payload)?, body);
            Ok(())
        };
        expect(CMD_NOTIFY, 8, &EMPTY_MEDIA_INFO_EX_NOTIFY).await?;
        assert!(controller.control(PlaybackAction::Next).is_err());
        phone
            .write_all(&encode_frame(
                CMD_GET_MIRROR_MODE,
                11,
                &phone_tx.encrypt(&[]),
            ))
            .await?;
        expect(CMD_GET_MIRROR_MODE_ACK, 11, &[0, 0, 0, 0, 1]).await?;

        // 6: SetMirrorKey + Open -> media layer receives AudioHandoffRequest::Start
        let mk = br#"{"wlan0ip":"127.0.0.1","authKey":"1111222233334444","streamKey":"aaaabbbbccccdddd","streamIV":"0000111122223333"}"#;
        phone
            .write_all(&encode_frame(CMD_SET_MIRROR_KEY, 12, &phone_tx.encrypt(mk)))
            .await?;
        expect(CMD_SET_MIRROR_KEY_ACK, 12, &[0]).await?;

        phone
            .write_all(&encode_frame(
                CMD_OPEN,
                13,
                &phone_tx.encrypt(b"wfd://127.0.0.1:7236?mirrorMode=1\0"),
            ))
            .await?;
        expect(CMD_OPEN_ACK, 13, &[0; 5]).await?;
        expect(CMD_NOTIFY, 9, b"\x04mode\x03\x01").await?;
        expect(CMD_NOTIFY, 10, &EMPTY_MEDIA_INFO_EX_NOTIFY).await?;

        let req = tokio::time::timeout(Duration::from_secs(2), media_rx.recv())
            .await?
            .unwrap();
        let AudioHandoffRequest::Start {
            peer_ip,
            rtsp_port,
            stream_key,
            rtsp_auth_key,
            pcm_tx,
            ..
        } = req
        else {
            panic!("expected AudioHandoffRequest::Start");
        };
        assert_eq!(peer_ip, Ipv4Addr::LOCALHOST);
        assert_eq!(rtsp_port, 7236);
        assert_eq!(stream_key.as_deref(), Some(b"aaaabbbbccccdddd"));
        assert_eq!(&*rtsp_auth_key, "1111222233334444");

        // First PCM, receiver controls and volume echoes share one notification sequence.
        pcm_tx.try_send(31_750)?;
        expect(CMD_NOTIFY, 11, &encode_first_audio_pcm_notify(31_750)).await?;
        expect(CMD_NOTIFY, 12, &EMPTY_MEDIA_INFO_EX_NOTIFY).await?;
        expect(CMD_NOTIFY, 13, b"\x05state\x03\x02").await?;
        assert_eq!(
            controller.current().unwrap().phase,
            AudioHandoffPhase::Playing
        );

        // Interleave a local action with a partially received encrypted query.
        let query = encode_frame(CMD_GET_VOLUME, 14, &phone_tx.encrypt(&[]));
        phone.write_all(&query[..FRAME_HEADER_LEN + 1]).await?;
        tokio::task::yield_now().await;
        controller.control(PlaybackAction::Volume(42))?;
        expect(CMD_NOTIFY, 14, b"\x06volume\x07\0\0\0\x2a").await?;
        assert!(matches!(
            media_rx.try_recv(),
            Ok(AudioHandoffRequest::SetVolume(42))
        ));
        phone.write_all(&query[FRAME_HEADER_LEN + 1..]).await?;
        expect(CMD_GET_VOLUME_ACK, 14, &[0, 0, 0, 0, 42]).await?;

        let mut send = async |cmd, seq, body: &[u8]| {
            phone
                .write_all(&encode_frame(cmd, seq, &phone_tx.encrypt(body)))
                .await
        };
        send(CMD_SET_VOLUME, 15, &65u32.to_be_bytes()).await?;
        expect(CMD_SET_VOLUME_ACK, 15, &[]).await?;
        expect(CMD_NOTIFY, 15, b"\x06volume\x07\0\0\0\x41").await?;
        assert!(matches!(
            media_rx.try_recv(),
            Ok(AudioHandoffRequest::SetVolume(65))
        ));
        assert_eq!(controller.current().unwrap().volume, 65);

        let first = br#"{"mTitle":"First","mArtist":"Band","volume":0}"#;
        send(CMD_SET_MEDIA_INFO, 16, first).await?;
        expect(CMD_SET_MEDIA_INFO_ACK, 16, &[]).await?;
        assert_eq!(controller.current().unwrap().metadata.title, "First");
        assert_eq!(controller.current().unwrap().volume, 65);

        // A second device-control handshake from a stale cached entry must close cleanly
        // without disrupting the active primary connection or playback stream.
        let mut dup = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        assert_eq!(
            read_control_frame(&mut dup).await?.unwrap().command,
            CMD_DEVICE_ID
        );
        dup.write_all(&encode_frame(CMD_GET_VERSION, 1, b"3.2.6051414\0"))
            .await?;
        assert!(
            tokio::time::timeout(Duration::from_secs(2), read_control_frame(&mut dup))
                .await??
                .is_none()
        );
        assert_eq!(
            controller.current().unwrap().phase,
            AudioHandoffPhase::Playing
        );

        // A player connection can publish the next track without taking over the stream.
        let mut player = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        assert_eq!(
            read_control_frame(&mut player).await?.unwrap().command,
            CMD_DEVICE_ID
        );
        let second = br#"{"mediaInfo":{"title":"Second","durationMs":122000}}"#;
        player
            .write_all(&encode_frame(CMD_PLAYER_SET_MEDIA_INFO, 1, second))
            .await?;
        let ack = read_control_frame(&mut player).await?.unwrap();
        assert_eq!(
            (ack.command, ack.sequence),
            (CMD_PLAYER_SET_MEDIA_INFO_ACK, 1)
        );
        drop(player);
        let snapshot = controller.current().unwrap();
        assert_eq!(snapshot.phase, AudioHandoffPhase::Playing);
        assert_eq!(snapshot.metadata.title, "Second");
        assert!(snapshot.metadata.artist.is_empty());
        assert_eq!(snapshot.metadata.duration_ms, 122_000);

        for (seq, action) in [
            (16, PlaybackAction::Previous),
            (17, PlaybackAction::Next),
            (18, PlaybackAction::Pause),
            (19, PlaybackAction::Resume),
        ] {
            controller.control(action)?;
            expect(CMD_NOTIFY, seq, &action.notification_payload()).await?;
            if matches!(action, PlaybackAction::Pause | PlaybackAction::Resume) {
                let paused = action == PlaybackAction::Pause;
                assert!(
                    matches!(media_rx.try_recv(), Ok(AudioHandoffRequest::SetPaused(p)) if p == paused)
                );
                assert_eq!(
                    controller.current().unwrap().phase == AudioHandoffPhase::Paused,
                    paused
                );
            }
        }
        let notice = br#"{"mediaInfoEx":{"title":"Third"}}"#;
        send(CMD_NOTIFY, 17, notice).await?;
        send(CMD_SET_MEDIA_STATE, 18, &3u32.to_be_bytes()).await?;
        expect(CMD_SET_MEDIA_STATE_ACK, 18, &[]).await?;
        assert_eq!(controller.current().unwrap().metadata.title, "Third");
        assert_eq!(
            controller.current().unwrap().phase,
            AudioHandoffPhase::Paused
        );
        send(CMD_GET_STATE, 19, &[]).await?;
        expect(CMD_GET_STATE_ACK, 19, &[0, 0, 0, 0, 3]).await?;
        send(CMD_GET_MIRROR_MODE, 22, &[]).await?;
        expect(CMD_GET_MIRROR_MODE_ACK, 22, &[0, 0, 0, 0, 1]).await?;

        // Media EOF without a control CLOSE must hide the controls, even when paused.
        let mut state = controller.inner.state.subscribe();
        drop(pcm_tx);
        tokio::time::timeout(Duration::from_secs(2), state.changed()).await??;
        assert_eq!(
            controller.current().unwrap().phase,
            AudioHandoffPhase::Standby
        );
        assert_eq!(
            controller.current().unwrap().metadata,
            AudioMediaMetadata::default()
        );
        assert!(controller.control(PlaybackAction::Pause).is_err());
        send(CMD_OPEN, 20, b"wfd://127.0.0.1:7236?mirrorMode=1\0").await?;
        expect(CMD_OPEN_ACK, 20, &[0; 5]).await?;
        expect(CMD_NOTIFY, 20, b"\x04mode\x03\x01").await?;
        expect(CMD_NOTIFY, 21, &EMPTY_MEDIA_INFO_EX_NOTIFY).await?;
        assert_eq!(
            controller.current().unwrap().phase,
            AudioHandoffPhase::Buffering
        );
        send(CMD_CLOSE, 21, &[]).await?;
        expect(CMD_CLOSE_ACK, 21, &[]).await?;
        assert_eq!(
            controller.current().unwrap().phase,
            AudioHandoffPhase::Standby
        );

        // Drain earlier media requests so we can verify Stop arrives strictly after key-pause.
        while media_rx.try_recv().is_ok() {}

        // Local stop_playback pauses phone playback first, stops media, and keeps control alive.
        send(CMD_OPEN, 23, b"wfd://127.0.0.1:7236?mirrorMode=1\0").await?;
        expect(CMD_OPEN_ACK, 23, &[0; 5]).await?;
        expect(CMD_NOTIFY, 22, b"\x04mode\x03\x01").await?;
        expect(CMD_NOTIFY, 23, &EMPTY_MEDIA_INFO_EX_NOTIFY).await?;
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), media_rx.recv()).await?,
            Some(AudioHandoffRequest::Start { .. })
        ));
        controller.stop_playback();
        expect(
            CMD_NOTIFY,
            24,
            &PlaybackAction::Pause.notification_payload(),
        )
        .await?;
        expect(CMD_NOTIFY, 25, b"\x05state\x03\x00").await?;
        assert!(matches!(media_rx.try_recv(), Ok(AudioHandoffRequest::Stop)));
        assert_eq!(
            controller.current().unwrap().phase,
            AudioHandoffPhase::Standby
        );

        // After the primary control socket disconnects, a fresh handshake succeeds immediately.
        drop(phone);
        drop(incoming);
        for _ in 0..50 {
            if controller
                .inner
                .primary_control
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut reconnect = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        assert_eq!(
            read_control_frame(&mut reconnect).await?.unwrap().command,
            CMD_DEVICE_ID
        );
        reconnect
            .write_all(&encode_frame(CMD_GET_VERSION, 1, b"3.2.6051414\0"))
            .await?;
        let ack = tokio::time::timeout(Duration::from_secs(2), read_control_frame(&mut reconnect))
            .await??
            .context("reconnected control channel closed unexpectedly")?;
        assert_eq!(ack.command, CMD_GET_VERSION_ACK);
        drop(reconnect);

        controller.stop().await;
        session.close().await
    }
}
