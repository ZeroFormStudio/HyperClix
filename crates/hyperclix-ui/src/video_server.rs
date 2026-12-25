//! Localhost-only per-stream authenticated binary WebSocket server streaming
//! compact NV12 / YUV420P frames from `hyperclix-media::MediaPlayer` to WebGL2 viewers.
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use hyperclix_ipc::{CameraStreamMeta, DaemonClient, ScreenStreamMeta};
use hyperclix_media::MediaPlayer;
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Mutex, watch},
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Callback, ErrorResponse, Request, Response},
        http::StatusCode,
    },
};

struct StreamAuthCallback<'a> {
    parsed: &'a mut Option<(String, String)>,
}

impl Callback for StreamAuthCallback<'_> {
    fn on_request(
        self,
        req: &Request,
        resp: Response,
    ) -> std::result::Result<Response, ErrorResponse> {
        let uri = req.uri();
        let path = uri.path();
        let stream_id = path.strip_prefix("/stream/").unwrap_or_default();
        let token = uri
            .query()
            .and_then(|q| {
                q.split('&').find_map(|pair| {
                    let (k, v) = pair.split_once('=')?;
                    (k == "token").then_some(v)
                })
            })
            .unwrap_or_default();
        if stream_id.is_empty() || token.is_empty() {
            let mut err = ErrorResponse::new(Some("missing stream_id or token".into()));
            *err.status_mut() = StatusCode::UNAUTHORIZED;
            return Err(err);
        }
        *self.parsed = Some((stream_id.to_owned(), token.to_owned()));
        Ok(resp)
    }
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ViewerMeta {
    Screen(ScreenStreamMeta),
    Camera(CameraStreamMeta),
}

impl ViewerMeta {
    pub(crate) fn stream_id(&self) -> &str {
        match self {
            Self::Screen(s) => &s.stream_id,
            Self::Camera(c) => &c.stream_id,
        }
    }

    pub(crate) fn device_id(&self) -> &str {
        match self {
            Self::Screen(s) => &s.device_id,
            Self::Camera(c) => &c.device_id,
        }
    }

    pub(crate) fn device_name(&self) -> &str {
        match self {
            Self::Screen(s) => &s.device_name,
            Self::Camera(c) => &c.device_name,
        }
    }

    pub(crate) fn is_screen(&self) -> bool {
        matches!(self, Self::Screen(_))
    }

    pub(crate) fn is_app_window(&self) -> bool {
        matches!(self, Self::Screen(s) if s.screen_id != 0 || !s.package.is_empty())
    }

    pub(crate) fn package(&self) -> &str {
        match self {
            Self::Screen(s) => &s.package,
            Self::Camera(_) => "",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct ViewerBootstrap {
    pub stream_id: String,
    pub device_id: String,
    pub device_name: String,
    pub ws_url: String,
    pub meta: ViewerMeta,
    pub is_app_window: bool,
    pub package: String,
}

#[derive(Clone, Debug, Serialize)]
struct ViewerStatsPacket {
    width: u32,
    height: u32,
    decode_fps: f64,
    display_fps: f64,
    bitrate_mbps: f64,
    hw_decoder: Option<String>,
    queued_frames: usize,
    dropped_frames: u64,
    audio_delay_ms: Option<f64>,
    gain_basis_points: u32,
    focus_muted: bool,
    waiting_keyframe: bool,
    error: Option<String>,
    audio_error: Option<String>,
    finished: bool,
}

pub(crate) struct ActiveStream {
    pub token: String,
    pub player: Arc<MediaPlayer>,
    pub stop_tx: watch::Sender<bool>,
    pub meta: ViewerMeta,
}

pub(crate) struct VideoServer {
    port: u16,
    streams: Arc<Mutex<HashMap<String, ActiveStream>>>,
    client: Arc<Mutex<Option<DaemonClient>>>,
}

impl VideoServer {
    pub(crate) async fn start(client: Arc<Mutex<Option<DaemonClient>>>) -> Result<Arc<Self>> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("failed to bind local video WebSocket port")?;
        let port = listener.local_addr()?.port();
        let streams = Arc::new(Mutex::new(HashMap::new()));
        let server = Arc::new(Self {
            port,
            streams,
            client,
        });
        let accept_server = server.clone();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((socket, addr)) => {
                        let srv = accept_server.clone();
                        tokio::spawn(async move {
                            if let Err(err) = srv.handle_client(socket, addr).await {
                                tracing::debug!("[video-ws] client {addr} ended: {err:#}");
                            }
                        });
                    }
                    Err(err) => {
                        tracing::warn!("[video-ws] accept error: {err}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });
        tracing::info!("[video-ws] listening on 127.0.0.1:{port}");
        Ok(server)
    }

    fn build_bootstrap(&self, meta: &ViewerMeta, token: &str) -> ViewerBootstrap {
        let stream_id = meta.stream_id().to_owned();
        ViewerBootstrap {
            ws_url: format!(
                "ws://127.0.0.1:{}/stream/{stream_id}?token={token}",
                self.port
            ),
            stream_id,
            device_id: meta.device_id().to_owned(),
            device_name: meta.device_name().to_owned(),
            is_app_window: meta.is_app_window(),
            package: meta.package().to_owned(),
            meta: meta.clone(),
        }
    }

    pub(crate) async fn register(&self, meta: ViewerMeta, player: MediaPlayer) -> ViewerBootstrap {
        if let ViewerMeta::Screen(s) = &meta {
            player.set_focus_muted(s.focus_muted);
        }
        let token = uuid::Uuid::new_v4().simple().to_string();
        let bootstrap = self.build_bootstrap(&meta, &token);
        let (stop_tx, _) = watch::channel(false);
        self.streams.lock().await.insert(
            bootstrap.stream_id.clone(),
            ActiveStream {
                token,
                player: Arc::new(player),
                stop_tx,
                meta,
            },
        );
        bootstrap
    }

    pub(crate) async fn get_bootstrap(&self, stream_id: &str) -> Option<ViewerBootstrap> {
        let st = self.streams.lock().await;
        let active = st.get(stream_id)?;
        Some(self.build_bootstrap(&active.meta, &active.token))
    }

    pub(crate) async fn set_focus_muted(&self, stream_id: &str, focus_muted: bool) {
        if let Some(active) = self.streams.lock().await.get(stream_id) {
            active.player.set_focus_muted(focus_muted);
        }
    }

    pub(crate) async fn set_volume(&self, stream_id: &str, gain_basis_points: u32) -> u32 {
        let clamped = gain_basis_points.min(10000);
        if let Some(active) = self.streams.lock().await.get(stream_id) {
            active.player.set_gain_basis_points(clamped);
        }
        clamped
    }

    async fn teardown_active(
        client: Option<DaemonClient>,
        stream_id: String,
        active: ActiveStream,
    ) {
        let _ = active.stop_tx.send(true);
        active.player.set_gain_basis_points(0);
        if let Some(client) = client {
            if active.meta.is_screen() {
                let _ = client.close_screen(&stream_id).await;
            } else {
                let _ = client.close_camera(&stream_id).await;
            }
        }
        active.player.stop();
        let _ = tokio::time::timeout(Duration::from_secs(3), active.player.close()).await;
    }

    pub(crate) async fn close_stream(&self, stream_id: &str) {
        let Some(active) = self.streams.lock().await.remove(stream_id) else {
            return;
        };
        let client = self.client.lock().await.clone();
        Self::teardown_active(client, stream_id.to_owned(), active).await;
    }

    fn spawn_teardown(self: &Arc<Self>, detached: Vec<(String, ActiveStream)>) {
        if detached.is_empty() {
            return;
        }
        let client_slot = self.client.clone();
        tokio::spawn(async move {
            let client = client_slot.lock().await.clone();
            futures_util::future::join_all(detached.into_iter().map(|(id, active)| {
                let client = client.clone();
                Self::teardown_active(client, id, active)
            }))
            .await;
        });
    }

    pub(crate) async fn close_inactive_device_streams(
        self: &Arc<Self>,
        active_device_ids: &HashSet<&str>,
    ) -> Vec<String> {
        let mut streams = self.streams.lock().await;
        let ids: Vec<String> = streams
            .iter()
            .filter(|(_, s)| !active_device_ids.contains(s.meta.device_id()))
            .map(|(id, _)| id.clone())
            .collect();
        let detached: Vec<(String, ActiveStream)> = ids
            .iter()
            .filter_map(|id| streams.remove(id).map(|s| (id.clone(), s)))
            .collect();
        drop(streams);
        self.spawn_teardown(detached);
        ids
    }

    pub(crate) async fn close_all(self: &Arc<Self>) -> Vec<String> {
        let detached: Vec<(String, ActiveStream)> = std::mem::take(&mut *self.streams.lock().await)
            .into_iter()
            .collect();
        let ids: Vec<String> = detached.iter().map(|(id, _)| id.clone()).collect();
        self.spawn_teardown(detached);
        ids
    }

    async fn handle_client(&self, socket: TcpStream, _addr: SocketAddr) -> Result<()> {
        let _ = socket.set_nodelay(true);
        let mut parsed: Option<(String, String)> = None;

        let ws = accept_hdr_async(
            socket,
            StreamAuthCallback {
                parsed: &mut parsed,
            },
        )
        .await
        .context("WebSocket handshake failed")?;

        let (stream_id, token) = parsed.context("missing auth parameters")?;
        let (player, is_screen, mut stop_rx) = {
            let st = self.streams.lock().await;
            let Some(active) = st.get(&stream_id) else {
                return Ok(());
            };
            if active.token != token {
                return Ok(());
            }
            (
                active.player.clone(),
                active.meta.is_screen(),
                active.stop_tx.subscribe(),
            )
        };

        let (mut sink, mut rx) = ws.split();
        let mut frame_tick = tokio::time::interval(Duration::from_millis(8));
        frame_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut stats_tick = tokio::time::interval(Duration::from_millis(500));
        stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut prev_at = Instant::now();
        let mut prev_decoded = 0u64;
        let mut prev_shown = 0u64;
        let mut prev_bytes = 0u64;
        let mut prev_waiting_kf = false;

        loop {
            if *stop_rx.borrow() {
                break;
            }
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                incoming = rx.next() => match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(_)) => break,
                    _ => {}
                },
                _ = frame_tick.tick() => {
                    if let Some(frame) = player.take_frame()
                        && sink.send(Message::Binary(frame.packet.into())).await.is_err()
                    {
                        break;
                    }
                }
                _ = stats_tick.tick() => {
                    let s = player.stats();
                    let now = Instant::now();
                    let dt = now.duration_since(prev_at).as_secs_f64().max(0.001);
                    let decode_fps = s.decoded_frames.saturating_sub(prev_decoded) as f64 / dt;
                    let display_fps = s.shown_frames.saturating_sub(prev_shown) as f64 / dt;
                    let bitrate_mbps = (s.received_bytes.saturating_sub(prev_bytes) as f64 * 8.0) / (dt * 1_000_000.0);
                    prev_at = now;
                    prev_decoded = s.decoded_frames;
                    prev_shown = s.shown_frames;
                    prev_bytes = s.received_bytes;

                    if is_screen && s.waiting_for_video_keyframe && !prev_waiting_kf
                        && let Some(client) = self.client.lock().await.clone()
                    {
                        let _ = client.request_screen_keyframe(&stream_id).await;
                    }
                    prev_waiting_kf = s.waiting_for_video_keyframe;

                    let pkt = ViewerStatsPacket {
                        width: s.width,
                        height: s.height,
                        decode_fps,
                        display_fps,
                        bitrate_mbps,
                        hw_decoder: s.hw_decoder,
                        queued_frames: s.queued_video_frames,
                        dropped_frames: s.dropped_video_frames,
                        audio_delay_ms: s.audio_output_delay_ms,
                        gain_basis_points: s.gain_basis_points,
                        focus_muted: s.focus_muted,
                        waiting_keyframe: s.waiting_for_video_keyframe,
                        error: s.error,
                        audio_error: s.audio_error,
                        finished: s.finished,
                    };
                    if let Ok(json) = serde_json::to_string(&pkt)
                        && sink.send(Message::Text(json.into())).await.is_err()
                    {
                        break;
                    }
                    if pkt.finished {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}
