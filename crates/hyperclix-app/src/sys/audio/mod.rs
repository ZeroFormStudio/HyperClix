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
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::mpsc;

type SharedRing = Arc<Mutex<PlaybackRing>>;

struct PlaybackRing {
    samples: VecDeque<i16>,
    channels: usize,
    prebuffer_samples: usize,
    max_samples: usize,
    primed: bool,
}

impl PlaybackRing {
    fn new(channels: usize, prebuffer_samples: usize, max_samples: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(max_samples),
            channels,
            prebuffer_samples,
            max_samples,
            primed: false,
        }
    }

    fn push(&mut self, incoming: impl ExactSizeIterator<Item = i16>) -> bool {
        let aligned = incoming.len() / self.channels * self.channels;
        let keep = aligned.min(self.max_samples);
        let drop_count = (self.samples.len() + keep).saturating_sub(self.max_samples);
        self.samples.drain(..drop_count);
        self.samples
            .extend(incoming.skip(aligned - keep).take(keep));
        self.primed |= self.samples.len() >= self.prebuffer_samples;
        drop_count != 0 || keep < aligned
    }

    fn drain_into_bytes(&mut self, dst: &mut [u8], max_samples: usize) -> usize {
        let count = (dst.len() / 2).min(max_samples) / self.channels * self.channels;
        let avail = if self.primed {
            self.samples.len().min(count)
        } else {
            0
        };
        for (pair, sample) in dst
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(self.samples.drain(..avail))
        {
            *pair = sample.to_le_bytes();
        }
        if avail < count {
            dst[avail * 2..count * 2].fill(0);
            self.primed = false;
        }
        count * 2
    }
}

/// Stereo S16LE. Prebuffer 40 ms and discard old audio above 160 ms.
pub(crate) struct MediaAudioOut {
    sample_rate: u32,
    ring: SharedRing,
    _stream: DeviceStream,
}

impl MediaAudioOut {
    pub(crate) fn start(sample_rate: u32) -> Result<Self> {
        let samples = (sample_rate / 50).max(1) as usize * 2;
        let ring = Arc::new(Mutex::new(PlaybackRing::new(2, samples * 2, samples * 8)));
        let stream = DeviceStream::media(sample_rate, ring.clone())?;
        Ok(Self {
            sample_rate,
            ring,
            _stream: stream,
        })
    }

    pub(crate) fn push_pcm(&self, samples: &[i16]) -> bool {
        self.ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(samples.iter().copied())
    }

    pub(crate) fn delay_ms(&self) -> f64 {
        let samples = self
            .ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .samples
            .len();
        (samples / 2) as f64 * 1000.0 / f64::from(self.sample_rate)
    }
}

/// Mono S16LE speech plays immediately, with at most eight queued frames.
pub(crate) struct CallAudioOut {
    ring: SharedRing,
    _stream: DeviceStream,
}

impl CallAudioOut {
    pub(crate) async fn start(sample_rate: u32, frame_bytes: usize) -> Result<Self> {
        let ring = Arc::new(Mutex::new(PlaybackRing::new(1, 0, frame_bytes / 2 * 8)));
        let stream = DeviceStream::speaker(sample_rate, frame_bytes, ring.clone()).await?;
        Ok(Self {
            ring,
            _stream: stream,
        })
    }

    pub(crate) fn push_pcm(&self, pcm: &[u8]) {
        let samples = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes);
        self.ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(samples);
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
        let mut ring = PlaybackRing::new(2, 6, 6);
        assert!(!ring.push([100, -100, 200, -200].into_iter()));
        let mut out = [0xAAu8; 8];
        assert_eq!(ring.drain_into_bytes(&mut out, 4), 8);
        assert_eq!(out, [0; 8]);
        assert!(!ring.push([300, -300].into_iter()));
        assert_eq!(ring.drain_into_bytes(&mut out, 4), 8);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 100);
        assert_eq!(i16::from_le_bytes([out[2], out[3]]), -100);
        assert!(ring.push([1, 2, 3, 4, 5, 6].into_iter()));
        assert!(ring.push([7, 8, 9, 10].into_iter()));
        assert_eq!(ring.samples, [5, 6, 7, 8, 9, 10]);
    }

    #[test]
    fn speech_preserves_odd_sample_counts_and_silences_underruns() {
        let mut ring = PlaybackRing::new(1, 0, 3);
        assert!(ring.push([0, 1, 2, -1].into_iter()));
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
