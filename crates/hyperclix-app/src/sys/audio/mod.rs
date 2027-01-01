//! PCM buffering shared by the platform audio threads.
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod device;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod device;

use anyhow::Result;
use device::DeviceStream;
use std::{
    collections::VecDeque,
    io::Read,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::mpsc;

type SharedRing = Arc<Mutex<PlaybackRing>>;

const MEDIA_FRAME_BYTES: usize = size_of::<[f32; 2]>();

/// Queue device-ready bytes. All capacity limits and transfers use whole audio frames.
struct PlaybackRing {
    bytes: VecDeque<u8>,
    frame_bytes: usize,
    prebuffer_bytes: usize,
    max_bytes: usize,
    primed: bool,
}

impl PlaybackRing {
    fn new(frame_bytes: usize, prebuffer_frames: usize, max_frames: usize) -> Self {
        let max_bytes = max_frames * frame_bytes;
        Self {
            bytes: VecDeque::with_capacity(max_bytes),
            frame_bytes,
            prebuffer_bytes: prebuffer_frames * frame_bytes,
            max_bytes,
            primed: false,
        }
    }

    fn push(&mut self, incoming: &[u8]) -> bool {
        let aligned = incoming.len() / self.frame_bytes * self.frame_bytes;
        let keep = aligned.min(self.max_bytes);
        let drop_count = (self.bytes.len() + keep).saturating_sub(self.max_bytes);
        self.bytes.drain(..drop_count);
        self.bytes.extend(&incoming[aligned - keep..aligned]);
        self.primed |= self.bytes.len() >= self.prebuffer_bytes;
        drop_count != 0 || keep < aligned
    }

    fn drain_into_bytes(&mut self, dst: &mut [u8], max_frames: usize) -> usize {
        let count = (dst.len() / self.frame_bytes).min(max_frames) * self.frame_bytes;
        let avail = if self.primed {
            self.bytes.len().min(count)
        } else {
            0
        };
        self.bytes.read_exact(&mut dst[..avail]).unwrap();
        if avail < count {
            dst[avail..count].fill(0);
            self.primed = false;
        }
        count
    }
}

/// Stereo f32. Prebuffer 40 ms and discard old audio above 160 ms.
pub(crate) struct MediaAudioOut {
    sample_rate: u32,
    ring: SharedRing,
    _stream: DeviceStream,
}

impl MediaAudioOut {
    pub(crate) fn start(sample_rate: u32) -> Result<Self> {
        let frames = (sample_rate / 50).max(1) as usize;
        let ring = Arc::new(Mutex::new(PlaybackRing::new(
            MEDIA_FRAME_BYTES,
            frames * 2,
            frames * 8,
        )));
        let stream = DeviceStream::media(sample_rate, ring.clone())?;
        Ok(Self {
            sample_rate,
            ring,
            _stream: stream,
        })
    }

    pub(crate) fn push_pcm(&self, samples: &[f32]) -> bool {
        self.ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(bytemuck::cast_slice(samples))
    }

    pub(crate) fn delay_ms(&self) -> f64 {
        let bytes = self
            .ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bytes
            .len();
        (bytes / MEDIA_FRAME_BYTES) as f64 * 1000.0 / f64::from(self.sample_rate)
    }
}

/// Mono S16LE speech plays immediately, with at most eight queued frames.
pub(crate) struct CallAudioOut {
    ring: SharedRing,
    _stream: DeviceStream,
}

impl CallAudioOut {
    pub(crate) async fn start(sample_rate: u32, frame_bytes: usize) -> Result<Self> {
        let ring = Arc::new(Mutex::new(PlaybackRing::new(2, 0, frame_bytes / 2 * 8)));
        let stream = DeviceStream::speaker(sample_rate, frame_bytes, ring.clone()).await?;
        Ok(Self {
            ring,
            _stream: stream,
        })
    }

    pub(crate) fn push_pcm(&self, pcm: &[u8]) {
        self.ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(pcm);
    }
}

struct MicFrames {
    frame_bytes: usize,
    pending: Vec<u8>,
    muted: Arc<AtomicBool>,
    tx: mpsc::Sender<Vec<u8>>,
}

impl MicFrames {
    fn push(&mut self, mut pcm: &[u8]) {
        while !pcm.is_empty() {
            let n = pcm.len().min(self.frame_bytes - self.pending.len());
            if self.muted.load(Ordering::Acquire) {
                self.pending.resize(self.pending.len() + n, 0);
            } else {
                self.pending.extend_from_slice(&pcm[..n]);
            }
            pcm = &pcm[n..];
            if self.pending.len() == self.frame_bytes {
                let mut frame =
                    std::mem::replace(&mut self.pending, Vec::with_capacity(self.frame_bytes));
                if self.muted.load(Ordering::Acquire) {
                    frame.fill(0);
                }
                let _ = self.tx.try_send(frame);
            }
        }
    }
}

pub(crate) struct CallAudioIn {
    _stream: DeviceStream,
}

impl CallAudioIn {
    pub(crate) async fn start(
        sample_rate: u32,
        frame_bytes: usize,
        muted: Arc<AtomicBool>,
    ) -> Result<(Self, mpsc::Receiver<Vec<u8>>)> {
        anyhow::ensure!(
            frame_bytes > 0 && frame_bytes.is_multiple_of(2),
            "invalid microphone frame size"
        );
        let (tx, rx) = mpsc::channel(32);
        let frames = MicFrames {
            frame_bytes,
            pending: Vec::with_capacity(frame_bytes),
            muted,
            tx,
        };
        let stream = DeviceStream::microphone(sample_rate, frames).await?;
        Ok((Self { _stream: stream }, rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_ring_prebuffers_and_preserves_stereo_alignment_on_overflow() {
        let mut ring = PlaybackRing::new(MEDIA_FRAME_BYTES, 3, 3);
        let first = [0.000_001f32, -0.1, 0.2, -0.2];
        assert!(!ring.push(bytemuck::cast_slice(&first)));
        let mut out = [0xaa; 2 * MEDIA_FRAME_BYTES];
        assert_eq!(ring.drain_into_bytes(&mut out, 2), out.len());
        assert_eq!(out, [0; 2 * MEDIA_FRAME_BYTES]);
        assert!(!ring.push(bytemuck::cast_slice(&[0.3f32, -0.3])));
        assert_eq!(ring.drain_into_bytes(&mut out, 2), out.len());
        assert_eq!(&out, bytemuck::bytes_of(&first));
        let full = [1.0f32, 2., 3., 4., 5., 6.];
        assert!(ring.push(bytemuck::cast_slice(&full)));
        assert!(ring.push(bytemuck::cast_slice(&first)));
        ring.drain_into_bytes(&mut out, 2);
        assert_eq!(&out, bytemuck::bytes_of(&[5.0f32, 6., first[0], first[1]]));
    }

    #[test]
    fn speech_preserves_odd_sample_counts_and_silences_underruns() {
        let mut ring = PlaybackRing::new(2, 0, 3);
        assert!(ring.push(&[0, 0, 1, 0, 2, 0, 255, 255]));
        let mut out = [0xaa; 8];
        ring.drain_into_bytes(&mut out, 4);
        assert_eq!(out, [1, 0, 2, 0, 255, 255, 0, 0]);
    }

    #[test]
    fn capture_splits_packets_and_mutes_partial_frames() {
        let (tx, mut rx) = mpsc::channel(3);
        let muted = Arc::new(AtomicBool::new(false));
        let mut frames = MicFrames {
            frame_bytes: 4,
            pending: Vec::new(),
            muted: muted.clone(),
            tx,
        };
        frames.push(&[1, 2, 3, 4, 5, 6]);
        muted.store(true, Ordering::Release);
        frames.push(&[7, 8, 9, 10]);
        muted.store(false, Ordering::Release);
        frames.push(&[11, 12]);
        assert_eq!(rx.try_recv().unwrap(), [1, 2, 3, 4]);
        assert_eq!(rx.try_recv().unwrap(), [0; 4]);
        assert_eq!(rx.try_recv().unwrap(), [0, 0, 11, 12]);
    }
}
