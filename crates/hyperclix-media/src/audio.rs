//! Audio decode/resample, ALSA output and per-stream gain/focus.
use super::{PlayerControl, audio_queue, decode::send_decoder_packet};
use crate::Result;
use anyhow::{Context, ensure};
use ffmpeg_next as av;
use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

pub(super) const AUDIO_RATE: u32 = 48000;
const GAIN_RAMP_FRAMES: usize = 64;

pub(super) struct AudioDecoder {
    decoder: av::codec::decoder::Audio,
    frame: av::frame::Audio,
    resampler: Option<(
        (av::format::Sample, av::ChannelLayout, u32),
        av::software::resampling::Context,
    )>,
    base: f64,
    output: audio_queue::Sender,
    control: Arc<PlayerControl>,
    last_packet_pts: Option<f64>,
    first_frame_logged: bool,
    dropped_audio_logged: bool,
}

impl AudioDecoder {
    pub(super) fn new(
        parameters: av::codec::Parameters,
        base: f64,
        output: audio_queue::Sender,
        control: Arc<PlayerControl>,
    ) -> Result<Self> {
        let decoder = av::codec::context::Context::from_parameters(parameters)?
            .decoder()
            .audio()?;
        tracing::info!(
            "[media={:p}] audio_decoder={:p}",
            Arc::as_ptr(&control),
            unsafe { decoder.as_ptr() }
        );
        Ok(Self {
            decoder,
            frame: av::frame::Audio::empty(),
            resampler: None,
            base,
            output,
            control,
            last_packet_pts: None,
            first_frame_logged: false,
            dropped_audio_logged: false,
        })
    }

    pub(super) fn decode_packet(&mut self, packet: Option<&av::Packet>) -> Result<()> {
        if let Some(pts) = packet
            .and_then(av::Packet::pts)
            .map(|p| p as f64 * self.base)
            && let Some(previous) = self.last_packet_pts.replace(pts)
            && (pts - previous).abs() > 1.0
        {
            tracing::debug!(
                "[media={:p}] audio source PTS jump: {previous:.6}s -> {pts:.6}s",
                Arc::as_ptr(&self.control)
            );
        }
        loop {
            let accepted = match send_decoder_packet(&mut self.decoder, packet) {
                Ok(accepted) => accepted,
                Err(av::Error::InvalidData) if packet.is_some() => {
                    tracing::debug!(
                        "[media={:p}] discarded invalid compressed audio during send_packet",
                        Arc::as_ptr(&self.control)
                    );
                    true
                }
                Err(error) => return Err(error.into()),
            };
            let mut received = 0;
            loop {
                match self.decoder.receive_frame(&mut self.frame) {
                    Ok(()) => received += 1,
                    Err(av::Error::Eof) => break,
                    Err(av::Error::Other { errno }) if errno == libc::EAGAIN => break,
                    Err(av::Error::InvalidData) => {
                        tracing::debug!(
                            "[media={:p}] discarded invalid compressed audio during receive_frame",
                            Arc::as_ptr(&self.control)
                        );
                        received += 1;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
                let channel_layout = if self.frame.channel_layout().is_empty() {
                    av::ChannelLayout::default(i32::from(self.frame.channels()).max(1))
                } else {
                    self.frame.channel_layout()
                };
                let input_rate = self.frame.rate().max(1);
                let input_spec = (self.frame.format(), channel_layout, input_rate);
                if !self.first_frame_logged {
                    self.first_frame_logged = true;
                    tracing::info!(
                        "[media={:p}] first decoded audio: fmt={:?} ch={} layout={:?} rate={} samples={}",
                        Arc::as_ptr(&self.control),
                        input_spec.0,
                        self.frame.channels(),
                        input_spec.1,
                        input_spec.2,
                        self.frame.samples()
                    );
                }
                if self
                    .resampler
                    .as_ref()
                    .is_none_or(|(spec, _)| *spec != input_spec)
                {
                    self.resampler = Some((
                        input_spec,
                        av::software::resampling::Context::get(
                            input_spec.0,
                            input_spec.1,
                            input_spec.2,
                            av::format::Sample::F32(av::format::sample::Type::Packed),
                            av::ChannelLayout::STEREO,
                            AUDIO_RATE,
                        )?,
                    ));
                }
                let out_capacity = ((self.frame.samples() as u64)
                    .saturating_mul(u64::from(AUDIO_RATE))
                    .div_ceil(u64::from(input_rate)) as usize)
                    .saturating_add(64);
                let mut pcm = av::frame::Audio::new(
                    av::format::Sample::F32(av::format::sample::Type::Packed),
                    out_capacity,
                    av::ChannelLayout::STEREO,
                );
                self.resampler
                    .as_mut()
                    .unwrap()
                    .1
                    .run(&self.frame, &mut pcm)?;
                let raw = pcm.data(0);
                let byte_len = pcm.samples().saturating_mul(8).min(raw.len());
                let samples: Vec<f32> = raw[..byte_len]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| f32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
                    .collect();
                if samples.is_empty() {
                    continue;
                }
                let discarded = self
                    .output
                    .send(AudioChunk { samples })
                    .context("audio output stopped")?;
                if discarded && !self.dropped_audio_logged {
                    self.dropped_audio_logged = true;
                    tracing::info!(
                        "[media={:p}] live audio queue full: discarding oldest PCM to keep playback current",
                        Arc::as_ptr(&self.control)
                    );
                }
            }
            if accepted {
                return Ok(());
            }
            ensure!(received > 0, "Audio decoder returned EAGAIN without output");
        }
    }
}

pub(super) enum AudioTrack {
    Ffmpeg(AudioDecoder),
    RawPcm(RawPcmDecoder),
}

impl AudioTrack {
    pub(super) fn decode_packet(&mut self, packet: Option<&av::Packet>) -> Result<()> {
        match self {
            Self::Ffmpeg(d) => d.decode_packet(packet),
            Self::RawPcm(d) => d.decode_packet(packet),
        }
    }
}

const PCM_SYNC: u8 = 0xFF;
const PCM_FLAG_FORMAT: u8 = 0x01;
const PCM_FLAG_FRAME: u8 = 0x02;
const PCM_FLAG_EXTRA: u8 = 0x04;
const RAW_PCM_CHUNK_SAMPLES: usize = 960 * 2; // 20 ms @ 48 kHz stereo

pub(super) struct RawPcmDecoder {
    output: audio_queue::Sender,
    control: Arc<PlayerControl>,
    pending: Vec<u8>,
    accum: Vec<f32>,
    format: Option<RawPcmFormat>,
    first_frame_logged: bool,
    dropped_audio_logged: bool,
}

impl RawPcmDecoder {
    pub(super) fn new(output: audio_queue::Sender, control: Arc<PlayerControl>) -> Self {
        tracing::info!(
            "[media={:p}] raw_pcm_decoder initialized (MPEG-TS stream_type=0x83)",
            Arc::as_ptr(&control)
        );
        Self {
            output,
            control,
            pending: Vec::new(),
            accum: Vec::with_capacity(RAW_PCM_CHUNK_SAMPLES + 1024),
            format: None,
            first_frame_logged: false,
            dropped_audio_logged: false,
        }
    }

    fn decode_packet(&mut self, packet: Option<&av::Packet>) -> Result<()> {
        let Some(pkt) = packet else {
            if !self.accum.is_empty() {
                let samples = std::mem::take(&mut self.accum);
                let _ = self.output.send(AudioChunk { samples });
            }
            return Ok(());
        };
        if let Some(data) = pkt.data() {
            if self.pending.len() + data.len() > 64 * 1024 {
                self.pending.clear();
            }
            self.pending.extend_from_slice(data);
        }
        while !self.pending.is_empty() {
            if self.pending[0] != PCM_SYNC {
                if let Some(pos) = self.pending.iter().position(|&b| b == PCM_SYNC) {
                    self.pending.drain(..pos);
                } else {
                    self.pending.clear();
                }
                continue;
            }
            match parse_raw_pcm_unit(&self.pending) {
                Ok(Some(ParsedPcmUnit {
                    format,
                    pcm,
                    consumed,
                })) => {
                    if let Some(f) = format {
                        self.format = Some(f);
                    }
                    let active_fmt = self.format;
                    let pcm_owned = pcm.to_vec();
                    self.pending.drain(..consumed);
                    let Some(RawPcmFormat {
                        channels,
                        bits,
                        rate,
                    }) = active_fmt
                    else {
                        continue;
                    };
                    if bits != 16 || (channels != 1 && channels != 2) || rate != AUDIO_RATE {
                        anyhow::bail!(
                            "unsupported raw LPCM format: ch={channels} bits={bits} rate={rate}"
                        );
                    }
                    if !self.first_frame_logged {
                        self.first_frame_logged = true;
                        tracing::info!(
                            "[media={:p}] first decoded raw LPCM audio: ch={channels} bits={bits} rate={rate} bytes={}",
                            Arc::as_ptr(&self.control),
                            pcm_owned.len()
                        );
                    }
                    if channels == 2 {
                        for chunk in pcm_owned.as_chunks::<2>().0 {
                            let s = f32::from(i16::from_le_bytes(*chunk)) / 32768.0;
                            self.accum.push(s);
                        }
                    } else {
                        for chunk in pcm_owned.as_chunks::<2>().0 {
                            let s = f32::from(i16::from_le_bytes(*chunk)) / 32768.0;
                            self.accum.push(s);
                            self.accum.push(s);
                        }
                    }
                    while self.accum.len() >= RAW_PCM_CHUNK_SAMPLES {
                        let tail = self.accum.split_off(RAW_PCM_CHUNK_SAMPLES);
                        let samples = std::mem::replace(&mut self.accum, tail);
                        if self.output.send(AudioChunk { samples })? && !self.dropped_audio_logged {
                            self.dropped_audio_logged = true;
                            tracing::info!(
                                "[media={:p}] live audio queue full: discarding oldest PCM to keep playback current",
                                Arc::as_ptr(&self.control)
                            );
                        }
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    self.pending.drain(..1);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RawPcmFormat {
    channels: u8,
    bits: u8,
    rate: u32,
}

struct ParsedPcmUnit<'a> {
    format: Option<RawPcmFormat>,
    pcm: &'a [u8],
    consumed: usize,
}

fn parse_raw_pcm_unit(buf: &[u8]) -> Result<Option<ParsedPcmUnit<'_>>> {
    if buf.len() < 18 || buf[0] != PCM_SYNC {
        return Ok(None);
    }
    let flags = buf[1];
    let mut off = 2usize;
    let mut format = None;
    if flags & PCM_FLAG_FORMAT != 0 {
        if buf.len() < off + 14 {
            return Ok(None);
        }
        let fmt_len = u32::from_be_bytes(buf[off..off + 4].try_into()?) as usize;
        ensure!(fmt_len >= 14, "invalid PCM format header length {fmt_len}");
        let channels = buf[off + 4];
        let bits = buf[off + 5];
        let rate = u32::from_be_bytes(buf[off + 6..off + 10].try_into()?);
        format = Some(RawPcmFormat {
            channels,
            bits,
            rate,
        });
        off += fmt_len;
    }
    ensure!(flags & PCM_FLAG_FRAME != 0, "PCM unit missing frame header");
    if buf.len() < off + 16 {
        return Ok(None);
    }
    let frame_len = u32::from_be_bytes(buf[off..off + 4].try_into()?) as usize;
    ensure!(
        frame_len >= 16,
        "invalid PCM frame header length {frame_len}"
    );
    let data_len = u32::from_be_bytes(buf[off + 4..off + 8].try_into()?) as usize;
    off += frame_len;
    if flags & PCM_FLAG_EXTRA != 0 {
        if buf.len() < off + 4 {
            return Ok(None);
        }
        let extra_len = u32::from_be_bytes(buf[off..off + 4].try_into()?) as usize;
        ensure!(
            extra_len >= 4,
            "invalid PCM extra header length {extra_len}"
        );
        off += extra_len;
    }
    if buf.len() < off + data_len {
        return Ok(None);
    }
    Ok(Some(ParsedPcmUnit {
        format,
        pcm: &buf[off..off + data_len],
        consumed: off + data_len,
    }))
}

pub(super) struct AudioChunk {
    pub(super) samples: Vec<f32>,
}

/// Perceptual quadratic volume taper matching mobile media steps:
/// 100% -> 1.0, 50% -> 0.25 (-12 dB), 0% -> silence.
fn gain_basis_to_scale(gain_basis_points: u32, muted: bool) -> f64 {
    if muted {
        return 0.0;
    }
    let clamped = gain_basis_points.min(10000);
    if clamped == 0 {
        0.0
    } else if clamped >= 10000 {
        1.0
    } else {
        let normalized = f64::from(clamped) / 10000.0;
        normalized * normalized
    }
}

/// Apply volume/mute gain to interleaved stereo F32 PCM with a brief linear ramp
/// on gain transitions so volume steps and mute toggles never click or pop.
fn apply_gain_ramp(samples: &mut [f32], current_scale: &mut f64, target_scale: f64) {
    let start_scale = *current_scale;
    let delta = target_scale - start_scale;
    if delta.abs() < 1e-6 {
        *current_scale = target_scale;
        if target_scale <= 0.0 {
            samples.fill(0.0);
        } else if target_scale < 1.0 {
            let gain = target_scale as f32;
            for sample in samples {
                *sample = (*sample * gain).clamp(-1.0, 1.0);
            }
        }
        return;
    }
    let total_frames = samples.len() / 2;
    let ramp_frames = total_frames.min(GAIN_RAMP_FRAMES);
    for frame in 0..total_frames {
        let scale = if frame < ramp_frames {
            start_scale + delta * ((frame + 1) as f64 / ramp_frames as f64)
        } else {
            target_scale
        } as f32;
        let idx = frame * 2;
        samples[idx] = (samples[idx] * scale).clamp(-1.0, 1.0);
        samples[idx + 1] = (samples[idx + 1] * scale).clamp(-1.0, 1.0);
    }
    *current_scale = target_scale;
}

/// Ordered ALSA playback candidates for `"auto"`, avoiding hard failures when
/// a runtime exposes `pipewire-0` without an ALSA PipeWire PCM plugin (common in
/// Flatpak runtimes and minimal distros). Explicit device names pass through as-is.
fn resolve_audio_candidates(requested: &str, prefer_pulse: bool) -> Vec<String> {
    let requested = requested.trim();
    if !requested.is_empty() && requested != "auto" {
        return vec![requested.to_owned()];
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let has_pipewire = runtime
        .as_ref()
        .is_some_and(|dir| dir.join("pipewire-0").exists());
    let has_pulse = runtime
        .as_ref()
        .is_some_and(|dir| dir.join("pulse/native").exists());

    let mut candidates = Vec::with_capacity(3);
    if prefer_pulse {
        if has_pulse {
            candidates.push("pulse".into());
        }
        candidates.push("default".into());
        if has_pipewire {
            candidates.push("pipewire".into());
        }
    } else {
        if has_pipewire {
            candidates.push("pipewire".into());
        }
        if has_pulse {
            candidates.push("pulse".into());
        }
        candidates.push("default".into());
    }
    candidates
}

fn open_audio_pcm(
    requested: &str,
    prefer_pulse: bool,
    control: &Arc<PlayerControl>,
) -> Result<(alsa::pcm::PCM, String)> {
    use alsa::{Direction, pcm::PCM};

    let candidates = resolve_audio_candidates(requested, prefer_pulse);
    let mut last_err = None;
    for candidate in &candidates {
        match PCM::new(candidate, Direction::Playback, false) {
            Ok(pcm) => return Ok((pcm, candidate.clone())),
            Err(err) => {
                if candidates.len() > 1 {
                    tracing::debug!(
                        "[media={:p}] ALSA playback candidate `{candidate}` failed ({err}); trying next fallback",
                        Arc::as_ptr(control)
                    );
                }
                last_err = Some((candidate.as_str(), err));
            }
        }
    }
    match last_err {
        Some((name, err)) => Err(err).with_context(|| format!("open audio device {name}")),
        None => anyhow::bail!("no audio playback device candidates available"),
    }
}

pub(super) fn audio_playback(
    rx: &audio_queue::Receiver,
    device: &str,
    prefer_pulse: bool,
    control: &Arc<PlayerControl>,
) -> Result<()> {
    use alsa::{
        ValueOr,
        pcm::{Access, Format, HwParams},
    };
    let (pcm, device) = open_audio_pcm(device, prefer_pulse, control)?;
    let (output_rate, buffer_frames, period_frames, use_f32) = {
        let hw = HwParams::any(&pcm)?;
        hw.set_channels(2)?;
        hw.set_rate(AUDIO_RATE, ValueOr::Nearest)?;
        // Prefer native 32-bit float to match PipeWire mixing and avoid S16 quantization loss.
        let use_f32 = hw.set_format(Format::float()).is_ok();
        if !use_f32 {
            hw.set_format(Format::s16())?;
        }
        hw.set_access(Access::RWInterleaved)?;
        // 20ms period aligns cleanly with 48kHz AAC frames (21.3ms); 160ms buffer
        // absorbs PipeWire scheduling and Wi-Fi jitter without EPIPE underrun storms.
        let _ = hw.set_period_time_near(20_000, ValueOr::Nearest);
        hw.set_buffer_time_near(160_000, ValueOr::Nearest)?;
        pcm.hw_params(&hw)?;
        let rate = hw.get_rate()?;
        let buffer = hw.get_buffer_size().unwrap_or(0);
        let period = hw.get_period_size().unwrap_or(0);
        (rate, buffer, period, use_f32)
    };
    // Pre-buffer ~60ms (~3 AAC frames) before playback starts or resumes after an
    // underrun so a single jittery packet never triggers a continuous underrun cascade.
    let mut start_threshold_applied = None;
    if buffer_frames > 0
        && let Ok(sw) = pcm.sw_params_current()
    {
        let min_start = period_frames.max(1);
        let max_start = ((buffer_frames * 3) / 4).max(min_start);
        let target_start = (i64::from(output_rate) * 60 / 1000).clamp(min_start, max_start);
        if sw.set_start_threshold(target_start).is_ok() && pcm.sw_params(&sw).is_ok() {
            start_threshold_applied = Some(target_start);
        }
    }
    tracing::info!(
        "[media={:p}] audio output ready: device={device} fmt={} rate={output_rate} buffer_frames={buffer_frames} period_frames={period_frames} start_threshold={start_threshold_applied:?}",
        Arc::as_ptr(control),
        if use_f32 { "f32" } else { "s16" }
    );

    let mut current_scale = gain_basis_to_scale(
        control.gain_basis_points.load(Ordering::Acquire),
        control.focus_muted.load(Ordering::Acquire),
    );
    let mut s16_scratch = Vec::<i16>::new();
    while let Some(mut chunk) = rx.recv() {
        if control.stopped.load(Ordering::Acquire) {
            break;
        }
        let target_scale = gain_basis_to_scale(
            control.gain_basis_points.load(Ordering::Acquire),
            control.focus_muted.load(Ordering::Acquire),
        );
        apply_gain_ramp(&mut chunk.samples, &mut current_scale, target_scale);

        let mut offset = 0;
        let mut zero_writes = 0u32;
        if use_f32 {
            let io = pcm.io_f32()?;
            while offset < chunk.samples.len() {
                if control.stopped.load(Ordering::Acquire) {
                    break;
                }
                match io.writei(&chunk.samples[offset..]) {
                    Ok(0) => {
                        zero_writes += 1;
                        std::thread::sleep(Duration::from_millis(5));
                        if zero_writes >= 20 {
                            tracing::warn!(
                                "[media={:p}] ALSA writei returned 0 frames {zero_writes} times; preparing PCM and skipping stalled tail",
                                Arc::as_ptr(control)
                            );
                            let _ = pcm.prepare();
                            break;
                        }
                    }
                    Ok(frames) => {
                        zero_writes = 0;
                        offset += frames * 2;
                    }
                    Err(e) => {
                        zero_writes = 0;
                        pcm.try_recover(e, true)?;
                        tracing::debug!(
                            "[media={:p}] audio output recovered: {e}",
                            Arc::as_ptr(control)
                        );
                    }
                }
            }
        } else {
            s16_scratch.clear();
            s16_scratch.extend(chunk.samples.iter().map(|s| {
                (f64::from(*s) * 32767.0)
                    .round()
                    .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
            }));
            let io = pcm.io_i16()?;
            while offset < s16_scratch.len() {
                if control.stopped.load(Ordering::Acquire) {
                    break;
                }
                match io.writei(&s16_scratch[offset..]) {
                    Ok(0) => {
                        zero_writes += 1;
                        std::thread::sleep(Duration::from_millis(5));
                        if zero_writes >= 20 {
                            tracing::warn!(
                                "[media={:p}] ALSA writei returned 0 frames {zero_writes} times; preparing PCM and skipping stalled tail",
                                Arc::as_ptr(control)
                            );
                            let _ = pcm.prepare();
                            break;
                        }
                    }
                    Ok(frames) => {
                        zero_writes = 0;
                        offset += frames * 2;
                    }
                    Err(e) => {
                        zero_writes = 0;
                        pcm.try_recover(e, true)?;
                        tracing::debug!(
                            "[media={:p}] audio output recovered: {e}",
                            Arc::as_ptr(control)
                        );
                    }
                }
            }
        }
        if control.stopped.load(Ordering::Acquire) {
            break;
        }
        let delay_frames = match pcm.delay() {
            Ok(frames) => frames.max(0),
            Err(e) if matches!(e.errno(), libc::EPIPE | libc::ESTRPIPE) => {
                if let Err(rec_err) = pcm.try_recover(e, true) {
                    tracing::warn!(
                        "[media={:p}] audio delay recovery failed: {rec_err}",
                        Arc::as_ptr(control)
                    );
                    0
                } else {
                    tracing::debug!(
                        "[media={:p}] audio output recovered on delay: {e}",
                        Arc::as_ptr(control)
                    );
                    pcm.delay().unwrap_or(0).max(0)
                }
            }
            Err(e) => {
                tracing::warn!(
                    "[media={:p}] audio delay query failed ({e}); assuming 0 delay",
                    Arc::as_ptr(control)
                );
                0
            }
        };
        let queued = delay_frames as f64 / f64::from(output_rate.max(1));
        control.shared.lock().unwrap().stats.audio_output_delay_ms = Some(queued * 1000.0);
    }
    if control.stopped.load(Ordering::Acquire) {
        pcm.drop()?;
    } else {
        pcm.drain()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_candidates_preserve_explicit_and_fallback_to_default() {
        assert_eq!(resolve_audio_candidates("hw:0,0", false), vec!["hw:0,0"]);
        let auto = resolve_audio_candidates("auto", false);
        assert!(auto.iter().any(|dev| dev == "default"));
    }

    #[test]
    fn gain_taper_maps_endpoints_and_midpoint() {
        assert_eq!(gain_basis_to_scale(0, false), 0.0);
        assert_eq!(gain_basis_to_scale(10000, false), 1.0);
        assert_eq!(gain_basis_to_scale(15000, false), 1.0);
        assert_eq!(gain_basis_to_scale(10000, true), 0.0);
        assert!((gain_basis_to_scale(5000, false) - 0.25).abs() < 1e-9);
    }

    #[test]
    fn parse_raw_pcm_unit_decodes_hyperos_wfd_header() {
        let mut unit = vec![
            0xff, 0x03, // sync + FORMAT | FRAME
            0x00, 0x00, 0x00, 0x0e, // fmt_len = 14
            0x02, 0x10, // stereo, 16-bit
            0x00, 0x00, 0xbb, 0x80, // 48000 Hz
            0x00, 0x00, 0x00, 0x02, // samples_per_frame = 2
            0x00, 0x00, 0x00, 0x10, // frame_len = 16
            0x00, 0x00, 0x00, 0x08, // data_len = 8 bytes (2 stereo s16le frames)
            0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x19, 0x53, // pts_us
        ];
        unit.extend_from_slice(&(-11028i16).to_le_bytes());
        unit.extend_from_slice(&(-11028i16).to_le_bytes());
        unit.extend_from_slice(&(16384i16).to_le_bytes());
        unit.extend_from_slice(&(-16384i16).to_le_bytes());
        let parsed = parse_raw_pcm_unit(&unit).unwrap().unwrap();
        assert_eq!(
            parsed.format,
            Some(RawPcmFormat {
                channels: 2,
                bits: 16,
                rate: 48000,
            })
        );
        assert_eq!(parsed.pcm.len(), 8);
        assert_eq!(parsed.consumed, unit.len());
    }

    #[test]
    fn gain_ramp_transitions_smoothly_and_reaches_target() {
        let mut samples = vec![0.8f32; 200]; // 100 stereo frames
        let mut cur = 1.0;
        apply_gain_ramp(&mut samples, &mut cur, 0.25);
        assert!((cur - 0.25).abs() < 1e-9);
        assert!(samples[0] > 0.7 && samples[0] < 0.8);
        assert!((samples[198] - 0.2).abs() < 1e-6);
        assert!((samples[199] - 0.2).abs() < 1e-6);

        apply_gain_ramp(&mut samples, &mut cur, 0.0);
        assert_eq!(cur, 0.0);
        assert_eq!(samples[198], 0.0);
        assert_eq!(samples[199], 0.0);
    }

    #[test]
    fn swresample_converts_fltp_to_packed_f32_at_48k_and_44k1() {
        av::init().unwrap();
        for input_rate in [48000u32, 44100u32] {
            let mut resampler = av::software::resampling::Context::get(
                av::format::Sample::F32(av::format::sample::Type::Planar),
                av::ChannelLayout::STEREO,
                input_rate,
                av::format::Sample::F32(av::format::sample::Type::Packed),
                av::ChannelLayout::STEREO,
                AUDIO_RATE,
            )
            .unwrap();
            let mut input = av::frame::Audio::new(
                av::format::Sample::F32(av::format::sample::Type::Planar),
                1024,
                av::ChannelLayout::STEREO,
            );
            input.set_rate(input_rate);
            for plane_idx in 0..2 {
                let val: f32 = if plane_idx == 0 { 0.5 } else { -0.5 };
                let bytes = input.data_mut(plane_idx);
                for chunk in bytes[..1024 * 4].as_chunks_mut::<4>().0 {
                    chunk.copy_from_slice(&val.to_ne_bytes());
                }
            }
            let out_capacity = ((1024u64)
                .saturating_mul(u64::from(AUDIO_RATE))
                .div_ceil(u64::from(input_rate)) as usize)
                .saturating_add(64);
            let mut pcm = av::frame::Audio::new(
                av::format::Sample::F32(av::format::sample::Type::Packed),
                out_capacity,
                av::ChannelLayout::STEREO,
            );
            resampler.run(&input, &mut pcm).unwrap();
            let out_samples = pcm.samples();
            if input_rate == AUDIO_RATE {
                assert_eq!(out_samples, 1024);
            } else {
                assert!(
                    (1090..=1140).contains(&out_samples),
                    "expected ~1114 resampled frames for 44.1k->48k, got {out_samples}"
                );
            }
            let raw = pcm.data(0);
            let byte_len = out_samples * 8;
            let samples: Vec<f32> = raw[..byte_len]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            let mid = (out_samples / 2) * 2;
            assert!(
                (samples[mid] - 0.5).abs() < 0.01,
                "left channel mismatch: {}",
                samples[mid]
            );
            assert!(
                (samples[mid + 1] + 0.5).abs() < 0.01,
                "right channel mismatch: {}",
                samples[mid + 1]
            );
        }
    }
}
