//! In-process media coordinator wiring Core `Screen`, `CameraPreview`, and `CallController`
//! streams directly to WFD receive, FFmpeg decode, OS audio/vcam, and GPUI-ready frames.
pub mod call;
pub(crate) mod dual_vcam;
pub mod handoff;
pub mod player;
pub mod wfd;

pub use call::CallAudio;
pub use dual_vcam::{DualVirtualCameraSnapshot, VcamEvent};
pub use handoff::AudioHandoff;
pub use player::{DEFAULT_GAIN_BP, GAIN_MAX_BP};

use self::{
    player::MediaPlayer,
    wfd::{DEFAULT_QUEUE_BYTES, WfdControl, WfdEndpoint, WfdReceiver, byte_queue},
};
use anyhow::{Context as _, Result, ensure};
use hyperclix_core::{CameraCodec, CameraPreview, Screen, ScreenEvent};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::{
    sync::{broadcast, watch},
    task::JoinHandle,
};

pub const DEFAULT_VIRTUAL_CAMERA_NAME: &str = "HyperClix Camera";
pub const MEDIA_AUDIO_RATE: u32 = 48_000;
pub const CALL_AUDIO_RATE: u32 = 16_000;
pub const CALL_AUDIO_FRAME_BYTES: usize = 640; // 20 ms @ 16 kHz, 16-bit mono

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum YuvFormat {
    Nv12,
    Yuv420p,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameFormat {
    Bgra,
    Nv12,
    Yuv420p,
}

#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub format: FrameFormat,
    pub full_range: bool,
    pub pts_seconds: f64,
    pub seq: u64,
    pub data: Arc<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualCameraTarget {
    /// OS-native virtual camera (PipeWire on Linux, Media Foundation on Windows).
    Native { name: String },
    /// Linux V4L2 loopback output device path (for example `/dev/video4`).
    V4l2 { device: PathBuf },
}

#[derive(Clone)]
pub(crate) enum VirtualCameraSink {
    /// Decoder-owned virtual camera (manual V4L2 or single-shot preview).
    #[cfg_attr(
        not(target_os = "linux"),
        expect(dead_code, reason = "constructed only by the Linux V4L2 output path")
    )]
    Owned(VirtualCameraTarget),
    /// Pre-registered OS virtual camera shared with the session's dual-camera host.
    Shared(Arc<Mutex<crate::sys::vcam::VirtualCamera>>),
}

#[derive(Clone)]
pub struct PlaybackOptions {
    pub hw_decode: bool,
    pub audio: bool,
    pub output_format: FrameFormat,
    pub(crate) virtual_camera: Option<VirtualCameraSink>,
}

impl Default for PlaybackOptions {
    fn default() -> Self {
        Self {
            hw_decode: true,
            audio: true,
            output_format: FrameFormat::Bgra,
            virtual_camera: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct MediaStats {
    pub width: u32,
    pub height: u32,
    pub decoded_frames: u64,
    pub shown_frames: u64,
    pub dropped_video_frames: u64,
    pub received_bytes: u64,
    pub hw_decoder: Option<String>,
    pub audio_output_delay_ms: Option<f64>,
    pub gain_basis_points: u32,
    pub focus_muted: bool,
    pub waiting_for_video_keyframe: bool,
    pub has_pending_frame: bool,
    pub finished: bool,
    pub error: Option<String>,
    pub audio_error: Option<String>,
}

enum MediaSource {
    Screen(Screen),
    Camera(Box<CameraPreview>),
}

impl MediaSource {
    async fn close(&self) -> Result<()> {
        match self {
            Self::Screen(screen) => screen.close().await,
            Self::Camera(preview) => preview.close().await,
        }
    }
}

struct MediaSessionInner {
    id: String,
    source: MediaSource,
    options: Mutex<PlaybackOptions>,
    wfd_control: Mutex<Arc<WfdControl>>,
    wfd: Mutex<Option<WfdReceiver>>,
    player: MediaPlayer,
    watcher: Mutex<Option<JoinHandle<()>>>,
    switch_lock: tokio::sync::Mutex<()>,
}

/// Unified live in-process media session for a mirrored desktop/app screen or phone camera.
#[derive(Clone)]
pub struct MediaSession {
    inner: Arc<MediaSessionInner>,
}

impl MediaSession {
    pub async fn open_screen(screen: Screen, options: PlaybackOptions) -> Result<Self> {
        let cfg = screen.config();
        ensure!(cfg.port != 0, "screen has no WFD media port");
        let endpoint = WfdEndpoint {
            local_ip: screen.local_ip(),
            bind_target: screen.bind_target().clone(),
            peer_ip: cfg.phone_ip,
            port: cfg.port,
            camera: None,
        };
        let initial_muted = screen.focus_muted();
        let session = Self::start_pipeline(
            MediaSource::Screen(screen.clone()),
            endpoint,
            "stream.ts",
            options,
            initial_muted,
        )
        .await?;

        let _ = screen.sync_audio_focus().await;
        let mut events = screen.subscribe();
        let watch_player = Arc::clone(session.inner.player.control());
        let watcher = tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(ScreenEvent::AudioFocusChanged(focus)) if focus.channel_type == 0 => {
                        watch_player
                            .focus_muted
                            .store(focus.muted, std::sync::atomic::Ordering::Release);
                    }
                    Ok(ScreenEvent::Closed(_) | ScreenEvent::Error(_))
                    | Err(broadcast::error::RecvError::Closed) => {
                        watch_player.stop();
                        break;
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                }
            }
        });
        *session
            .inner
            .watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(watcher);
        Ok(session)
    }

    pub async fn open_camera(preview: CameraPreview, mut options: PlaybackOptions) -> Result<Self> {
        let feed = preview.feed().clone();
        options.audio = false;
        let hint = match feed.codec {
            CameraCodec::H264 => "camera.h264",
            CameraCodec::H265 => "camera.hevc",
        };
        let endpoint = WfdEndpoint {
            local_ip: feed.local_ip,
            bind_target: feed.bind_target.clone(),
            peer_ip: feed.ip,
            port: feed.port,
            camera: Some(feed),
        };
        let mut cam_closed = preview.subscribe_closed();
        let session = Self::start_pipeline(
            MediaSource::Camera(Box::new(preview)),
            endpoint,
            hint,
            options,
            false,
        )
        .await?;

        let watch_player = Arc::clone(session.inner.player.control());
        let watcher = tokio::spawn(async move {
            let _ = cam_closed.wait_for(|&closed| closed).await;
            watch_player.stop();
        });
        *session
            .inner
            .watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(watcher);
        Ok(session)
    }

    async fn start_pipeline(
        source: MediaSource,
        endpoint: WfdEndpoint,
        hint: &'static str,
        options: PlaybackOptions,
        initial_focus_muted: bool,
    ) -> Result<Self> {
        let wfd_control = WfdControl::new();
        let (writer, reader) = byte_queue(DEFAULT_QUEUE_BYTES);
        let player = MediaPlayer::start(reader, hint, options.clone(), Arc::clone(&wfd_control));
        player.set_focus_muted(initial_focus_muted);
        let fail_control = Arc::clone(player.control());
        let wfd = match WfdReceiver::start(endpoint, Arc::clone(&wfd_control), writer, move |err| {
            fail_control.fail(err);
        })
        .await
        {
            Ok(wfd) => wfd,
            Err(err) => {
                let _ = player.close().await;
                let _ = source.close().await;
                return Err(err);
            }
        };
        Ok(Self {
            inner: Arc::new(MediaSessionInner {
                id: uuid::Uuid::new_v4().to_string(),
                source,
                options: Mutex::new(options),
                wfd_control: Mutex::new(wfd_control),
                wfd: Mutex::new(Some(wfd)),
                player,
                watcher: Mutex::new(None),
                switch_lock: tokio::sync::Mutex::new(()),
            }),
        })
    }

    pub fn has_vcam(&self) -> bool {
        self.inner.player.control().has_vcam()
    }

    pub fn is_shared_vcam(&self) -> bool {
        self.inner.player.control().is_shared_vcam()
    }

    pub fn is_v4l2_vcam(&self) -> bool {
        self.inner.player.control().is_v4l2_vcam()
    }

    pub(crate) fn set_virtual_camera(&self, next: Option<VirtualCameraSink>) {
        self.inner.player.control().set_virtual_camera(next.clone());
        self.inner
            .options
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .virtual_camera = next;
    }

    pub fn attach_viewer(&self) {
        self.inner.player.control().attach_viewer();
    }

    pub fn detach_viewer(&self) -> usize {
        self.inner.player.control().detach_viewer()
    }

    pub fn viewer_count(&self) -> usize {
        self.inner.player.control().viewer_count()
    }

    /// Switch the active phone camera lens over the existing `cameraCommand` channel and
    /// rebind output to `next_sink` while keeping this `MediaSession` alive.
    pub(crate) async fn switch_camera(
        &self,
        next_camera_id: u32,
        next_sink: Option<VirtualCameraSink>,
    ) -> Result<()> {
        let _guard = self.inner.switch_lock.lock().await;
        ensure!(!self.is_closed(), "camera session is closed");
        let preview = self.camera().context("media session is not a camera")?;

        let prev_wfd = self
            .inner
            .wfd
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(wfd) = prev_wfd {
            wfd.close().await;
        }
        self.inner.player.suspend_for_switch().await;

        let feed = preview.switch_camera(next_camera_id).await?;
        if self.is_closed() {
            return Ok(());
        }

        let options = {
            let mut opts = self.inner.options.lock().unwrap_or_else(|e| e.into_inner());
            if next_sink.is_some() {
                opts.virtual_camera = next_sink;
            }
            opts.clone()
        };
        let hint = match feed.codec {
            CameraCodec::H264 => "camera.h264",
            CameraCodec::H265 => "camera.hevc",
        };
        let endpoint = WfdEndpoint {
            local_ip: feed.local_ip,
            bind_target: feed.bind_target.clone(),
            peer_ip: feed.ip,
            port: feed.port,
            camera: Some(feed),
        };
        let wfd_control = WfdControl::new();
        let (writer, reader) = byte_queue(DEFAULT_QUEUE_BYTES);
        self.inner
            .player
            .resume_after_switch(reader, hint, options, Arc::clone(&wfd_control));
        let fail_control = Arc::clone(self.inner.player.control());
        let wfd = match WfdReceiver::start(endpoint, Arc::clone(&wfd_control), writer, move |err| {
            fail_control.fail(err);
        })
        .await
        {
            Ok(wfd) => wfd,
            Err(err) => {
                if !self.is_closed() {
                    self.inner
                        .player
                        .fail_and_close(format!("camera reconnect failed: {err:#}"));
                }
                return Err(err);
            }
        };
        *self
            .inner
            .wfd_control
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = wfd_control;
        *self.inner.wfd.lock().unwrap_or_else(|e| e.into_inner()) = Some(wfd);
        Ok(())
    }

    pub fn id(&self) -> &str {
        &self.inner.id
    }

    pub fn screen(&self) -> Option<&Screen> {
        match &self.inner.source {
            MediaSource::Screen(screen) => Some(screen),
            MediaSource::Camera(_) => None,
        }
    }

    pub fn camera(&self) -> Option<&CameraPreview> {
        match &self.inner.source {
            MediaSource::Camera(preview) => Some(preview),
            MediaSource::Screen(_) => None,
        }
    }

    pub fn take_frame(&self) -> Option<VideoFrame> {
        self.inner.player.take_frame()
    }

    pub fn latest_frame(&self) -> Option<VideoFrame> {
        self.inner.player.latest_frame()
    }

    pub fn subscribe_frames(&self) -> watch::Receiver<u64> {
        self.inner.player.subscribe_frames()
    }

    pub fn subscribe_closed(&self) -> watch::Receiver<bool> {
        self.inner.player.subscribe_closed()
    }

    pub fn is_closed(&self) -> bool {
        self.inner.player.is_closed()
    }

    pub fn stats(&self) -> MediaStats {
        self.inner.player.stats()
    }

    pub fn is_muted(&self) -> bool {
        self.inner.player.is_muted()
    }

    pub fn gain_basis_points(&self) -> u32 {
        self.inner.player.gain_basis_points()
    }

    pub fn set_gain_basis_points(&self, gain: u32) {
        self.inner.player.set_gain_basis_points(gain);
    }

    pub fn toggle_mute(&self) {
        self.inner.player.toggle_mute();
    }

    pub fn is_mirrored(&self) -> bool {
        self.inner.player.is_mirrored()
    }

    pub fn toggle_mirror(&self) -> bool {
        self.inner.player.toggle_mirror()
    }

    pub fn rotation_quarters(&self) -> u8 {
        self.inner.player.rotation_quarters()
    }

    pub fn rotate_cw(&self) -> u8 {
        self.inner.player.rotate_cw()
    }

    pub fn subscribe_audio(&self) -> watch::Receiver<u64> {
        self.inner.player.subscribe_audio()
    }

    pub fn request_keyframe(&self) {
        self.inner
            .wfd_control
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .request_keyframe();
    }

    pub fn stop(&self) {
        if let Some(handle) = self
            .inner
            .watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
        self.inner.player.stop();
        if let Some(wfd) = self
            .inner
            .wfd
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            wfd.stop();
        }
    }

    pub async fn close(&self) -> Result<()> {
        self.stop();
        let _guard = self.inner.switch_lock.lock().await;
        let wfd = self
            .inner
            .wfd
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(wfd) = wfd {
            wfd.close().await;
        }
        let player_res = self.inner.player.close().await;
        let source_res = self.inner.source.close().await;
        player_res?;
        source_res
    }
}
