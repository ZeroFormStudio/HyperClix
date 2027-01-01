//! In-process audio handoff media receiver: RTSP interleaved TS -> PID 4352 decrypt ->
//! FFmpeg AAC decode -> 48 kHz stereo f32 `MediaAudioOut`.
mod decrypt;
mod rtsp;

use self::rtsp::{HandoffRtspParams, run_handoff_rtsp};
use crate::{
    media::{
        MEDIA_AUDIO_RATE,
        player::audio::{FfmpegAudioDecoder, apply_gain_ramp, gain_basis_to_scale},
        wfd::{ByteQueueCloser, ByteQueueReader, DEFAULT_QUEUE_BYTES, byte_queue},
    },
    sys::audio::MediaAudioOut,
};
use anyhow::{Context, Result};
use ffmpeg_next as av;
use hyperclix_core::AudioHandoffRequest;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

const SYNC_WAIT_MIN_US: i64 = 20_000;
const SYNC_WAIT_MAX_US: i64 = 2_000_000;
const SYNC_DROP_LAG_US: i64 = -80_000;
const SYNC_SLEEP_SLICE: Duration = Duration::from_millis(10);

/// Shared monotonic clock-sync and latency state between the RTSP and decoder tasks.
pub(super) struct HandoffSync {
    epoch: Instant,
    clock_synced: AtomicBool,
    clock_offset_us: AtomicI64,
    best_rtt_us: AtomicI64,
    has_time_offset: AtomicBool,
    time_offset_us: AtomicI64,
    audio_delay_us: AtomicU32,
}

impl HandoffSync {
    pub(super) fn new() -> Self {
        Self {
            epoch: Instant::now(),
            clock_synced: AtomicBool::new(false),
            clock_offset_us: AtomicI64::new(0),
            best_rtt_us: AtomicI64::new(i64::MAX),
            has_time_offset: AtomicBool::new(false),
            time_offset_us: AtomicI64::new(0),
            audio_delay_us: AtomicU32::new(0),
        }
    }

    pub(super) fn now_us(&self) -> i64 {
        self.epoch.elapsed().as_micros().min(i64::MAX as u128) as i64
    }

    /// Record a 4-timestamp clock probe sample `(offset_us, rtt_us)`, rejecting high-RTT spikes.
    pub(super) fn record_clock_sample(&self, offset_us: i64, rtt_us: i64) {
        if rtt_us < 0 {
            return;
        }
        let prev_best = self.best_rtt_us.fetch_min(rtt_us, Ordering::AcqRel);
        let best = prev_best.min(rtt_us);
        if !self.clock_synced.swap(true, Ordering::AcqRel) {
            self.clock_offset_us.store(offset_us, Ordering::Release);
            tracing::info!(
                offset_us,
                rtt_us,
                "audio handoff clock synchronized with peer"
            );
            return;
        }
        // Reject samples whose RTT spikes well above the observed baseline.
        if rtt_us > best.saturating_mul(2).saturating_add(5_000) {
            return;
        }
        let prev = self.clock_offset_us.load(Ordering::Acquire);
        let smoothed = prev + (offset_us - prev) / 4;
        self.clock_offset_us.store(smoothed, Ordering::Release);
    }

    pub(super) fn set_time_offset(&self, offset_us: i64) {
        self.time_offset_us.store(offset_us, Ordering::Release);
        self.has_time_offset.store(true, Ordering::Release);
    }

    pub(super) fn set_audio_delay_us(&self, delay_us: u32) {
        self.audio_delay_us.store(delay_us, Ordering::Release);
    }

    pub(super) fn audio_delay_us(&self) -> u32 {
        self.audio_delay_us.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn clock_offset_us(&self) -> Option<i64> {
        self.clock_synced
            .load(Ordering::Acquire)
            .then(|| self.clock_offset_us.load(Ordering::Acquire))
    }

    #[cfg(test)]
    pub(super) fn time_offset_us(&self) -> Option<i64> {
        self.has_time_offset
            .load(Ordering::Acquire)
            .then(|| self.time_offset_us.load(Ordering::Acquire))
    }

    /// Difference (`target_local_us - actual_local_us`) for a decoded frame at `pts_us`.
    /// Positive means ahead of schedule (wait); negative means behind schedule (catch up).
    pub(super) fn playback_lead_us(&self, pts_us: i64) -> Option<i64> {
        if !self.clock_synced.load(Ordering::Acquire)
            || !self.has_time_offset.load(Ordering::Acquire)
        {
            return None;
        }
        let time_offset = self.time_offset_us.load(Ordering::Acquire);
        let clock_offset = self.clock_offset_us.load(Ordering::Acquire);
        let target_local = time_offset
            .saturating_add(pts_us)
            .saturating_sub(clock_offset);
        let actual_local = self
            .now_us()
            .saturating_add(i64::from(self.audio_delay_us.load(Ordering::Acquire)));
        Some(target_local.saturating_sub(actual_local))
    }
}

struct ActivePlayback {
    stop_tx: watch::Sender<bool>,
    stopped: Arc<AtomicBool>,
    queue_closer: ByteQueueCloser,
    rtsp_task: JoinHandle<()>,
    decode_task: JoinHandle<()>,
}

impl Drop for ActivePlayback {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.stop_tx.send(true);
        self.queue_closer.close();
        self.rtsp_task.abort();
        self.decode_task.abort();
    }
}

/// Owns the per-session audio handoff media pipeline driven by `AudioHandoffRequest`.
pub struct AudioHandoff {
    task: Option<JoinHandle<()>>,
}

impl AudioHandoff {
    pub fn start() -> (Self, mpsc::Sender<AudioHandoffRequest>) {
        let (tx, rx) = mpsc::channel(16);
        let task = tokio::spawn(run_manager(rx));
        (Self { task: Some(task) }, tx)
    }

    pub fn stop(&mut self) {
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

impl Drop for AudioHandoff {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn run_manager(mut rx: mpsc::Receiver<AudioHandoffRequest>) {
    let mut active: Option<ActivePlayback> = None;
    let paused = Arc::new(AtomicBool::new(false));
    let gain_bp = Arc::new(AtomicU32::new(8_000));
    let shared_key = Arc::new(Mutex::new(None));

    while let Some(req) = rx.recv().await {
        match req {
            AudioHandoffRequest::Start {
                local_ip,
                bind_target,
                peer_ip,
                rtsp_port,
                stream_key,
                rtsp_auth_key,
                fallback_auth_key,
                volume,
                pcm_tx,
            } => {
                drop(active.take());
                paused.store(false, Ordering::Release);
                gain_bp.store(volume.min(100) * 100, Ordering::Release);
                *shared_key.lock().unwrap_or_else(|e| e.into_inner()) = stream_key;

                let (writer, reader) = byte_queue(DEFAULT_QUEUE_BYTES);
                let queue_closer = reader.closer();
                let (stop_tx, stop_rx) = watch::channel(false);
                let stopped = Arc::new(AtomicBool::new(false));
                let sync = Arc::new(HandoffSync::new());

                let rtsp_params = HandoffRtspParams {
                    local_ip,
                    bind_target,
                    peer_ip,
                    port: rtsp_port,
                    stream_key: Arc::clone(&shared_key),
                    rtsp_auth_key,
                    fallback_auth_key,
                    sync: Arc::clone(&sync),
                };
                let rtsp_stopped = Arc::clone(&stopped);
                let rtsp_task = tokio::spawn(async move {
                    if let Err(err) = run_handoff_rtsp(rtsp_params, writer, stop_rx).await
                        && !rtsp_stopped.load(Ordering::Acquire)
                    {
                        tracing::warn!("audio handoff RTSP ended: {err:#}");
                    }
                });

                let dec_stopped = Arc::clone(&stopped);
                let dec_paused = Arc::clone(&paused);
                let dec_gain = Arc::clone(&gain_bp);
                let decode_task = tokio::task::spawn_blocking(move || {
                    if let Err(err) = run_audio_decoder(
                        reader,
                        dec_stopped.clone(),
                        dec_paused,
                        dec_gain,
                        sync,
                        pcm_tx,
                    ) && !dec_stopped.load(Ordering::Acquire)
                    {
                        tracing::warn!("audio handoff decoder ended: {err:#}");
                    }
                });

                active = Some(ActivePlayback {
                    stop_tx,
                    stopped,
                    queue_closer,
                    rtsp_task,
                    decode_task,
                });
            }
            AudioHandoffRequest::UpdateStreamKey(key) => {
                *shared_key.lock().unwrap_or_else(|e| e.into_inner()) = Some(key);
            }
            AudioHandoffRequest::SetPaused(is_paused) => {
                paused.store(is_paused, Ordering::Release);
            }
            AudioHandoffRequest::SetVolume(percent) => {
                gain_bp.store(percent.min(100) * 100, Ordering::Release);
            }
            AudioHandoffRequest::Stop => {
                drop(active.take());
            }
        }
    }
}

fn run_audio_decoder(
    reader: ByteQueueReader,
    stopped: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    gain_bp: Arc<AtomicU32>,
    sync: Arc<HandoffSync>,
    pcm_tx: mpsc::Sender<u32>,
) -> Result<()> {
    av::init()?;
    let io = av::format::context::StreamIo::from_read(reader)?;
    let mut dict = av::Dictionary::new();
    dict.set("probesize", "65536");
    dict.set("analyzeduration", "300000");
    let cancel = Arc::clone(&stopped);
    let mut input = av::format::input_from_stream_with_interrupt(
        io,
        Some("handoff.ts"),
        Some(dict),
        move || cancel.load(Ordering::Acquire),
    )
    .context("open/probe audio handoff TS stream")?;

    let stream = input
        .streams()
        .best(av::media::Type::Audio)
        .context("audio handoff stream has no audio track")?;
    let audio_index = stream.index();
    let time_base = f64::from(stream.time_base());
    let mut decoder = FfmpegAudioDecoder::open(&stream)?;
    let output = MediaAudioOut::start(MEDIA_AUDIO_RATE)?;
    let mut first_pcm = true;
    let mut current_scale = gain_basis_to_scale(
        gain_bp.load(Ordering::Acquire),
        paused.load(Ordering::Acquire),
    );

    while !stopped.load(Ordering::Acquire) {
        let mut packet = av::Packet::empty();
        let eof = match packet.read(&mut input) {
            Ok(()) => false,
            Err(av::Error::Eof) => true,
            Err(err) => return Err(err).context("demux audio handoff packet"),
        };
        if !eof && packet.stream() != audio_index {
            continue;
        }
        let mut next_pts_us = (!eof)
            .then(|| packet.pts())
            .flatten()
            .filter(|&pts| pts >= 0 && time_base > 0.0)
            .map(|pts| (pts as f64 * time_base * 1_000_000.0).round() as i64);

        decoder.decode_packet((!eof).then_some(&packet), |samples| {
            let frames = samples.len() / 2;
            let frame_dur_us =
                (frames as i64).saturating_mul(1_000_000) / i64::from(MEDIA_AUDIO_RATE);
            let frame_pts_us = next_pts_us;
            if let Some(pts) = frame_pts_us {
                next_pts_us = Some(pts.saturating_add(frame_dur_us));
            }

            let delay_us = (output.delay_ms().max(20.0) * 1000.0) as u32;
            sync.set_audio_delay_us(delay_us);

            if !paused.load(Ordering::Acquire)
                && let Some(pts_us) = frame_pts_us
                && let Some(mut lead_us) = sync.playback_lead_us(pts_us)
            {
                if lead_us < SYNC_DROP_LAG_US {
                    return;
                }
                while lead_us > SYNC_WAIT_MIN_US
                    && lead_us <= SYNC_WAIT_MAX_US
                    && !stopped.load(Ordering::Acquire)
                    && !paused.load(Ordering::Acquire)
                {
                    let wait = Duration::from_micros((lead_us - SYNC_WAIT_MIN_US / 2) as u64)
                        .min(SYNC_SLEEP_SLICE);
                    std::thread::sleep(wait);
                    let updated_delay = (output.delay_ms().max(20.0) * 1000.0) as u32;
                    sync.set_audio_delay_us(updated_delay);
                    lead_us = sync.playback_lead_us(pts_us).unwrap_or(0);
                }
            }

            let target_scale = gain_basis_to_scale(
                gain_bp.load(Ordering::Acquire),
                paused.load(Ordering::Acquire),
            );
            apply_gain_ramp(samples, &mut current_scale, target_scale);
            output.push_pcm(samples);
            let delay_us = (output.delay_ms().max(20.0) * 1000.0) as u32;
            sync.set_audio_delay_us(delay_us);
            if first_pcm {
                first_pcm = false;
                let _ = pcm_tx.try_send(delay_us);
            }
        })?;
        if eof {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_sync_filters_rtt_spikes_and_computes_lead() {
        let sync = HandoffSync::new();
        assert!(sync.playback_lead_us(0).is_none());

        sync.record_clock_sample(10_000, 1_000);
        assert_eq!(sync.clock_offset_us(), Some(10_000));
        // High-RTT spike (> 2*best + 5ms = 7ms) must be ignored.
        sync.record_clock_sample(999_000, 20_000);
        assert_eq!(sync.clock_offset_us(), Some(10_000));
        // Good sample smooths by 1/4 step.
        sync.record_clock_sample(14_000, 1_200);
        assert_eq!(sync.clock_offset_us(), Some(11_000));

        let now = sync.now_us();
        sync.set_audio_delay_us(30_000);
        // Schedule PTS=0 at 500ms in the future in source clock.
        sync.set_time_offset(now + 11_000 + 500_000);
        let lead = sync.playback_lead_us(0).unwrap();
        assert!(
            (440_000..=480_000).contains(&lead),
            "expected ~470ms lead after 30ms buffer delay, got {lead}us"
        );
    }
}
