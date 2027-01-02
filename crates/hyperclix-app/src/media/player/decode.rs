//! FFmpeg demux/decode loop with compile-time `sys::hwaccel` and automatic software fallback,
//! direct in-memory frame publishing, and optional `sys::vcam` virtual camera feed.
use super::{PlayerControl, audio::AudioTrack};
use crate::{
    media::{
        FrameFormat, PlaybackOptions, VideoFrame, VirtualCameraSink, VirtualCameraTarget, YuvFormat,
    },
    sys::{
        hwaccel,
        vcam::{VcamFormat, VirtualCamera},
    },
};
use anyhow::{Context, Result, bail, ensure};
use ffmpeg_next as av;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const RECOVERY_FALLBACK_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) fn send_decoder_packet(
    decoder: &mut av::codec::decoder::Opened,
    packet: Option<&av::Packet>,
) -> std::result::Result<bool, av::Error> {
    let sent = match packet {
        Some(packet) => decoder.send_packet(packet),
        None => decoder.send_eof(),
    };
    match sent {
        Ok(()) => Ok(true),
        Err(av::Error::Eof) if packet.is_none() => Ok(true),
        Err(av::Error::Other { errno }) if errno == av::util::error::EAGAIN => Ok(false),
        Err(err) => Err(err),
    }
}

fn open_video_decoder(
    parameters: &av::codec::Parameters,
    use_hwaccel: bool,
) -> Result<(
    av::codec::decoder::Video,
    Option<String>,
    Option<hwaccel::HwDevice>,
)> {
    // Declare before `context` so on open error `context` drops before `hw_device` trims it.
    let mut hw_device = None;
    let mut context = av::codec::context::Context::from_parameters(parameters.clone())
        .context("create video decoder context")?;
    let hw_label = if use_hwaccel {
        hwaccel::attach(&mut context).map(|(label, dev)| {
            hw_device = Some(dev);
            label
        })
    } else {
        None
    };
    if hw_label.is_none() {
        context.set_threading(av::codec::threading::Config {
            kind: av::codec::threading::Type::Slice,
            count: 2,
        });
    }
    let decoder = context.decoder().video().context("open video decoder")?;
    Ok((decoder, hw_label, hw_device))
}

fn is_frame_corrupt(frame: &av::frame::Video) -> bool {
    unsafe {
        let raw = &*frame.as_ptr();
        (raw.flags & av::ffi::AV_FRAME_FLAG_CORRUPT) != 0 || raw.decode_error_flags != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameGate {
    Publish,
    SkipCorrupt,
    SkipWaitingKeyframe,
}

fn gate_video_frame(
    control: &PlayerControl,
    is_key: bool,
    is_corrupt: bool,
    allow_corrupt_keyframe: bool,
) -> FrameGate {
    if is_corrupt && !(allow_corrupt_keyframe && is_key) {
        control.recover_video("decoded video frame flagged corrupt");
        return FrameGate::SkipCorrupt;
    }
    if control.recovering_video.load(Ordering::Acquire) {
        if !is_key {
            control.remind_recovery_keyframe("waiting for clean video keyframe");
            return FrameGate::SkipWaitingKeyframe;
        }
        if control.recovering_video.swap(false, Ordering::AcqRel) {
            control
                .shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .stats
                .waiting_for_video_keyframe = false;
            if is_corrupt {
                tracing::info!("video recovery refreshed on degraded keyframe after timeout");
                control.remind_recovery_keyframe("degraded keyframe refresh");
            } else {
                tracing::info!("video recovery completed on clean keyframe");
            }
        }
    }
    FrameGate::Publish
}

struct VideoPipeline {
    // Drop order matters: release frames and the FFmpeg decoder before `_hw_device` so
    // `HwDevice::drop` flushes and trims D3D11VA after all video surfaces are freed.
    frame: av::frame::Video,
    sw_frame: av::frame::Video,
    output: VideoOutput,
    decoder: av::decoder::Video,
    _hw_device: Option<hwaccel::HwDevice>,
    hw_attached: Option<String>,
    parameters: av::codec::Parameters,
    video_base: f64,
    first_frame: bool,
}

impl VideoPipeline {
    fn open(parameters: av::codec::Parameters, video_base: f64, hw_decode: bool) -> Result<Self> {
        let (decoder, hw_attached, hw_device) = if hw_decode {
            match open_video_decoder(&parameters, true) {
                Ok(triple) => triple,
                Err(err) => {
                    tracing::warn!("hardware video decoder open failed ({err:#}); using software");
                    open_video_decoder(&parameters, false).context("open software video decoder")?
                }
            }
        } else {
            open_video_decoder(&parameters, false).context("open software video decoder")?
        };
        tracing::info!(hw_attached = ?hw_attached, "video decoder opened");
        Ok(Self {
            frame: av::frame::Video::empty(),
            sw_frame: av::frame::Video::empty(),
            output: VideoOutput::default(),
            decoder,
            _hw_device: hw_device,
            hw_attached,
            parameters,
            video_base,
            first_frame: true,
        })
    }

    fn fallback_sw(
        &mut self,
        control: &Arc<PlayerControl>,
        stage: &str,
        err: impl std::fmt::Display,
    ) -> Result<()> {
        tracing::warn!(
            stage,
            "hardware decoder failure ({err}); falling back to software decoder"
        );
        let (sw_decoder, _, _) = open_video_decoder(&self.parameters, false)
            .context("open fallback software video decoder")?;
        // Release hardware frames and decoder before dropping `_hw_device` so teardown flushes
        // and trims the device after all hardware surfaces are freed.
        self.frame = av::frame::Video::empty();
        self.sw_frame = av::frame::Video::empty();
        self.decoder = sw_decoder;
        self._hw_device = None;
        self.hw_attached = None;
        self.first_frame = true;
        control.recover_video("hardware decoder fallback");
        control
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats
            .hw_decoder = None;
        Ok(())
    }

    fn decode_packet(
        &mut self,
        packet: Option<&av::Packet>,
        options: &PlaybackOptions,
        control: &Arc<PlayerControl>,
        allow_corrupt_keyframe: bool,
    ) -> Result<()> {
        let eof = packet.is_none();
        let mut retried_sw = false;
        'packet: loop {
            let accepted = match send_decoder_packet(&mut self.decoder, packet) {
                Ok(accepted) => accepted,
                Err(av::Error::InvalidData) if !eof => {
                    control.recover_video("video decoder rejected compressed data");
                    true
                }
                Err(err) if self.hw_attached.is_some() => {
                    self.fallback_sw(control, "send_packet", err)?;
                    if !eof && !retried_sw {
                        retried_sw = true;
                        continue 'packet;
                    }
                    break 'packet;
                }
                Err(err) => return Err(err).context("video send_packet"),
            };
            let mut received = 0;
            loop {
                match self.decoder.receive_frame(&mut self.frame) {
                    Ok(()) => {}
                    Err(av::Error::Eof) => break,
                    Err(av::Error::Other { errno }) if errno == av::util::error::EAGAIN => break,
                    Err(av::Error::InvalidData) if !eof => {
                        control.recover_video("video decoder rejected compressed data");
                        received += 1;
                        continue;
                    }
                    Err(err) if self.hw_attached.is_some() => {
                        self.fallback_sw(control, "receive_frame", err)?;
                        if !eof && !retried_sw {
                            retried_sw = true;
                            continue 'packet;
                        }
                        break 'packet;
                    }
                    Err(err) => return Err(err).context("video receive_frame"),
                }
                if !self.process_frame(options, control, allow_corrupt_keyframe)? {
                    if !eof && !retried_sw {
                        retried_sw = true;
                        continue 'packet;
                    }
                    break 'packet;
                }
                received += 1;
            }
            if accepted {
                break;
            }
            ensure!(received > 0, "video decoder returned EAGAIN without output");
        }
        Ok(())
    }

    /// Returns `Ok(false)` when hardware transfer failed and switched to software decoding.
    fn process_frame(
        &mut self,
        options: &PlaybackOptions,
        control: &Arc<PlayerControl>,
        allow_corrupt_keyframe: bool,
    ) -> Result<bool> {
        let is_key = self.frame.is_key();
        let hw_corrupt = is_frame_corrupt(&self.frame);
        if hw_corrupt && !(allow_corrupt_keyframe && is_key) {
            control.recover_video("decoded video frame flagged corrupt");
            return Ok(true);
        }
        if control.recovering_video.load(Ordering::Acquire) && !is_key {
            control.remind_recovery_keyframe("waiting for clean video keyframe");
            return Ok(true);
        }
        let pts = self
            .frame
            .timestamp()
            .or_else(|| self.frame.pts())
            .map(|p| p as f64 * self.video_base);

        let (active_frame, used_hw) = if hwaccel::is_hw_frame(&self.frame) {
            if let Err(rc) = hwaccel::transfer_to_sw(&self.frame, &mut self.sw_frame) {
                if self.hw_attached.is_some() {
                    self.fallback_sw(control, "hwframe_transfer", format!("code {rc}"))?;
                    return Ok(false);
                }
                bail!("hardware frame transfer failed: {rc}");
            }
            (&self.sw_frame, true)
        } else {
            (&self.frame, false)
        };

        let corrupt = hw_corrupt || is_frame_corrupt(active_frame);
        if gate_video_frame(control, is_key, corrupt, allow_corrupt_keyframe) != FrameGate::Publish
        {
            return Ok(true);
        }

        if self.first_frame {
            self.first_frame = false;
            control
                .shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .stats
                .hw_decoder = used_hw.then(|| hwaccel::BACKEND_NAME.to_owned());
            tracing::info!(
                width = active_frame.width(),
                height = active_frame.height(),
                format = ?active_frame.format(),
                hw = used_hw,
                "first decoded video frame"
            );
        }

        self.output.push(active_frame, pts, control, options)?;
        Ok(true)
    }
}

pub(super) fn decode(
    mut input: av::format::context::Input,
    options: &PlaybackOptions,
    control: &Arc<PlayerControl>,
    run_replaced: &AtomicBool,
) -> Result<()> {
    let video = input
        .streams()
        .best(av::media::Type::Video)
        .context("media stream has no video track")?;
    let video_index = video.index();
    let video_base: f64 = video.time_base().into();
    let parameters = video.parameters();
    let mut video_pipe = VideoPipeline::open(parameters, video_base, options.hw_decode)?;

    let mut audio_track = if options.audio {
        AudioTrack::open(&input, control).unwrap_or_else(|err| {
            control.audio_failed(format!("audio init failed: {err:#}"));
            None
        })
    } else {
        None
    };

    let mut seen_discontinuity = control.wfd_discontinuity_epoch();
    let mut recovery_started_at: Option<Instant> = None;
    while !control.stopped.load(Ordering::Acquire) && !run_replaced.load(Ordering::Acquire) {
        // Fresh AVPacket each iteration so Drop invokes av_packet_unref and frees every buffer.
        let mut packet = av::Packet::empty();
        let eof = match packet.read(&mut input) {
            Ok(()) => false,
            Err(av::Error::Eof) => true,
            Err(err) => return Err(err).context("demux read_packet"),
        };
        let discontinuity = control.wfd_discontinuity_epoch();
        if discontinuity != seen_discontinuity {
            seen_discontinuity = discontinuity;
            control.recover_video("RTP discontinuity");
        }
        if control.recovering_video.load(Ordering::Acquire) {
            recovery_started_at.get_or_insert_with(Instant::now);
        } else {
            recovery_started_at = None;
        }
        let allow_corrupt_keyframe =
            recovery_started_at.is_some_and(|t| t.elapsed() >= RECOVERY_FALLBACK_TIMEOUT);

        if !eof && packet.stream() == video_index {
            if packet.is_corrupt() {
                control.recover_video("corrupt video packet");
                recovery_started_at.get_or_insert_with(Instant::now);
                // Drop corrupt non-keyframes without flushing D3D11VA (H.264/HEVC IDRs reset DPB
                // cleanly on their own). If recovery has been stalled for >= 3s on a lossy Wi-Fi
                // link where large IDRs keep losing a packet, allow a keyframe through to refresh.
                if !packet.is_key() || !allow_corrupt_keyframe {
                    continue;
                }
                tracing::info!(
                    size = packet.size(),
                    "feeding degraded video keyframe to break recovery stall"
                );
            } else if control.recovering_video.load(Ordering::Acquire) {
                control.remind_recovery_keyframe("waiting for clean video keyframe");
            }
            video_pipe.decode_packet(Some(&packet), options, control, allow_corrupt_keyframe)?;
        } else if eof {
            video_pipe.decode_packet(None, options, control, false)?;
        }
        if let Some(track) = audio_track.as_mut()
            && (eof || track.index == packet.stream())
            && let Err(err) = track.decode_packet((!eof).then_some(&packet))
        {
            control.audio_failed(format!("audio decode failed: {err:#}"));
            audio_track = None;
        }
        if eof {
            break;
        }
    }
    Ok(())
}

type ScalerKey = (av::format::Pixel, u32, u32, u32, u32);
type CachedScaler = (ScalerKey, av::software::scaling::Context);

#[derive(Default)]
struct VideoOutput {
    yuv_scaler: Option<CachedScaler>,
    bgra_scaler: Option<CachedScaler>,
    vcam: Option<VirtualCamera>,
    vcam_target: Option<VirtualCameraTarget>,
}

impl VideoOutput {
    fn push(
        &mut self,
        frame: &av::frame::Video,
        pts: Option<f64>,
        control: &Arc<PlayerControl>,
        options: &PlaybackOptions,
    ) -> Result<()> {
        let width = frame.width();
        let height = frame.height();
        let format = frame.format();
        let full_range =
            format == av::format::Pixel::YUVJ420P || frame.color_range() == av::color::Range::JPEG;
        let pts_seconds = pts.unwrap_or(0.0);

        let (mirror_h, quarters) = control.video_transform();
        let swap_axes = (quarters & 1) != 0;
        let (out_w, out_h) = if swap_axes {
            (height, width)
        } else {
            (width, height)
        };

        let virtual_camera = control.virtual_camera();
        let shared_vcam_info = match &virtual_camera {
            Some(VirtualCameraSink::Owned(target)) => {
                let target_changed = self.vcam_target.as_ref() != Some(target);
                if target_changed
                    || self
                        .vcam
                        .as_ref()
                        .is_none_or(|v| v.width() != out_w || v.height() != out_h)
                {
                    let preferred_yuv = if format == av::format::Pixel::NV12 {
                        VcamFormat::Nv12
                    } else {
                        VcamFormat::I420
                    };
                    self.vcam = None;
                    self.vcam_target = None;
                    self.vcam = Some(VirtualCamera::new(target, out_w, out_h, preferred_yuv)?);
                    self.vcam_target = Some(target.clone());
                }
                None
            }
            Some(VirtualCameraSink::Shared(shared)) => {
                self.vcam = None;
                self.vcam_target = None;
                let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                Some((
                    guard.width(),
                    guard.height(),
                    guard.wants_bgra(),
                    guard.wants_yuv(),
                ))
            }
            None => {
                self.vcam = None;
                self.vcam_target = None;
                None
            }
        };

        let same_size_shared =
            shared_vcam_info.filter(|&(vw, vh, _, _)| vw == out_w && vh == out_h);
        let need_yuv = matches!(
            options.output_format,
            FrameFormat::Nv12 | FrameFormat::Yuv420p
        ) || self.vcam.as_ref().is_some_and(VirtualCamera::wants_yuv)
            || same_size_shared.is_some_and(|(_, _, _, wy)| wy);
        let yuv_packed = if need_yuv {
            let (fmt, mut bytes) = self.pack_yuv(frame, format, width, height, width, height)?;
            transform_yuv(fmt, &mut bytes, width, height, mirror_h, quarters);
            Some((fmt, bytes))
        } else {
            None
        };

        let need_bgra = options.output_format == FrameFormat::Bgra
            || self.vcam.as_ref().is_some_and(VirtualCamera::wants_bgra)
            || same_size_shared.is_some_and(|(_, _, wb, _)| wb);
        let bgra_packed = if need_bgra {
            let mut bytes = self.pack_bgra(frame, format, width, height, width, height)?;
            transform_bgra(&mut bytes, width, height, mirror_h, quarters);
            Some(bytes)
        } else {
            None
        };

        fn as_vcam_yuv(p: &Option<(YuvFormat, Vec<u8>)>) -> Option<(VcamFormat, &[u8])> {
            p.as_ref().map(|(yuv_fmt, bytes)| {
                let fmt = match yuv_fmt {
                    YuvFormat::Nv12 => VcamFormat::Nv12,
                    YuvFormat::Yuv420p => VcamFormat::I420,
                };
                (fmt, bytes.as_slice())
            })
        }

        if let Some(vcam) = self.vcam.as_mut() {
            vcam.write(bgra_packed.as_deref(), as_vcam_yuv(&yuv_packed));
        } else if let (
            Some(VirtualCameraSink::Shared(shared)),
            Some((vw, vh, wants_bgra, wants_yuv)),
        ) = (&virtual_camera, shared_vcam_info)
            && (wants_bgra || wants_yuv)
        {
            if vw == out_w && vh == out_h {
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .write(bgra_packed.as_deref(), as_vcam_yuv(&yuv_packed));
            } else {
                // Scale to pre-rotation dimensions so applying `quarters` lands on exact `(vw, vh)`.
                let (pre_w, pre_h) = if swap_axes { (vh, vw) } else { (vw, vh) };
                let scaled_bgra = if wants_bgra {
                    let mut bytes = self.pack_bgra(frame, format, width, height, pre_w, pre_h)?;
                    transform_bgra(&mut bytes, pre_w, pre_h, mirror_h, quarters);
                    Some(bytes)
                } else {
                    None
                };
                let scaled_yuv = if wants_yuv {
                    let (fmt, mut bytes) =
                        self.pack_yuv(frame, format, width, height, pre_w, pre_h)?;
                    transform_yuv(fmt, &mut bytes, pre_w, pre_h, mirror_h, quarters);
                    Some((fmt, bytes))
                } else {
                    None
                };
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .write(scaled_bgra.as_deref(), as_vcam_yuv(&scaled_yuv));
            }
        }

        let (frame_format, data) = match options.output_format {
            FrameFormat::Bgra => (FrameFormat::Bgra, bgra_packed.unwrap()),
            FrameFormat::Nv12 | FrameFormat::Yuv420p => {
                let (yuv_fmt, bytes) = yuv_packed.unwrap();
                let fmt = match yuv_fmt {
                    YuvFormat::Nv12 => FrameFormat::Nv12,
                    YuvFormat::Yuv420p => FrameFormat::Yuv420p,
                };
                (fmt, bytes)
            }
        };

        control.publish_frame(VideoFrame {
            width: out_w,
            height: out_h,
            format: frame_format,
            full_range,
            pts_seconds,
            seq: 0,
            data: Arc::new(data),
        });
        Ok(())
    }

    fn pack_yuv(
        &mut self,
        frame: &av::frame::Video,
        format: av::format::Pixel,
        width: u32,
        height: u32,
        dst_width: u32,
        dst_height: u32,
    ) -> Result<(YuvFormat, Vec<u8>)> {
        if width == dst_width && height == dst_height {
            match format {
                av::format::Pixel::NV12 => return Ok((YuvFormat::Nv12, pack_nv12(frame))),
                av::format::Pixel::YUV420P | av::format::Pixel::YUVJ420P => {
                    return Ok((YuvFormat::Yuv420p, pack_yuv420p(frame)));
                }
                _ => {}
            }
        }
        let def = (format, width, height, dst_width, dst_height);
        if self.yuv_scaler.as_ref().is_none_or(|(d, _)| *d != def) {
            self.yuv_scaler = Some((
                def,
                av::software::scaling::Context::get(
                    format,
                    width,
                    height,
                    av::format::Pixel::YUV420P,
                    dst_width,
                    dst_height,
                    av::software::scaling::flag::Flags::BILINEAR,
                )
                .context("create YUV420P converter")?,
            ));
        }
        let mut yuv = av::frame::Video::empty();
        self.yuv_scaler
            .as_mut()
            .unwrap()
            .1
            .run(frame, &mut yuv)
            .context("convert video frame to YUV420P")?;
        Ok((YuvFormat::Yuv420p, pack_yuv420p(&yuv)))
    }

    fn pack_bgra(
        &mut self,
        frame: &av::frame::Video,
        format: av::format::Pixel,
        width: u32,
        height: u32,
        dst_width: u32,
        dst_height: u32,
    ) -> Result<Vec<u8>> {
        if width == 0 || height == 0 || dst_width == 0 || dst_height == 0 {
            return Ok(Vec::new());
        }
        let row_bytes = (dst_width as usize)
            .checked_mul(4)
            .context("BGRA row size overflow")?;
        let total_bytes = row_bytes
            .checked_mul(dst_height as usize)
            .context("BGRA buffer size overflow")?;
        if format == av::format::Pixel::BGRA && width == dst_width && height == dst_height {
            let mut out = Vec::with_capacity(total_bytes);
            copy_plane(
                &mut out,
                frame.data(0),
                frame.stride(0),
                row_bytes,
                height as usize,
            );
            return Ok(out);
        }
        let def = (format, width, height, dst_width, dst_height);
        if self.bgra_scaler.as_ref().is_none_or(|(d, _)| *d != def) {
            self.bgra_scaler = Some((
                def,
                av::software::scaling::Context::get(
                    format,
                    width,
                    height,
                    av::format::Pixel::BGRA,
                    dst_width,
                    dst_height,
                    av::software::scaling::flag::Flags::FAST_BILINEAR,
                )
                .context("create BGRA converter")?,
            ));
        }
        const SWS_DST_PADDING: usize = 64;
        let dst_stride = i32::try_from(row_bytes).context("BGRA stride overflow")?;
        let src_height = i32::try_from(height).context("BGRA height overflow")?;
        // libswscale SIMD kernels can write past the last pixel row (AV_INPUT_BUFFER_PADDING_SIZE).
        let padded_bytes = total_bytes
            .checked_add(SWS_DST_PADDING)
            .context("BGRA padded buffer size overflow")?;
        let mut out = vec![0u8; padded_bytes];
        let mut dst_data = [
            out.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ];
        let dst_linesize = [dst_stride, 0, 0, 0];
        let scaler = &mut self.bgra_scaler.as_mut().unwrap().1;
        let rc = unsafe {
            let src = &*frame.as_ptr();
            av::ffi::sws_scale(
                scaler.as_mut_ptr(),
                src.data.as_ptr() as *const *const u8,
                src.linesize.as_ptr(),
                0,
                src_height,
                dst_data.as_mut_ptr(),
                dst_linesize.as_ptr(),
            )
        };
        ensure!(rc > 0, "sws_scale BGRA conversion failed: {rc}");
        out.truncate(total_bytes);
        Ok(out)
    }
}

fn transform_plane<const N: usize>(
    buf: &mut [u8],
    width: usize,
    height: usize,
    mirror_h: bool,
    quarters: u8,
) {
    let q = quarters & 3;
    if (!mirror_h && q == 0) || width == 0 || height == 0 || buf.len() < width * height * N {
        return;
    }
    if q == 0 {
        for row in buf[..width * height * N].chunks_exact_mut(width * N) {
            row.as_chunks_mut::<N>().0.reverse();
        }
        return;
    }
    let src = buf[..width * height * N].to_vec();
    let dst_w = if (q & 1) != 0 { height } else { width };
    for y in 0..height {
        for x in 0..width {
            let sx = if mirror_h { width - 1 - x } else { x };
            let (dx, dy) = match q {
                1 => (height - 1 - y, sx),
                2 => (width - 1 - sx, height - 1 - y),
                _ => (y, width - 1 - sx),
            };
            let si = (y * width + x) * N;
            let di = (dy * dst_w + dx) * N;
            buf[di..di + N].copy_from_slice(&src[si..si + N]);
        }
    }
}

fn transform_bgra(buf: &mut [u8], width: u32, height: u32, mirror_h: bool, quarters: u8) {
    transform_plane::<4>(buf, width as usize, height as usize, mirror_h, quarters);
}

fn transform_yuv(
    format: YuvFormat,
    buf: &mut [u8],
    width: u32,
    height: u32,
    mirror_h: bool,
    quarters: u8,
) {
    let q = quarters & 3;
    if !mirror_h && q == 0 {
        return;
    }
    let w = width as usize;
    let h = height as usize;
    let y_len = w * h;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    if buf.len() < y_len + cw * ch * 2 {
        return;
    }
    transform_plane::<1>(&mut buf[..y_len], w, h, mirror_h, q);
    match format {
        YuvFormat::Nv12 => {
            transform_plane::<2>(&mut buf[y_len..y_len + cw * ch * 2], cw, ch, mirror_h, q);
        }
        YuvFormat::Yuv420p => {
            let c_len = cw * ch;
            transform_plane::<1>(&mut buf[y_len..y_len + c_len], cw, ch, mirror_h, q);
            transform_plane::<1>(
                &mut buf[y_len + c_len..y_len + c_len * 2],
                cw,
                ch,
                mirror_h,
                q,
            );
        }
    }
}

fn copy_plane(dst: &mut Vec<u8>, src: &[u8], stride: usize, row_bytes: usize, rows: usize) {
    if stride == row_bytes {
        let len = row_bytes.saturating_mul(rows);
        let available = len.min(src.len());
        dst.extend_from_slice(&src[..available]);
        if available < len {
            dst.resize(dst.len() + (len - available), 0);
        }
    } else if stride > row_bytes
        && let Some(full_len) = stride.checked_mul(rows)
        && src.len() >= full_len
    {
        for row in src[..full_len].chunks_exact(stride) {
            dst.extend_from_slice(&row[..row_bytes]);
        }
    } else {
        for r in 0..rows {
            let start = r.saturating_mul(stride).min(src.len());
            let end = start.saturating_add(row_bytes).min(src.len());
            let copied = end - start;
            dst.extend_from_slice(&src[start..end]);
            if copied < row_bytes {
                dst.resize(dst.len() + (row_bytes - copied), 0);
            }
        }
    }
}

fn pack_nv12(frame: &av::frame::Video) -> Vec<u8> {
    let w = frame.width() as usize;
    let h = frame.height() as usize;
    let uv_h = h.div_ceil(2);
    let uv_row = w.div_ceil(2) * 2;
    let mut out = Vec::with_capacity(w * h + uv_row * uv_h);
    copy_plane(&mut out, frame.data(0), frame.stride(0), w, h);
    copy_plane(&mut out, frame.data(1), frame.stride(1), uv_row, uv_h);
    out
}

fn pack_yuv420p(frame: &av::frame::Video) -> Vec<u8> {
    let w = frame.width() as usize;
    let h = frame.height() as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    let mut out = Vec::with_capacity(w * h + cw * ch * 2);
    copy_plane(&mut out, frame.data(0), frame.stride(0), w, h);
    copy_plane(&mut out, frame.data(1), frame.stride(1), cw, ch);
    copy_plane(&mut out, frame.data(2), frame.stride(2), cw, ch);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::wfd::{WfdControl, byte_queue};

    #[test]
    fn copy_plane_strips_stride_padding() {
        let src = vec![1, 2, 3, 4, 99, 99, 5, 6, 7, 8, 99, 99];
        let mut dst = Vec::new();
        copy_plane(&mut dst, &src, 6, 4, 2);
        assert_eq!(dst, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn copy_plane_handles_odd_dimensions_and_short_buffers() {
        let short = vec![10, 11, 12, 99, 20];
        let mut dst = Vec::new();
        copy_plane(&mut dst, &short, 4, 3, 3);
        assert_eq!(dst, vec![10, 11, 12, 20, 0, 0, 0, 0, 0]);

        let mut empty = Vec::new();
        copy_plane(&mut empty, &[], 8, 5, 3);
        assert_eq!(empty, vec![0; 15]);
    }

    #[test]
    fn gate_video_frame_freezes_on_corruption_until_clean_keyframe() {
        let (_w, r) = byte_queue(16);
        let wfd = WfdControl::new();
        let control = PlayerControl::new(Arc::clone(&wfd), r.closer(), None);

        // First-frame protection: starts non-recovering so normal frames publish immediately.
        assert_eq!(
            gate_video_frame(&control, false, false, false),
            FrameGate::Publish
        );
        assert!(!control.recovering_video.load(Ordering::Acquire));

        // Corrupt frame (even marked key) enters recovery and is skipped before fallback timeout.
        assert_eq!(
            gate_video_frame(&control, true, true, false),
            FrameGate::SkipCorrupt
        );
        assert!(control.recovering_video.load(Ordering::Acquire));
        assert!(
            control
                .shared
                .lock()
                .unwrap()
                .stats
                .waiting_for_video_keyframe
        );

        // Subsequent non-key frames stay frozen on the last clean frame.
        assert_eq!(
            gate_video_frame(&control, false, false, false),
            FrameGate::SkipWaitingKeyframe
        );
        assert!(control.recovering_video.load(Ordering::Acquire));

        // Clean keyframe clears recovery and publishes.
        assert_eq!(
            gate_video_frame(&control, true, false, false),
            FrameGate::Publish
        );
        assert!(!control.recovering_video.load(Ordering::Acquire));
        assert!(
            !control
                .shared
                .lock()
                .unwrap()
                .stats
                .waiting_for_video_keyframe
        );

        // Discontinuity recovery path also gates non-key frames until a clean IDR arrives.
        wfd.note_discontinuity("RTP sequence gap (10 packets lost)");
        assert_eq!(wfd.discontinuity_epoch(), 1);
        control.recover_video("RTP discontinuity");
        assert_eq!(
            gate_video_frame(&control, false, false, false),
            FrameGate::SkipWaitingKeyframe
        );
        // After fallback timeout, even a degraded keyframe breaks a prolonged stall.
        assert_eq!(
            gate_video_frame(&control, true, true, true),
            FrameGate::Publish
        );
        assert!(!control.recovering_video.load(Ordering::Acquire));
    }

    #[test]
    fn pack_bgra_scales_directly_into_tightly_packed_buffer() {
        av::init().unwrap();
        let mut frame = av::frame::Video::new(av::format::Pixel::YUV420P, 8, 4);
        frame.data_mut(0).fill(235);
        frame.data_mut(1).fill(128);
        frame.data_mut(2).fill(128);
        let mut output = VideoOutput::default();
        let bgra = output
            .pack_bgra(&frame, av::format::Pixel::YUV420P, 8, 4, 8, 4)
            .unwrap();
        assert_eq!(bgra.len(), 8 * 4 * 4);
        assert!(
            bgra.as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] > 240 && px[1] > 240 && px[2] > 240 && px[3] == 255)
        );
    }
}
