//! Mirror audio: private WFD LPCM or FFmpeg decoding into a shared 48 kHz stereo f32 sink.
use super::{GAIN_MAX_BP, PlayerControl, decode::send_decoder_packet};
use crate::{
    media::{
        MEDIA_AUDIO_RATE,
        wfd::pcm::{PcmFormat, PcmStream, STREAM_TYPE_RAW_PCM},
    },
    sys::audio::MediaAudioOut,
};
use anyhow::{Result, ensure};
use ffmpeg_next as av;
use std::sync::{Arc, atomic::Ordering};

const GAIN_RAMP_FRAMES: usize = 64;
const PACKED_F32: av::format::Sample = av::format::Sample::F32(av::format::sample::Type::Packed);

pub(super) struct AudioTrack {
    pub index: usize,
    decoder: AudioDecoder,
    sink: AudioSink,
    base: f64,
    last_packet_pts: Option<f64>,
}

enum AudioDecoder {
    Lpcm {
        stream: PcmStream,
        samples: Vec<f32>,
    },
    Ffmpeg(FfmpegAudioDecoder),
}

/// Reusable FFmpeg audio decoder + 48 kHz stereo packed f32 resampler shared by mirror & handoff.
pub(crate) struct FfmpegAudioDecoder {
    decoder: av::codec::decoder::Audio,
    frame: av::frame::Audio,
    resampler: Option<(
        (av::format::Sample, av::ChannelLayout, u32),
        av::software::resampling::Context,
    )>,
    first_frame_logged: bool,
}

impl FfmpegAudioDecoder {
    pub(crate) fn open(stream: &av::Stream<'_>) -> Result<Self> {
        let decoder = av::codec::context::Context::from_parameters(stream.parameters())?
            .decoder()
            .audio()?;
        Ok(Self {
            decoder,
            frame: av::frame::Audio::empty(),
            resampler: None,
            first_frame_logged: false,
        })
    }

    pub(crate) fn decode_packet(
        &mut self,
        packet: Option<&av::Packet>,
        mut on_samples: impl FnMut(&mut [f32]),
    ) -> Result<()> {
        loop {
            let accepted = match send_decoder_packet(&mut self.decoder, packet) {
                Ok(accepted) => accepted,
                Err(av::Error::InvalidData) if packet.is_some() => true,
                Err(err) => return Err(err.into()),
            };
            let mut received = 0;
            loop {
                match self.decoder.receive_frame(&mut self.frame) {
                    Ok(()) => received += 1,
                    Err(av::Error::Eof) => break,
                    Err(av::Error::Other { errno }) if errno == av::util::error::EAGAIN => break,
                    Err(av::Error::InvalidData) => {
                        received += 1;
                        continue;
                    }
                    Err(err) => return Err(err.into()),
                }
                self.resample_and_emit(&mut on_samples)?;
            }
            if accepted {
                return Ok(());
            }
            ensure!(received > 0, "audio decoder returned EAGAIN without output");
        }
    }

    fn resample_and_emit(&mut self, on_samples: &mut impl FnMut(&mut [f32])) -> Result<()> {
        let layout = if self.frame.channel_layout().is_empty() {
            av::ChannelLayout::default(i32::from(self.frame.channels()).max(1))
        } else {
            self.frame.channel_layout()
        };
        let input_rate = self.frame.rate().max(1);
        let spec = (self.frame.format(), layout, input_rate);
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            tracing::info!(
                format = ?spec.0,
                channels = self.frame.channels(),
                rate = input_rate,
                samples = self.frame.samples(),
                "first decoded audio frame"
            );
        }
        if self.resampler.as_ref().is_none_or(|(s, _)| *s != spec) {
            self.resampler = Some((
                spec,
                av::software::resampling::Context::get(
                    spec.0,
                    spec.1,
                    spec.2,
                    PACKED_F32,
                    av::ChannelLayout::STEREO,
                    MEDIA_AUDIO_RATE,
                )?,
            ));
        }
        let out_capacity = ((self.frame.samples() as u64)
            .saturating_mul(u64::from(MEDIA_AUDIO_RATE))
            .div_ceil(u64::from(input_rate)) as usize)
            .saturating_add(64);
        let mut pcm = av::frame::Audio::new(PACKED_F32, out_capacity, av::ChannelLayout::STEREO);
        self.resampler
            .as_mut()
            .unwrap()
            .1
            .run(&self.frame, &mut pcm)?;
        if pcm.samples() > 0 {
            on_samples(pcm.plane_mut::<f32>(0));
        }
        Ok(())
    }
}

struct AudioSink {
    output: MediaAudioOut,
    control: Arc<PlayerControl>,
    current_scale: f32,
    dropped_logged: bool,
}

// FFmpeg can classify this private MPEG-TS stream as data or as an unrelated audio codec.
fn lpcm_stream(input: &av::format::context::Input) -> Option<av::Stream<'_>> {
    if !input
        .format()
        .name()
        .split(',')
        .any(|name| name == "mpegts")
    {
        return None;
    }
    input.streams().find(|stream| {
        let params = stream.parameters();
        // The input owns these codec parameters for the lifetime of the stream.
        unsafe { (*params.as_ptr()).codec_tag == u32::from(STREAM_TYPE_RAW_PCM) }
    })
}

impl AudioTrack {
    pub(super) fn open(
        input: &av::format::context::Input,
        control: &Arc<PlayerControl>,
    ) -> Result<Option<Self>> {
        let (stream, decoder) = if let Some(stream) = lpcm_stream(input) {
            tracing::info!(index = stream.index(), "using WFD LPCM mirror audio");
            (
                stream,
                AudioDecoder::Lpcm {
                    stream: PcmStream::default(),
                    samples: Vec::new(),
                },
            )
        } else if let Some(stream) = input.streams().best(av::media::Type::Audio) {
            let decoder = FfmpegAudioDecoder::open(&stream)?;
            (stream, AudioDecoder::Ffmpeg(decoder))
        } else {
            return Ok(None);
        };
        Ok(Some(Self {
            index: stream.index(),
            decoder,
            sink: AudioSink {
                output: MediaAudioOut::start(MEDIA_AUDIO_RATE)?,
                control: Arc::clone(control),
                current_scale: gain_basis_to_scale(
                    control.effective_gain_basis_points(),
                    control.focus_muted.load(Ordering::Acquire),
                ),
                dropped_logged: false,
            },
            base: stream.time_base().into(),
            last_packet_pts: None,
        }))
    }

    pub(super) fn decode_packet(&mut self, packet: Option<&av::Packet>) -> Result<()> {
        if let Some(pts) = packet
            .and_then(av::Packet::pts)
            .map(|p| p as f64 * self.base)
            && let Some(prev) = self.last_packet_pts.replace(pts)
            && (pts - prev).abs() > 1.0
        {
            tracing::debug!(prev, pts, "mirror audio PTS jump");
        }
        match &mut self.decoder {
            AudioDecoder::Ffmpeg(av) => av.decode_packet(packet, |samples| self.sink.push(samples)),
            AudioDecoder::Lpcm { stream, samples } => {
                if let Some(data) = packet.and_then(av::Packet::data) {
                    stream.feed(data, |format, bytes| {
                        let Some(format) = format else { return };
                        match decode_lpcm(format, bytes, samples) {
                            Ok(()) => self.sink.push(samples),
                            Err(err) => self.sink.control.audio_failed(err.to_string()),
                        }
                    });
                }
                Ok(())
            }
        }
    }
}

fn decode_lpcm(format: PcmFormat, bytes: &[u8], samples: &mut Vec<f32>) -> Result<()> {
    ensure!(
        format.rate == MEDIA_AUDIO_RATE && format.bits == 16 && matches!(format.channels, 1 | 2),
        "unsupported mirror LPCM format: {format:?}"
    );
    ensure!(
        bytes.len().is_multiple_of(usize::from(format.channels) * 2),
        "incomplete LPCM sample frame"
    );
    samples.clear();
    let input = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0);
    if format.channels == 2 {
        samples.extend(input);
    } else {
        samples.extend(input.flat_map(|s| [s, s]));
    }
    Ok(())
}

impl AudioSink {
    fn push(&mut self, samples: &mut [f32]) {
        if samples.is_empty() {
            return;
        }
        let target_scale = gain_basis_to_scale(
            self.control.effective_gain_basis_points(),
            self.control.focus_muted.load(Ordering::Acquire),
        );
        apply_gain_ramp(samples, &mut self.current_scale, target_scale);
        let dropped = self.output.push_pcm(samples);
        if dropped && !self.dropped_logged {
            self.dropped_logged = true;
            tracing::debug!("mirror audio ring full; discarding oldest PCM to keep live latency");
        }
        self.control
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats
            .audio_output_delay_ms = Some(self.output.delay_ms());
    }
}

/// Perceptual quadratic volume taper: 100% -> 1.0, 50% -> 0.25 (-12 dB), 0% -> silence.
pub(crate) fn gain_basis_to_scale(gain_basis_points: u32, muted: bool) -> f32 {
    if muted {
        return 0.0;
    }
    let normalized = gain_basis_points.min(GAIN_MAX_BP) as f32 / GAIN_MAX_BP as f32;
    normalized * normalized
}

pub(crate) fn apply_gain_ramp(samples: &mut [f32], current_scale: &mut f32, target_scale: f32) {
    let delta = target_scale - *current_scale;
    let ramp_frames = if delta == 0.0 {
        0
    } else {
        (samples.len() / 2).min(GAIN_RAMP_FRAMES)
    };
    let (ramp, rest) = samples.split_at_mut(ramp_frames * 2);
    for (i, [left, right]) in ramp.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let scale = *current_scale + delta * ((i + 1) as f32 / ramp_frames as f32);
        *left *= scale;
        *right *= scale;
    }
    if target_scale == 0.0 {
        rest.fill(0.0);
    } else if target_scale != 1.0 {
        for sample in rest {
            *sample *= target_scale;
        }
    }
    *current_scale = target_scale;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_taper_maps_endpoints_and_midpoint() {
        assert_eq!(gain_basis_to_scale(0, false), 0.0);
        assert_eq!(gain_basis_to_scale(10_000, false), 1.0);
        assert_eq!(gain_basis_to_scale(15_000, false), 1.0);
        assert_eq!(gain_basis_to_scale(10_000, true), 0.0);
        assert!((gain_basis_to_scale(5_000, false) - 0.25).abs() < 1e-9);
    }

    #[test]
    fn gain_ramp_transitions_smoothly_and_reaches_target() {
        let mut samples = vec![1.0f32; 200];
        let mut cur = 1.0;
        apply_gain_ramp(&mut samples, &mut cur, 0.25);
        assert!((cur - 0.25).abs() < 1e-9);
        assert!(samples[0] > 0.9 && samples[0] < 1.0);
        assert_eq!(samples[198], 0.25);
        assert_eq!(samples[199], 0.25);

        apply_gain_ramp(&mut samples, &mut cur, 0.0);
        assert_eq!(cur, 0.0);
        assert_eq!(samples[198], 0.0);
        assert_eq!(samples[199], 0.0);
    }

    #[test]
    fn swresample_converts_fltp_to_packed_f32_at_48k_and_44k1() {
        av::init().unwrap();
        for input_rate in [48_000u32, 44_100u32] {
            let mut resampler = av::software::resampling::Context::get(
                av::format::Sample::F32(av::format::sample::Type::Planar),
                av::ChannelLayout::STEREO,
                input_rate,
                PACKED_F32,
                av::ChannelLayout::STEREO,
                MEDIA_AUDIO_RATE,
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
                input.plane_mut::<f32>(plane_idx).fill(val);
            }
            let out_capacity = ((1024u64)
                .saturating_mul(u64::from(MEDIA_AUDIO_RATE))
                .div_ceil(u64::from(input_rate)) as usize)
                .saturating_add(64);
            let mut pcm =
                av::frame::Audio::new(PACKED_F32, out_capacity, av::ChannelLayout::STEREO);
            resampler.run(&input, &mut pcm).unwrap();
            let out_samples = pcm.samples();
            if input_rate == MEDIA_AUDIO_RATE {
                assert_eq!(out_samples, 1024);
            } else {
                assert!((1090..=1140).contains(&out_samples));
            }
            let samples = pcm.plane::<f32>(0);
            assert_eq!(samples.len(), out_samples * 2);
            let mid = (out_samples / 2) * 2;
            assert!((samples[mid] - 0.5).abs() < 0.001);
            assert!((samples[mid + 1] + 0.5).abs() < 0.001);
        }
    }

    #[test]
    fn ffmpeg_finds_private_pcm_by_mpegts_tag() -> Result<()> {
        use crate::media::{CALL_AUDIO_FRAME_BYTES, call::codec::AudioTsMuxer};
        av::init()?;
        // Call and mirror streams share a private TS type, regardless of the sample format.
        let mut mux = AudioTsMuxer::new(1);
        let mut ts = Vec::new();
        for i in 0..10 {
            for packet in mux.packetize(&[0; CALL_AUDIO_FRAME_BYTES], i * 20_000) {
                ts.extend_from_slice(&packet[12..]);
            }
        }
        let io = av::format::context::StreamIo::from_read(std::io::Cursor::new(ts))?;
        let mut input = av::format::input_from_stream(io, Some("stream.ts"), None)?;
        let index = lpcm_stream(&input).unwrap().index();
        let mut packet = av::Packet::empty();
        packet.read(&mut input)?;
        assert_eq!(packet.stream(), index);
        let mut frames = 0;
        PcmStream::default().feed(packet.data().unwrap(), |_, payload| {
            assert_eq!(payload.len(), CALL_AUDIO_FRAME_BYTES);
            frames += 1;
        });
        assert!(frames > 0);
        Ok(())
    }

    #[test]
    fn lpcm_preserves_s16_samples_and_duplicates_mono_without_quantizing_gain() {
        let mut format = PcmFormat {
            channels: 2,
            bits: 16,
            rate: MEDIA_AUDIO_RATE,
        };
        let mut samples = Vec::new();
        decode_lpcm(format, &[0, 128, 255, 127, 1, 0, 0, 192], &mut samples).unwrap();
        assert_eq!(samples, [-1.0, 32767.0 / 32768.0, 1.0 / 32768.0, -0.5]);
        apply_gain_ramp(&mut samples, &mut 0.25, 0.25);
        assert_eq!(samples[2], 1.0 / 131072.0);
        assert!(decode_lpcm(format, &[0, 1], &mut samples).is_err());
        format.channels = 1;
        decode_lpcm(format, &[0, 64], &mut samples).unwrap();
        assert_eq!(samples, [0.5, 0.5]);
        format.rate = 16_000;
        assert!(decode_lpcm(format, &[0, 64], &mut samples).is_err());
    }
}
