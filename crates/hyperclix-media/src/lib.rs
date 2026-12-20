//! Direct libav demux/decode, Linux playback, and daemon WFD RTSP/RTP bridge.
pub type Result<T> = anyhow::Result<T>;

#[cfg(feature = "decode")]
use std::collections::VecDeque;
#[cfg(feature = "decode")]
use std::sync::atomic::AtomicU32;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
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
pub const VIDEO_PACKET_HEADER_LEN: usize = 20;

pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub format: VideoPixelFormat,
    pub full_range: bool,
    /// Ready-to-send binary frame packet: `VIDEO_PACKET_HEADER_LEN`-byte header + tightly packed planes.
    pub packet: Vec<u8>,
    pub pts_seconds: f64,
    pub decoded_at: Instant,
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
    pub virtual_camera: Option<String>,
    pub hw_decode: bool,
}

impl Default for PlaybackOptions {
    fn default() -> Self {
        Self {
            audio: true,
            audio_device: "auto".into(),
            virtual_camera: None,
            hw_decode: true,
        }
    }
}

struct Shared {
    #[cfg(feature = "decode")]
    frames: VecDeque<VideoFrame>,
    stats: MediaStats,
}

pub(crate) struct Control {
    stopped: AtomicBool,
    #[cfg(feature = "decode")]
    focus_muted: AtomicBool,
    #[cfg(feature = "decode")]
    gain_basis_points: AtomicU32,
    wake: Notify,
    keyframe_requested: AtomicBool,
    keyframe_wake: Notify,
    #[cfg(feature = "decode")]
    recovering_video: AtomicBool,
    shared: Mutex<Shared>,
}

impl Control {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            stopped: AtomicBool::new(false),
            #[cfg(feature = "decode")]
            focus_muted: AtomicBool::new(false),
            #[cfg(feature = "decode")]
            gain_basis_points: AtomicU32::new(0),
            wake: Notify::new(),
            keyframe_requested: AtomicBool::new(false),
            keyframe_wake: Notify::new(),
            #[cfg(feature = "decode")]
            recovering_video: AtomicBool::new(false),
            shared: Mutex::new(Shared {
                #[cfg(feature = "decode")]
                frames: VecDeque::new(),
                stats: MediaStats::default(),
            }),
        })
    }

    fn fail(&self, error: impl std::fmt::Display) {
        self.shared.lock().unwrap().stats.error = Some(error.to_string());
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

    #[cfg(feature = "decode")]
    fn audio_failed(&self, error: impl std::fmt::Display) {
        self.shared
            .lock()
            .unwrap()
            .stats
            .audio_error
            .get_or_insert_with(|| error.to_string());
    }

    fn request_keyframe(&self) {
        self.keyframe_requested.store(true, Ordering::Release);
        self.keyframe_wake.notify_one();
    }

    #[cfg(feature = "decode")]
    fn recover_video(&self, reason: &str) {
        if !self.recovering_video.swap(true, Ordering::AcqRel) {
            self.shared.lock().unwrap().stats.waiting_for_video_keyframe = true;
            tracing::info!("[media={self:p}] waiting for video keyframe: {reason}");
            self.request_keyframe();
        }
    }
}

#[cfg(feature = "decode")]
pub use decode::probe_vaapi;
pub use wfd_bridge::WfdBridge;

#[cfg(feature = "decode")]
pub struct MediaPlayer {
    pub(crate) control: Arc<Control>,
    decoder: Mutex<Option<JoinHandle<()>>>,
}
