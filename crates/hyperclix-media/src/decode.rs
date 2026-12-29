//! libav demux/decode loop with VA-API hardware decode (automatic software fallback),
//! zero-swscale NV12/YUV420P planar packing for GPU WebGL2 shaders, clocking and frame queue.
use super::{
    PlaybackOptions, PlayerControl, VIDEO_PACKET_HEADER_LEN, VideoFrame, VideoPixelFormat,
    audio::{AudioDecoder, AudioTrack, RawPcmDecoder, audio_playback},
    audio_queue,
    pipewire::VirtualCamera,
};
use crate::Result;
use anyhow::{Context, ensure};
use ffmpeg_next as av;
use std::sync::{Arc, atomic::Ordering};

fn discover_vaapi_nodes() -> Vec<(std::ffi::CString, String)> {
    let mut paths: Vec<String> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            name.starts_with("renderD")
                .then(|| format!("/dev/dri/{name}"))
        })
        .collect();
    paths.sort();
    if paths.is_empty() {
        paths.push("/dev/dri/renderD128".into());
    }
    paths
        .into_iter()
        .filter_map(|p| std::ffi::CString::new(p.as_str()).ok().map(|c| (c, p)))
        .collect()
}

fn create_vaapi_device() -> Option<(*mut av::ffi::AVBufferRef, String)> {
    for (path, label) in discover_vaapi_nodes() {
        let mut device: *mut av::ffi::AVBufferRef = std::ptr::null_mut();
        let rc = unsafe {
            av::ffi::av_hwdevice_ctx_create(
                &mut device,
                av::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                path.as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 && !device.is_null() {
            return Some((device, label));
        }
    }
    let mut device: *mut av::ffi::AVBufferRef = std::ptr::null_mut();
    let rc = unsafe {
        av::ffi::av_hwdevice_ctx_create(
            &mut device,
            av::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && !device.is_null() {
        return Some((device, "default DRM node".into()));
    }
    None
}

/// Probe whether Linux VA-API hardware video decoding can be initialized on this host.
pub fn probe_vaapi() -> Option<String> {
    let _ = av::init();
    let (mut device, label) = create_vaapi_device()?;
    unsafe {
        av::ffi::av_buffer_unref(&mut device);
    }
    Some(format!("VA-API ({label})"))
}

unsafe extern "C" fn vaapi_get_format(
    _ctx: *mut av::ffi::AVCodecContext,
    pix_fmts: *const av::ffi::AVPixelFormat,
) -> av::ffi::AVPixelFormat {
    if pix_fmts.is_null() {
        return av::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
    }
    let mut cur = pix_fmts;
    let first = unsafe { *cur };
    while unsafe { *cur } != av::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
        if unsafe { *cur } == av::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI {
            return av::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
        }
        cur = unsafe { cur.add(1) };
    }
    first
}

/// Shared libav `send_packet`/EAGAIN handling for video and audio decoders.
/// EAGAIN leaves this input unconsumed: drain output, then submit it again.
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
        Err(av::Error::Other { errno }) if errno == libc::EAGAIN => Ok(false),
        Err(error) => Err(error),
    }
}

struct JoinGuard {
    decoder: Option<AudioTrack>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for JoinGuard {
    fn drop(&mut self) {
        // Close the audio queue sender first so `audio_rx.recv()` unblocks before joining.
        self.decoder = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn open_video_decoder(
    parameters: &av::codec::Parameters,
    use_vaapi: bool,
) -> Result<(av::codec::decoder::Video, Option<String>)> {
    let mut context = av::codec::context::Context::from_parameters(parameters.clone())
        .context("create video decoder context")?;
    let vaapi_attached = if use_vaapi && let Some((mut hw_dev, hw_label)) = create_vaapi_device() {
        unsafe {
            let raw_ctx = context.as_mut_ptr();
            (*raw_ctx).hw_device_ctx = av::ffi::av_buffer_ref(hw_dev);
            (*raw_ctx).get_format = Some(vaapi_get_format);
            av::ffi::av_buffer_unref(&mut hw_dev);
        }
        Some(hw_label)
    } else {
        None
    };
    context.set_threading(av::codec::threading::Config {
        kind: av::codec::threading::Type::Slice,
        count: 2,
    });
    let decoder = context.decoder().video().context("open video decoder")?;
    Ok((decoder, vaapi_attached))
}

fn fallback_to_software_decoder(
    parameters: &av::codec::Parameters,
    control: &Arc<PlayerControl>,
    vaapi_attached: &mut Option<String>,
    first_video_frame: &mut bool,
    stage: &str,
    err: impl std::fmt::Display,
) -> Result<av::codec::decoder::Video> {
    tracing::warn!(
        "[media={:p}] VA-API runtime failure during {stage} ({err}); falling back to software decoder",
        Arc::as_ptr(control)
    );
    let (sw_decoder, _) =
        open_video_decoder(parameters, false).context("open fallback software video decoder")?;
    *vaapi_attached = None;
    *first_video_frame = true;
    control.recovering_video.store(true, Ordering::Release);
    {
        let mut shared = control.shared.lock().unwrap();
        shared.stats.hw_decoder = None;
        shared.stats.waiting_for_video_keyframe = true;
    }
    Ok(sw_decoder)
}

fn transfer_vaapi_frame(
    frame: &av::frame::Video,
    sw_frame: &mut av::frame::Video,
) -> std::result::Result<(), i32> {
    let rc = unsafe {
        av::ffi::av_frame_unref(sw_frame.as_mut_ptr());
        let rc = av::ffi::av_hwframe_transfer_data(sw_frame.as_mut_ptr(), frame.as_ptr(), 0);
        if rc == 0 {
            let _ = av::ffi::av_frame_copy_props(sw_frame.as_mut_ptr(), frame.as_ptr());
        }
        rc
    };
    if rc == 0 { Ok(()) } else { Err(rc) }
}

fn is_frame_corrupt(frame: &av::frame::Video) -> bool {
    unsafe {
        let raw = &*frame.as_ptr();
        (raw.flags & av::ffi::AV_FRAME_FLAG_CORRUPT) != 0 || raw.decode_error_flags != 0
    }
}

struct VideoPipeline {
    parameters: av::codec::Parameters,
    video_base: f64,
    decoder: av::decoder::Video,
    vaapi_attached: Option<String>,
    output: VideoOutput,
    frame: av::frame::Video,
    sw_frame: av::frame::Video,
    first_video_frame: bool,
}

impl VideoPipeline {
    fn open(
        parameters: av::codec::Parameters,
        video_base: f64,
        hw_decode: bool,
        control: &Arc<PlayerControl>,
    ) -> Result<Self> {
        let (decoder, vaapi_attached) = if hw_decode {
            match open_video_decoder(&parameters, true) {
                Ok(pair) => pair,
                Err(vaapi_err) => {
                    tracing::warn!(
                        "[media={:p}] VA-API video decoder open failed ({vaapi_err:#}); falling back to software decoder",
                        Arc::as_ptr(control)
                    );
                    open_video_decoder(&parameters, false).context("open software video decoder")?
                }
            }
        } else {
            open_video_decoder(&parameters, false).context("open software video decoder")?
        };
        tracing::info!(
            "[media={:p}] video_decoder={:p} vaapi_attached={vaapi_attached:?}",
            Arc::as_ptr(control),
            unsafe { decoder.as_ptr() }
        );
        Ok(Self {
            parameters,
            video_base,
            decoder,
            vaapi_attached,
            output: VideoOutput::default(),
            frame: av::frame::Video::empty(),
            sw_frame: av::frame::Video::empty(),
            first_video_frame: true,
        })
    }

    fn fallback_sw(
        &mut self,
        control: &Arc<PlayerControl>,
        stage: &str,
        err: impl std::fmt::Display,
    ) -> Result<()> {
        self.decoder = fallback_to_software_decoder(
            &self.parameters,
            control,
            &mut self.vaapi_attached,
            &mut self.first_video_frame,
            stage,
            err,
        )?;
        Ok(())
    }

    fn decode_packet(
        &mut self,
        packet: Option<&av::Packet>,
        options: &PlaybackOptions,
        control: &Arc<PlayerControl>,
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
                Err(error) if self.vaapi_attached.is_some() => {
                    self.fallback_sw(control, "send_packet", error)?;
                    if !eof && !retried_sw {
                        retried_sw = true;
                        continue 'packet;
                    }
                    break 'packet;
                }
                Err(error) => return Err(error).context("video send_packet"),
            };
            let mut received = 0;
            loop {
                match self.decoder.receive_frame(&mut self.frame) {
                    Ok(()) => {}
                    Err(av::Error::Eof) => break,
                    Err(av::Error::Other { errno }) if errno == libc::EAGAIN => break,
                    Err(av::Error::InvalidData) if !eof => {
                        control.recover_video("video decoder rejected compressed data");
                        received += 1;
                        continue;
                    }
                    Err(error) if self.vaapi_attached.is_some() => {
                        self.fallback_sw(control, "receive_frame", error)?;
                        if !eof && !retried_sw {
                            retried_sw = true;
                            continue 'packet;
                        }
                        break 'packet;
                    }
                    Err(error) => return Err(error).context("video receive_frame"),
                }
                if !self.process_received_frame(options, control)? {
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
            ensure!(received > 0, "Video decoder returned EAGAIN without output");
        }
        Ok(())
    }

    /// Returns `Ok(false)` when VA-API transfer failed and fell back to software decoding.
    fn process_received_frame(
        &mut self,
        options: &PlaybackOptions,
        control: &Arc<PlayerControl>,
    ) -> Result<bool> {
        let pts = self
            .frame
            .timestamp()
            .or_else(|| self.frame.pts())
            .map(|p| p as f64 * self.video_base);
        let is_key = self.frame.is_key();
        let frame_pts = self.frame.pts();

        let (active_frame, used_hw) = if self.frame.format() == av::format::Pixel::VAAPI {
            if let Err(transfer_rc) = transfer_vaapi_frame(&self.frame, &mut self.sw_frame) {
                if self.vaapi_attached.is_some() {
                    self.fallback_sw(
                        control,
                        "av_hwframe_transfer_data",
                        format!("error code {transfer_rc}"),
                    )?;
                    return Ok(false);
                }
                anyhow::bail!("VA-API hwframe transfer failed: {transfer_rc}");
            }
            (&self.sw_frame, true)
        } else {
            (&self.frame, false)
        };

        if self.first_video_frame {
            self.first_video_frame = false;
            control.shared.lock().unwrap().stats.hw_decoder = used_hw.then(|| "VA-API".to_owned());
            tracing::info!(
                "[media={:p}] first decoded video: {}x{} fmt={:?} hw={} pts={pts:?}",
                Arc::as_ptr(control),
                active_frame.width(),
                active_frame.height(),
                active_frame.format(),
                used_hw,
            );
        }

        if is_frame_corrupt(active_frame) {
            control.recover_video("decoded video frame flagged corrupt");
            if !is_key {
                return Ok(true);
            }
        } else if is_key && control.recovering_video.swap(false, Ordering::AcqRel) {
            control
                .shared
                .lock()
                .unwrap()
                .stats
                .waiting_for_video_keyframe = false;
            tracing::info!(
                "[media={:p}] video keyframe decoded: {}x{} pts={:?}",
                Arc::as_ptr(control),
                active_frame.width(),
                active_frame.height(),
                frame_pts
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
) -> Result<()> {
    let video = input
        .streams()
        .best(av::media::Type::Video)
        .context("media has no video stream")?;
    let video_index = video.index();
    let video_base: f64 = video.time_base().into();
    let parameters = video.parameters();
    let raw_parameters = unsafe { &*parameters.as_ptr() };
    tracing::info!(
        "[media={:p}] demux={:p} video_stream={video_index} codec={:?} parameters={}x{} extradata={} time_base={video_base}",
        Arc::as_ptr(control),
        unsafe { input.as_ptr() },
        parameters.id(),
        raw_parameters.width,
        raw_parameters.height,
        raw_parameters.extradata_size
    );
    let mut video_pipe = VideoPipeline::open(parameters, video_base, options.hw_decode, control)?;
    let audio = if options.audio {
        // Check MPEG-TS stream_type=0x83 BEFORE FFmpeg's `best(Audio)` because raw
        // PCM bytes can occasionally trigger a false-positive MP3 probe (codec=MP3,
        // tag=0x0083) while still carrying Xiaomi 0xFF-synced LPCM units.
        let is_mpegts = input.format().name().split(',').any(|n| n == "mpegts");
        input
            .streams()
            .find(|s| {
                let raw = unsafe { &*s.parameters().as_ptr() };
                is_mpegts && raw.codec_tag == 0x83
            })
            .map(|s| (s.index(), f64::from(s.time_base()), None))
            .or_else(|| {
                input
                    .streams()
                    .best(av::media::Type::Audio)
                    .map(|s| (s.index(), f64::from(s.time_base()), Some(s.parameters())))
            })
    } else {
        None
    };
    if options.audio && audio.is_none() {
        for s in input.streams() {
            let params = s.parameters();
            let raw = unsafe { &*params.as_ptr() };
            tracing::info!(
                "[media={:p}] stream index={} medium={:?} codec={:?} tag=0x{:04x}",
                Arc::as_ptr(control),
                s.index(),
                params.medium(),
                params.id(),
                raw.codec_tag
            );
        }
    }
    let (audio_tx, audio_rx) = audio_queue::channel(12);
    let audio_control = control.clone();
    let audio_device = options.audio_device.clone();
    let prefer_pulse = options.prefer_pulse;
    let audio_decoder = audio.as_ref().and_then(|(_, base, parameters)| {
        let Some(parameters) = parameters else {
            return Some(AudioTrack::RawPcm(RawPcmDecoder::new(
                audio_tx,
                control.clone(),
            )));
        };
        match AudioDecoder::new(parameters.clone(), *base, audio_tx, control.clone()) {
            Ok(decoder) => Some(AudioTrack::Ffmpeg(decoder)),
            Err(error) => {
                tracing::warn!(
                    "[media={:p}] Audio decoder open failed: {error:#}",
                    Arc::as_ptr(control)
                );
                control.audio_failed(format!("Audio decoder: {error:#}"));
                None
            }
        }
    });
    let audio_thread = audio_decoder.as_ref().map(|_| {
        std::thread::spawn(move || {
            if let Err(e) = audio_playback(&audio_rx, &audio_device, prefer_pulse, &audio_control) {
                audio_control.audio_failed(format!("Audio: {e:#}"));
            }
        })
    });
    let mut audio_guard = JoinGuard {
        decoder: audio_decoder,
        handle: audio_thread,
    };
    let mut packet = av::Packet::empty();
    while !control.stopped.load(Ordering::Acquire) {
        let eof = match packet.read(&mut input) {
            Ok(()) => false,
            Err(av::Error::Eof) => true,
            Err(e) => return Err(e).context("demux read_packet"),
        };
        if eof || packet.stream() == video_index {
            video_pipe.decode_packet((!eof).then_some(&packet), options, control)?;
        }
        if (eof
            || audio
                .as_ref()
                .is_some_and(|(index, _, _)| *index == packet.stream()))
            && let Some(track) = audio_guard.decoder.as_mut()
            && let Err(error) = track.decode_packet((!eof).then_some(&packet))
        {
            tracing::warn!(
                "[media={:p}] Audio decoder failed: {error:#}",
                Arc::as_ptr(control)
            );
            control.audio_failed(format!("Audio decoder: {error:#}"));
            audio_guard.decoder = None;
        }
        if eof {
            break;
        }
    }
    drop(audio_guard);
    Ok(())
}

#[derive(Default)]
struct VideoOutput {
    scaler: Option<(
        (av::format::Pixel, u32, u32),
        av::software::scaling::Context,
    )>,
    sink: Option<VirtualCamera>,
}

pub(super) fn copy_plane(
    dst: &mut Vec<u8>,
    src: &[u8],
    stride: usize,
    row_bytes: usize,
    rows: usize,
) {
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

fn write_packet_header(
    out: &mut Vec<u8>,
    width: u32,
    height: u32,
    format: VideoPixelFormat,
    full_range: bool,
    pts_seconds: f64,
) {
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.push(format as u8);
    out.push(u8::from(full_range));
    out.extend_from_slice(&[0u8; 2]);
    out.extend_from_slice(&pts_seconds.to_le_bytes());
}

fn pack_nv12(frame: &av::frame::Video, full_range: bool, pts_seconds: f64) -> Vec<u8> {
    let w = frame.width() as usize;
    let h = frame.height() as usize;
    let uv_h = h.div_ceil(2);
    let uv_row = w.div_ceil(2) * 2;
    let mut out = Vec::with_capacity(VIDEO_PACKET_HEADER_LEN + w * h + uv_row * uv_h);
    write_packet_header(
        &mut out,
        frame.width(),
        frame.height(),
        VideoPixelFormat::Nv12,
        full_range,
        pts_seconds,
    );
    copy_plane(&mut out, frame.data(0), frame.stride(0), w, h);
    copy_plane(&mut out, frame.data(1), frame.stride(1), uv_row, uv_h);
    out
}

pub(super) fn pack_yuv420p(
    frame: &av::frame::Video,
    full_range: bool,
    pts_seconds: f64,
) -> Vec<u8> {
    let w = frame.width() as usize;
    let h = frame.height() as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    let mut out = Vec::with_capacity(VIDEO_PACKET_HEADER_LEN + w * h + cw * ch * 2);
    write_packet_header(
        &mut out,
        frame.width(),
        frame.height(),
        VideoPixelFormat::Yuv420p,
        full_range,
        pts_seconds,
    );
    copy_plane(&mut out, frame.data(0), frame.stride(0), w, h);
    copy_plane(&mut out, frame.data(1), frame.stride(1), cw, ch);
    copy_plane(&mut out, frame.data(2), frame.stride(2), cw, ch);
    out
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
        let pts = pts.unwrap_or(0.0);

        let (pixel_format, packet) = match format {
            av::format::Pixel::NV12 => (VideoPixelFormat::Nv12, pack_nv12(frame, full_range, pts)),
            av::format::Pixel::YUV420P | av::format::Pixel::YUVJ420P => (
                VideoPixelFormat::Yuv420p,
                pack_yuv420p(frame, full_range, pts),
            ),
            _ => {
                let definition = (format, width, height);
                if self.scaler.as_ref().is_none_or(|(d, _)| *d != definition) {
                    self.scaler = Some((
                        definition,
                        av::software::scaling::Context::get(
                            format,
                            width,
                            height,
                            av::format::Pixel::YUV420P,
                            width,
                            height,
                            av::software::scaling::flag::Flags::BILINEAR,
                        )
                        .context("create video YUV420P converter")?,
                    ));
                }
                let mut yuv = av::frame::Video::empty();
                self.scaler
                    .as_mut()
                    .unwrap()
                    .1
                    .run(frame, &mut yuv)
                    .context("convert video frame to YUV420P")?;
                (
                    VideoPixelFormat::Yuv420p,
                    pack_yuv420p(&yuv, full_range, pts),
                )
            }
        };

        if let Some(name) = &options.virtual_camera {
            if self
                .sink
                .as_ref()
                .is_none_or(|s| s.width != width || s.height != height)
            {
                self.sink = None;
                self.sink = Some(VirtualCamera::new(name, width, height, pixel_format)?);
            }
            self.sink
                .as_ref()
                .unwrap()
                .write(pixel_format, &packet[VIDEO_PACKET_HEADER_LEN..]);
        }

        let mut shared = control.shared.lock().unwrap();
        // Live mirroring keeps a short 3-frame ring so latency stays minimal and audio
        // hiccups/volume adjustments can never stall or back up video presentation.
        while shared.frames.len() >= 3 {
            shared.frames.pop_front();
            shared.stats.dropped_video_frames += 1;
        }
        shared.frames.push_back(VideoFrame {
            packet,
            #[cfg(test)]
            pts_seconds: pts,
        });
        shared.stats.decoded_frames += 1;
        shared.stats.width = width;
        shared.stats.height = height;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_plane_strips_row_stride_padding() {
        let src = vec![
            1, 2, 3, 4, 99, 99, // row 0 (stride 6, width 4)
            5, 6, 7, 8, 99, 99, // row 1
        ];
        let mut dst = Vec::new();
        copy_plane(&mut dst, &src, 6, 4, 2);
        assert_eq!(dst, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn copy_plane_handles_odd_dimensions_and_short_buffers_without_panicking() {
        let short_plane = vec![
            10, 11, 12, 99, // row 0 (stride 4, width 3)
            20, // truncated row 1, missing row 2
        ];
        let mut dst = Vec::new();
        copy_plane(&mut dst, &short_plane, 4, 3, 3);
        assert_eq!(dst, vec![10, 11, 12, 20, 0, 0, 0, 0, 0]);

        let mut empty_dst = Vec::new();
        copy_plane(&mut empty_dst, &[], 8, 5, 3);
        assert_eq!(empty_dst, vec![0; 15]);
    }

    #[test]
    fn packet_header_matches_webgl_layout() {
        let mut buf = Vec::new();
        write_packet_header(&mut buf, 1200, 2668, VideoPixelFormat::Nv12, true, 1.25);
        assert_eq!(buf.len(), VIDEO_PACKET_HEADER_LEN);
        assert_eq!(u32::from_le_bytes(buf[0..4].try_into().unwrap()), 1200);
        assert_eq!(u32::from_le_bytes(buf[4..8].try_into().unwrap()), 2668);
        assert_eq!(buf[8], VideoPixelFormat::Nv12 as u8);
        assert_eq!(buf[9], 1);
        assert_eq!(&buf[10..12], &[0, 0]);
        assert_eq!(f64::from_le_bytes(buf[12..20].try_into().unwrap()), 1.25);
    }

    #[test]
    fn probe_vaapi_completes_safely() {
        let _ = probe_vaapi();
    }
}
