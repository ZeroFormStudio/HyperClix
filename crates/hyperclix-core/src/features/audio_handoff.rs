//! Phone-to-PC audio handoff controller: `smartplay` service, shared TCP 8899 dispatch,
//! SafetyData v1 control handshake, and flat signaling to the in-process media layer.
use crate::{
    net::{self, NetBindTarget},
    session::{ChannelEvent, CoreEvent, Session},
    transport::discovery,
};
use anyhow::{Context, Result, ensure};
use hyperclix_proto::{
    messages::{
        audio_control::{
            CMD_AUTH_ACK, CMD_DEVICE_ID, CMD_GET_DEVICE_INFO, CMD_GET_DEVICE_INFO_ACK,
            CMD_GET_MEDIA_INFO, CMD_GET_MIRROR_MODE, CMD_GET_MIRROR_MODE_ACK, CMD_GET_STATE,
            CMD_GET_STATE_ACK, CMD_GET_VERSION, CMD_GET_VERSION_ACK, CMD_GET_VOLUME,
            CMD_GET_VOLUME_ACK, CMD_HEARTBEAT, CMD_HEARTBEAT_ACK, CMD_NOTIFY, CMD_OPEN,
            CMD_OPEN_ACK, CMD_PAUSE, CMD_PAUSE_ACK, CMD_RESUME, CMD_RESUME_ACK, CMD_SAFETY_AUTH,
            CMD_SAFETY_AUTH_ACK, CMD_SAFETY_INFO, CMD_SAFETY_INFO_ACK, CMD_SET_DEVICE_INFO,
            CMD_SET_DEVICE_INFO_ACK, CMD_SET_MEDIA_INFO, CMD_SET_MEDIA_INFO_ACK,
            CMD_SET_MEDIA_STATE, CMD_SET_MEDIA_STATE_ACK, CMD_SET_MIRROR_KEY,
            CMD_SET_MIRROR_KEY_ACK, CMD_SET_PLAY_SOURCE, CMD_SET_PLAY_SOURCE_ACK, CMD_SET_POSITION,
            CMD_SET_POSITION_ACK, CMD_SET_VOLUME, CMD_SET_VOLUME_ACK, ControlFrame,
            EMPTY_MEDIA_INFO_EX_NOTIFY, FRAME_HEADER_LEN, encode_device_info_ack,
            encode_first_audio_pcm_notify, encode_frame, encode_kv_u8, encode_kv_u32,
        },
        audio_handoff::{
            AudioDiscoveryIdentity, AudioMediaMetadata, CONTROL_PORT, MirrorKey, OpenTarget,
            RECEIVER_VERSION, SafetyCipher, build_safety_selection_json, decode_safety_envelope,
            derive_control_auth_key, derive_receiver_device_id, encode_safety_auth_ack_json,
            encode_safety_auth_json, encode_safety_envelope, hmac_sha256_hex, is_safety_frame,
            parse_safety_auth_ack, parse_safety_auth_msg,
        },
    },
    service,
};
use rand::RngCore;
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex as StdMutex, Weak,
        atomic::{AtomicU32, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{broadcast, mpsc, oneshot, watch},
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
        first_pcm_tx: oneshot::Sender<u32>,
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
    volume: AtomicU32,
    mdns_stop: watch::Sender<bool>,
    prefetched_key: StdMutex<Option<MirrorKey>>,
    _registration: StdMutex<Option<RegistrationGuard>>,
    tasks: StdMutex<Vec<JoinHandle<()>>>,
}

impl Drop for ControllerInner {
    fn drop(&mut self) {
        let _ = self.mdns_stop.send(true);
        self._registration
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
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
    /// Publish `smartplay`, start active `_lyra-mdns._udp` advertisement, and register on TCP 8899.
    pub async fn start(
        session: &Session,
        hub: &AudioHandoffHub,
        media_tx: Option<mpsc::Sender<AudioHandoffRequest>>,
        local_name: String,
    ) -> Result<Self> {
        let local_ip = session
            .local_ip()
            .context("audio handoff requires an IP session")?;
        let peer_ip = session
            .peer_ip()
            .context("audio handoff requires a peer IPv4 address")?;
        let bind_target = session.bind_target().unwrap_or_default();
        let (registration, rx, bound_port) = hub.register(local_ip, &bind_target, peer_ip)?;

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
            volume: AtomicU32::new(initial.volume),
            mdns_stop,
            prefetched_key: StdMutex::new(None),
            _registration: StdMutex::new(Some(registration)),
            tasks: StdMutex::new(Vec::new()),
        });
        session.emit(CoreEvent::AudioHandoffUpdated {
            session_id: session.id().to_owned(),
            state: Some(initial),
        });

        let mut tasks = Vec::new();
        // Actively publish `_lyra-mdns._udp`, `_mi-connect._udp`, and UDP 5355 `_miplay_lan._tcp`.
        if let Some(adapter_id) = bind_target.name.clone() {
            let identity = AudioDiscoveryIdentity::new(&session.account().short_id(), &local_name);
            let lyra_port = session.local_port().unwrap_or(bound_port);
            tasks.push(tokio::spawn(async move {
                if let Err(err) = discovery::advertise_audio_lan(
                    &adapter_id,
                    &identity,
                    lyra_port,
                    bound_port,
                    mdns_stop_rx,
                )
                .await
                {
                    tracing::warn!("audio handoff LAN discovery advertisement ended: {err:#}");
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

    /// Adjust local receiver playback volume (0..=100).
    pub fn set_volume(&self, percent: u32) {
        let clamped = percent.min(100);
        self.inner.volume.store(clamped, Ordering::Release);
        if let Some(tx) = &self.inner.media_tx {
            let _ = tx.try_send(AudioHandoffRequest::SetVolume(clamped));
        }
        update_snapshot(&self.inner, |snap| {
            snap.volume = clamped;
        });
    }

    /// Stop the current audio playback stream while keeping the receiver listening.
    pub fn stop_playback(&self) {
        if let Some(tx) = &self.inner.media_tx {
            let _ = tx.try_send(AudioHandoffRequest::Stop);
        }
        update_snapshot(&self.inner, |snap| {
            snap.phase = AudioHandoffPhase::Standby;
            snap.position_ms = 0;
        });
    }

    pub async fn stop(&self) {
        let _ = self.inner.mdns_stop.send(true);
        self.inner
            ._registration
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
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
    mut rx: mpsc::Receiver<(TcpStream, SocketAddr)>,
    local_ip: Ipv4Addr,
    bind_target: NetBindTarget,
    weak: Weak<ControllerInner>,
) {
    let mut active: Option<JoinHandle<()>> = None;
    while let Some((socket, peer_addr)) = rx.recv().await {
        if let Some(prev) = active.take() {
            prev.abort();
            let _ = prev.await;
        }
        let Some(inner) = weak.upgrade() else {
            break;
        };
        let target = bind_target.clone();
        active = Some(tokio::spawn(async move {
            if let Err(err) =
                serve_control_connection(socket, peer_addr, local_ip, target, Arc::clone(&inner))
                    .await
            {
                tracing::info!(%peer_addr, "audio handoff control session ended: {err:#}");
            }
            if let Some(tx) = &inner.media_tx {
                let _ = tx.send(AudioHandoffRequest::Stop).await;
            }
            update_snapshot(&inner, |snap| {
                snap.phase = AudioHandoffPhase::Standby;
                snap.position_ms = 0;
            });
        }));
    }
    if let Some(prev) = active {
        prev.abort();
    }
}

struct ControlSession {
    socket: TcpStream,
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
    play_state: u8,
}

impl ControlSession {
    fn new(
        socket: TcpStream,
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
            socket,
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
            play_state: 0,
        }
    }

    fn next_notify_seq(&mut self) -> u16 {
        let seq = self.notify_seq;
        self.notify_seq = self.notify_seq.wrapping_add(1).max(8);
        seq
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
        self.socket.write_all(&wire).await?;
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

    async fn send_empty_media_info(&mut self) -> Result<()> {
        let seq = self.next_notify_seq();
        self.send_auto(CMD_NOTIFY, seq, &EMPTY_MEDIA_INFO_EX_NOTIFY)
            .await
    }

    async fn send_state_notify(&mut self, state: u8) -> Result<()> {
        self.play_state = state;
        let seq = self.next_notify_seq();
        let body = encode_kv_u8("state", state);
        self.send_auto(CMD_NOTIFY, seq, &body).await
    }
}

async fn read_control_frame(socket: &mut TcpStream) -> Result<Option<ControlFrame>> {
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
    socket: TcpStream,
    peer_addr: SocketAddr,
    local_ip: Ipv4Addr,
    bind_target: NetBindTarget,
    inner: Arc<ControllerInner>,
) -> Result<()> {
    let _ = socket.set_nodelay(true);
    let local_addr = socket.local_addr()?;
    let IpAddr::V4(peer_ip) = peer_addr.ip() else {
        return Ok(());
    };
    let mut ctrl = ControlSession::new(
        socket,
        local_ip,
        local_addr.port(),
        peer_ip,
        peer_addr.port(),
        bind_target,
    );
    tracing::info!(%peer_addr, local_port = local_addr.port(), "audio handoff control connected");
    update_snapshot(&inner, |snap| {
        snap.phase = AudioHandoffPhase::Connected;
    });

    // Step 0: send 14-digit receiver device ID immediately after accept.
    ctrl.send_plain(CMD_DEVICE_ID, 4, inner.device_id.as_bytes())
        .await?;

    let mut first_pcm_rx: Option<oneshot::Receiver<u32>> = None;

    loop {
        let maybe_frame = tokio::select! {
            biased;
            res = async { first_pcm_rx.as_mut().unwrap().await }, if first_pcm_rx.is_some() => {
                first_pcm_rx = None;
                if let Ok(buffer_us) = res {
                    let seq = ctrl.next_notify_seq();
                    let body = encode_first_audio_pcm_notify(buffer_us);
                    ctrl.send_auto(CMD_NOTIFY, seq, &body).await?;
                    ctrl.send_empty_media_info().await?;
                    ctrl.send_state_notify(3).await?;
                    update_snapshot(&inner, |snap| {
                        snap.phase = AudioHandoffPhase::Playing;
                    });
                    tracing::info!(buffer_us, "audio handoff first PCM reported");
                }
                continue;
            }
            frame = read_control_frame(&mut ctrl.socket) => frame?,
        };
        let Some(frame) = maybe_frame else {
            break;
        };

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

        handle_command(
            &mut ctrl,
            &inner,
            frame.command,
            frame.sequence,
            &payload,
            &mut first_pcm_rx,
        )
        .await?;
    }
    Ok(())
}

async fn handle_command(
    ctrl: &mut ControlSession,
    inner: &ControllerInner,
    cmd: u16,
    seq: u16,
    payload: &[u8],
    first_pcm_rx: &mut Option<oneshot::Receiver<u32>>,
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
            ctrl.send_plain(CMD_NOTIFY, 7, &encode_kv_u8("state", 0))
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
            ctrl.send_empty_media_info().await?;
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
            ctrl.send_auto(CMD_GET_MIRROR_MODE_ACK, seq, &[0, 0, 0, 0, 2])
                .await?;
        }
        CMD_GET_VOLUME => {
            let vol = inner.volume.load(Ordering::Acquire);
            let mut body = [0u8; 5];
            body[1..5].copy_from_slice(&vol.to_be_bytes());
            ctrl.send_auto(CMD_GET_VOLUME_ACK, seq, &body).await?;
        }
        CMD_GET_MEDIA_INFO => {
            ctrl.send_empty_media_info().await?;
        }
        CMD_GET_STATE => {
            ctrl.send_auto(CMD_GET_STATE_ACK, seq, &[0, ctrl.play_state])
                .await?;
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
                    if ctrl.play_state > 0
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
            ctrl.send_empty_media_info().await?;
            ctrl.play_state = 1;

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
            let (pcm_tx, pcm_rx) = oneshot::channel();
            *first_pcm_rx = Some(pcm_rx);
            if let Some(tx) = &inner.media_tx {
                let _ = tx
                    .send(AudioHandoffRequest::Start {
                        local_ip: ctrl.local_ip,
                        bind_target: ctrl.bind_target.clone(),
                        peer_ip: target.host_ip,
                        rtsp_port: target.port,
                        stream_key,
                        rtsp_auth_key,
                        fallback_auth_key: ctrl.auth_key.clone(),
                        volume: inner.volume.load(Ordering::Acquire),
                        first_pcm_tx: pcm_tx,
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
        CMD_PAUSE => {
            ctrl.send_auto(CMD_PAUSE_ACK, seq, &[]).await?;
            if let Some(tx) = &inner.media_tx {
                let _ = tx.send(AudioHandoffRequest::SetPaused(true)).await;
            }
            ctrl.send_state_notify(2).await?;
            update_snapshot(inner, |snap| {
                snap.phase = AudioHandoffPhase::Paused;
            });
        }
        CMD_RESUME => {
            ctrl.send_auto(CMD_RESUME_ACK, seq, &[]).await?;
            if let Some(tx) = &inner.media_tx {
                let _ = tx.send(AudioHandoffRequest::SetPaused(false)).await;
            }
            ctrl.send_state_notify(3).await?;
            update_snapshot(inner, |snap| {
                snap.phase = AudioHandoffPhase::Playing;
            });
        }
        CMD_SET_VOLUME => {
            if payload.len() >= 4 {
                let vol =
                    u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]).min(100);
                inner.volume.store(vol, Ordering::Release);
                let mut body = [0u8; 5];
                body[1..5].copy_from_slice(&vol.to_be_bytes());
                ctrl.send_auto(CMD_SET_VOLUME_ACK, seq, &body).await?;
                let nseq = ctrl.next_notify_seq();
                ctrl.send_auto(CMD_NOTIFY, nseq, &encode_kv_u32("volume", vol))
                    .await?;
                if let Some(tx) = &inner.media_tx {
                    let _ = tx.send(AudioHandoffRequest::SetVolume(vol)).await;
                }
                update_snapshot(inner, |snap| {
                    snap.volume = vol;
                });
            } else {
                ctrl.send_auto(CMD_SET_VOLUME_ACK, seq, &[0]).await?;
            }
        }
        CMD_SET_MEDIA_INFO => {
            let meta = AudioMediaMetadata::parse_tlv(payload);
            ctrl.send_auto(CMD_SET_MEDIA_INFO_ACK, seq, &[]).await?;
            if !meta.title.is_empty() || !meta.artist.is_empty() || !meta.album.is_empty() {
                update_snapshot(inner, |snap| {
                    snap.metadata = meta;
                });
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
        CMD_SET_MEDIA_STATE => {
            ctrl.send_auto(CMD_SET_MEDIA_STATE_ACK, seq, &[]).await?;
        }
        CMD_NOTIFY => {
            tracing::debug!(seq, len = payload.len(), "peer audio NOTIFY received");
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
    use hyperclix_proto::messages::audio_control;
    use std::time::Duration;

    #[tokio::test]
    async fn full_control_handshake_and_open_dispatches_media_start() -> Result<()> {
        let (session, _peer) = crate::session::tests::ready_lan_pair().await;
        let hub = AudioHandoffHub::with_port(0);
        let (media_tx, mut media_rx) = mpsc::channel(8);
        let controller =
            AudioHandoffController::start(&session, &hub, Some(media_tx), "HyperClix Test".into())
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
        let empty_mi = read_control_frame(&mut phone).await?.unwrap();
        assert_eq!(empty_mi.command, CMD_NOTIFY);
        assert_eq!(
            phone_rx.decrypt(&empty_mi.payload)?,
            EMPTY_MEDIA_INFO_EX_NOTIFY
        );

        // 6: SetMirrorKey + Open -> media layer receives AudioHandoffRequest::Start
        let mk = br#"{"wlan0ip":"127.0.0.1","authKey":"1111222233334444","streamKey":"aaaabbbbccccdddd","streamIV":"0000111122223333"}"#;
        phone
            .write_all(&encode_frame(CMD_SET_MIRROR_KEY, 11, &phone_tx.encrypt(mk)))
            .await?;
        let mk_ack = read_control_frame(&mut phone).await?.unwrap();
        assert_eq!(mk_ack.command, CMD_SET_MIRROR_KEY_ACK);
        let _ = phone_rx.decrypt(&mk_ack.payload)?;

        phone
            .write_all(&encode_frame(
                CMD_OPEN,
                12,
                &phone_tx.encrypt(b"wfd://127.0.0.1:7236?mirrorMode=1\0"),
            ))
            .await?;
        let open_ack = read_control_frame(&mut phone).await?.unwrap();
        assert_eq!(open_ack.command, CMD_OPEN_ACK);
        let _ = phone_rx.decrypt(&open_ack.payload)?;
        let post_open_mi = read_control_frame(&mut phone).await?.unwrap();
        let _ = phone_rx.decrypt(&post_open_mi.payload)?;

        let req = tokio::time::timeout(Duration::from_secs(2), media_rx.recv())
            .await?
            .unwrap();
        let AudioHandoffRequest::Start {
            peer_ip,
            rtsp_port,
            stream_key,
            rtsp_auth_key,
            first_pcm_tx,
            ..
        } = req
        else {
            panic!("expected AudioHandoffRequest::Start");
        };
        assert_eq!(peer_ip, Ipv4Addr::LOCALHOST);
        assert_eq!(rtsp_port, 7236);
        assert_eq!(stream_key.as_deref(), Some(b"aaaabbbbccccdddd"));
        assert_eq!(&*rtsp_auth_key, "1111222233334444");

        // Trigger first PCM callback -> receiver sends first-audiopcm + mediaInfoEx + state=3.
        let _ = first_pcm_tx.send(31_750);
        let mut saw_first_pcm = false;
        for _ in 0..3 {
            let f = read_control_frame(&mut phone).await?.unwrap();
            assert_eq!(f.command, CMD_NOTIFY);
            let p = phone_rx.decrypt(&f.payload)?;
            if audio_control::decode_kv_fields(&p)
                .iter()
                .any(|(k, v)| *k == "first-audiopcm" && *v == audio_control::KvValue::U32(31_750))
            {
                saw_first_pcm = true;
            }
        }
        assert!(saw_first_pcm);
        assert_eq!(
            controller.current().unwrap().phase,
            AudioHandoffPhase::Playing
        );

        controller.stop().await;
        session.close().await
    }
}
