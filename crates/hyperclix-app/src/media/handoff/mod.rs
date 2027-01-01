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
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};

struct ActivePlayback {
    stop_tx: watch::Sender<bool>,
    stopped: Arc<AtomicBool>,
    queue_closer: ByteQueueCloser,
    rtsp_task: JoinHandle<()>,
    decode_task: JoinHandle<()>,
}

impl ActivePlayback {
    fn stop(self) {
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
                first_pcm_tx,
            } => {
                if let Some(prev) = active.take() {
                    prev.stop();
                }
                paused.store(false, Ordering::Release);
                gain_bp.store(volume.min(100) * 100, Ordering::Release);
                *shared_key.lock().unwrap_or_else(|e| e.into_inner()) = stream_key;

                let (writer, reader) = byte_queue(DEFAULT_QUEUE_BYTES);
                let queue_closer = reader.closer();
                let (stop_tx, stop_rx) = watch::channel(false);
                let stopped = Arc::new(AtomicBool::new(false));

                let rtsp_params = HandoffRtspParams {
                    local_ip,
                    bind_target,
                    peer_ip,
                    port: rtsp_port,
                    stream_key: Arc::clone(&shared_key),
                    rtsp_auth_key,
                    fallback_auth_key,
                };
                let rtsp_stopped = Arc::clone(&stopped);
                let rtsp_closer = queue_closer.clone();
                let rtsp_task = tokio::spawn(async move {
                    if let Err(err) = run_handoff_rtsp(rtsp_params, writer, stop_rx).await
                        && !rtsp_stopped.load(Ordering::Acquire)
                    {
                        tracing::warn!("audio handoff RTSP ended: {err:#}");
                    }
                    rtsp_closer.close();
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
                        first_pcm_tx,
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
                if let Some(prev) = active.take() {
                    prev.stop();
                }
            }
        }
    }

    if let Some(prev) = active.take() {
        prev.stop();
    }
}

fn run_audio_decoder(
    reader: ByteQueueReader,
    stopped: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    gain_bp: Arc<AtomicU32>,
    first_pcm_tx: oneshot::Sender<u32>,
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
    let mut decoder = FfmpegAudioDecoder::open(&stream)?;
    let output = MediaAudioOut::start(MEDIA_AUDIO_RATE)?;
    let mut first_pcm_tx = Some(first_pcm_tx);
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
        decoder.decode_packet((!eof).then_some(&packet), |samples| {
            let target_scale = gain_basis_to_scale(
                gain_bp.load(Ordering::Acquire),
                paused.load(Ordering::Acquire),
            );
            apply_gain_ramp(samples, &mut current_scale, target_scale);
            output.push_pcm(samples);
            if let Some(tx) = first_pcm_tx.take() {
                let buffer_us = (output.delay_ms().max(20.0) * 1000.0) as u32;
                let _ = tx.send(buffer_us);
            }
        })?;
        if eof {
            break;
        }
    }
    Ok(())
}
