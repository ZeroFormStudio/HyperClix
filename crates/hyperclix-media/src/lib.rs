//! Direct libav demux/decode, Linux playback, and daemon WFD RTSP/RTP bridge.
pub type Result<T> = anyhow::Result<T>;

#[cfg(feature = "decode")]
use std::collections::VecDeque;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
#[cfg(feature = "decode")]
use std::sync::{Mutex, atomic::AtomicU32};
use tokio::sync::Notify;
#[cfg(feature = "decode")]
use tokio::task::JoinHandle;

#[cfg(feature = "decode")]
mod audio;
#[cfg(feature = "decode")]
mod audio_queue;
pub mod call_audio;
mod camera_ts;
#[cfg(feature = "decode")]
mod decode;
pub mod net;
#[cfg(feature = "decode")]
mod pipewire;
#[cfg(feature = "decode")]
mod player;
mod rtsp;
mod wfd;
mod wfd_bridge;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum VideoPixelFormat {
    /// Two tightly packed planes: Y (`W * H`) followed by interleaved UV (`W * (H / 2)`).
    Nv12 = 1,
    /// Three tightly packed planes: Y (`W * H`), U (`(W / 2) * (H / 2)`), V (`(W / 2) * (H / 2)`).
    Yuv420p = 2,
}

/// Byte length of the binary WebSocket frame header preceding packed planar pixel data:
/// `[width: u32 LE][height: u32 LE][format: u8][flags: u8][pad: u16][pts: f64 LE]`.
#[cfg(feature = "decode")]
pub(crate) const VIDEO_PACKET_HEADER_LEN: usize = 20;

#[cfg(feature = "decode")]
pub struct VideoFrame {
    /// Ready-to-send binary frame packet: `VIDEO_PACKET_HEADER_LEN`-byte header + tightly packed planes.
    pub packet: Vec<u8>,
    #[cfg(test)]
    pub(crate) pts_seconds: f64,
}

#[derive(Clone, Debug, Default)]
pub struct MediaStats {
    pub hw_decoder: Option<String>,
    pub decoded_frames: u64,
    pub waiting_for_video_keyframe: bool,
    pub audio_error: Option<String>,
    pub gain_basis_points: u32,
    pub focus_muted: bool,
    pub shown_frames: u64,
    pub dropped_video_frames: u64,
    pub queued_video_frames: usize,
    pub audio_output_delay_ms: Option<f64>,
    pub received_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub error: Option<String>,
    pub finished: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum CameraCodec {
    H264,
    H265,
}

#[derive(Clone, Copy, Debug)]
pub struct CameraFeed {
    pub ip: std::net::Ipv4Addr,
    pub port: u16,
    pub key: [u8; 16],
    pub codec: CameraCodec,
    pub width: u32,
    pub height: u32,
}

pub const DEFAULT_VIRTUAL_CAMERA_NAME: &str = "HyperClix Camera";

#[derive(Clone, Debug)]
pub struct PlaybackOptions {
    pub audio: bool,
    pub audio_device: String,
    pub prefer_pulse: bool,
    pub virtual_camera: Option<String>,
    pub hw_decode: bool,
}

impl Default for PlaybackOptions {
    fn default() -> Self {
        Self {
            audio: true,
            audio_device: "auto".into(),
            prefer_pulse: false,
            virtual_camera: None,
            hw_decode: true,
        }
    }
}

/// Lifecycle & IDR keyframe control for the daemon-side `WfdBridge`.
pub(crate) struct BridgeControl {
    pub(crate) stopped: AtomicBool,
    pub(crate) wake: Notify,
    pub(crate) keyframe_requested: AtomicBool,
    pub(crate) keyframe_wake: Notify,
}

impl BridgeControl {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            stopped: AtomicBool::new(false),
            wake: Notify::new(),
            keyframe_requested: AtomicBool::new(false),
            keyframe_wake: Notify::new(),
        })
    }

    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.wake.notify_waiters();
    }

    pub(crate) async fn wait_stopped(&self) {
        loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    pub(crate) fn request_keyframe(&self) {
        self.keyframe_requested.store(true, Ordering::Release);
        self.keyframe_wake.notify_one();
    }
}

#[cfg(feature = "decode")]
struct PlayerShared {
    frames: VecDeque<VideoFrame>,
    stats: MediaStats,
}

/// Playback state & statistics shared between the UI `MediaPlayer` and its decode/audio threads.
#[cfg(feature = "decode")]
pub(crate) struct PlayerControl {
    stopped: AtomicBool,
    focus_muted: AtomicBool,
    gain_basis_points: AtomicU32,
    recovering_video: AtomicBool,
    shared: Mutex<PlayerShared>,
}

#[cfg(feature = "decode")]
impl PlayerControl {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            stopped: AtomicBool::new(false),
            focus_muted: AtomicBool::new(false),
            gain_basis_points: AtomicU32::new(0),
            recovering_video: AtomicBool::new(false),
            shared: Mutex::new(PlayerShared {
                frames: VecDeque::new(),
                stats: MediaStats::default(),
            }),
        })
    }

    fn fail(&self, error: impl std::fmt::Display) {
        self.shared.lock().unwrap().stats.error = Some(error.to_string());
        self.stopped.store(true, Ordering::Release);
    }

    fn audio_failed(&self, error: impl std::fmt::Display) {
        self.shared
            .lock()
            .unwrap()
            .stats
            .audio_error
            .get_or_insert_with(|| error.to_string());
    }

    fn recover_video(&self, reason: &str) {
        if !self.recovering_video.swap(true, Ordering::AcqRel) {
            self.shared.lock().unwrap().stats.waiting_for_video_keyframe = true;
            tracing::info!("[media={self:p}] waiting for video keyframe: {reason}");
        }
    }
}

#[cfg(feature = "decode")]
pub use decode::probe_vaapi;
pub use wfd_bridge::WfdBridge;

#[cfg(feature = "decode")]
pub struct MediaPlayer {
    pub(crate) control: Arc<PlayerControl>,
    decoder: Mutex<Option<JoinHandle<()>>>,
}
