//! Linux PipeWire (`Video/Source`, `media.role=Camera`) and V4L2 loopback virtual camera output.
#[path = "v4l2.rs"]
mod v4l2;

pub(crate) use v4l2::{
    V4l2Device, list_devices as list_v4l2_devices, validate_device as validate_v4l2_device,
};

use crate::media::{DEFAULT_VIRTUAL_CAMERA_NAME, VirtualCameraTarget};
use anyhow::{Context, Result, anyhow};
use pipewire as pw;
use pw::{
    properties::properties,
    spa::{
        self,
        param::{
            ParamType,
            video::{VideoFormat, VideoInfoRaw},
        },
        pod::{ChoiceValue, Object, Pod, Property, Value, serialize::PodSerializer},
        utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Rectangle, SpaTypes},
    },
    stream::{Stream, StreamFlags, StreamRc, StreamState},
};
use std::{
    collections::BTreeSet,
    io::Cursor,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
};

const NODE_NAME_PREFIX: &str = "hyperclix-camera";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VcamFormat {
    Nv12,
    I420,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PwFormat {
    Bgra = 0,
    Rgba = 1,
    Nv12 = 2,
    I420 = 3,
}

impl PwFormat {
    fn from_raw(raw: u8) -> Self {
        match raw {
            0 => Self::Bgra,
            1 => Self::Rgba,
            2 => Self::Nv12,
            _ => Self::I420,
        }
    }

    fn from_video_format(fmt: VideoFormat) -> Option<Self> {
        match fmt {
            VideoFormat::BGRA => Some(Self::Bgra),
            VideoFormat::RGBA => Some(Self::Rgba),
            VideoFormat::NV12 => Some(Self::Nv12),
            VideoFormat::I420 => Some(Self::I420),
            _ => None,
        }
    }

    fn to_video_format(self) -> VideoFormat {
        match self {
            Self::Bgra => VideoFormat::BGRA,
            Self::Rgba => VideoFormat::RGBA,
            Self::Nv12 => VideoFormat::NV12,
            Self::I420 => VideoFormat::I420,
        }
    }

    fn is_rgb(self) -> bool {
        matches!(self, Self::Bgra | Self::Rgba)
    }

    fn stride(self, width: u32) -> u32 {
        match self {
            Self::Bgra | Self::Rgba => width.saturating_mul(4),
            Self::Nv12 | Self::I420 => width,
        }
    }

    fn frame_size(self, width: u32, height: u32) -> usize {
        match self {
            Self::Bgra | Self::Rgba => (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(4),
            Self::Nv12 | Self::I420 => yuv420_frame_size(width, height),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceFormat {
    Bgra,
    Nv12,
    I420,
}

enum PwCommand {
    Frame,
    Quit,
}

#[derive(Default)]
struct FrameSlot {
    format: Option<SourceFormat>,
    data: Vec<u8>,
}

struct NodeSlotGuard {
    slot: u32,
    node_name: String,
}

impl Drop for NodeSlotGuard {
    fn drop(&mut self) {
        // Releasing the lowest slot lets the next session reuse `hyperclix-camera`
        // so OBS and other clients automatically re-attach to the saved node.
        if let Some(set) = ACTIVE_SLOTS.get() {
            set.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.slot);
        }
    }
}

static ACTIVE_SLOTS: OnceLock<Mutex<BTreeSet<u32>>> = OnceLock::new();

fn acquire_node_slot() -> NodeSlotGuard {
    let set = ACTIVE_SLOTS.get_or_init(|| Mutex::new(BTreeSet::new()));
    let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
    let slot = (0u32..).find(|s| !guard.contains(s)).unwrap_or(0);
    guard.insert(slot);
    let node_name = if slot == 0 {
        NODE_NAME_PREFIX.to_owned()
    } else {
        format!("{NODE_NAME_PREFIX}-{}", slot + 1)
    };
    NodeSlotGuard { slot, node_name }
}

struct LoopInit {
    display_name: String,
    node_name: String,
    width: u32,
    height: u32,
    preferred_yuv: VcamFormat,
    streaming: Arc<AtomicBool>,
    negotiated: Arc<AtomicU8>,
    latest: Arc<Mutex<FrameSlot>>,
    on_demand: Option<tokio::sync::mpsc::UnboundedSender<bool>>,
    rx: pw::channel::Receiver<PwCommand>,
    ready_tx: mpsc::SyncSender<Result<()>>,
}

struct PipeWireCamera {
    streaming: Arc<AtomicBool>,
    negotiated: Arc<AtomicU8>,
    latest: Arc<Mutex<FrameSlot>>,
    tx: pw::channel::Sender<PwCommand>,
    thread: Option<JoinHandle<()>>,
    _slot: NodeSlotGuard,
}

impl PipeWireCamera {
    fn new(
        display_name: &str,
        width: u32,
        height: u32,
        preferred_yuv: VcamFormat,
        on_demand: Option<tokio::sync::mpsc::UnboundedSender<bool>>,
    ) -> Result<Self> {
        super::init_pipewire();
        let display_name = match display_name.trim() {
            "" => DEFAULT_VIRTUAL_CAMERA_NAME.to_owned(),
            other => other.to_owned(),
        };
        let slot = acquire_node_slot();
        let streaming = Arc::new(AtomicBool::new(false));
        let negotiated = Arc::new(AtomicU8::new(PwFormat::Bgra as u8));
        let latest = Arc::new(Mutex::new(FrameSlot::default()));
        let (tx, rx) = pw::channel::channel::<PwCommand>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);

        let init = LoopInit {
            display_name,
            node_name: slot.node_name.clone(),
            width,
            height,
            preferred_yuv,
            streaming: Arc::clone(&streaming),
            negotiated: Arc::clone(&negotiated),
            latest: Arc::clone(&latest),
            on_demand,
            rx,
            ready_tx,
        };
        let thread = thread::Builder::new()
            .name("hyperclix-pw-cam".into())
            .spawn(move || run_pw_loop(init))
            .context("spawn PipeWire virtual camera thread")?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                streaming,
                negotiated,
                latest,
                tx,
                thread: Some(thread),
                _slot: slot,
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!(
                    "PipeWire virtual camera thread exited unexpectedly"
                ))
            }
        }
    }

    fn clear(&self) {
        {
            let mut slot = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            slot.format = None;
            slot.data.clear();
        }
        if self.streaming.load(Ordering::Acquire) {
            let _ = self.tx.send(PwCommand::Frame);
        }
    }

    fn wants_bgra(&self) -> bool {
        self.streaming.load(Ordering::Acquire)
            && PwFormat::from_raw(self.negotiated.load(Ordering::Acquire)).is_rgb()
    }

    fn wants_yuv(&self) -> bool {
        self.streaming.load(Ordering::Acquire)
            && !PwFormat::from_raw(self.negotiated.load(Ordering::Acquire)).is_rgb()
    }

    fn write(&self, bgra: Option<&[u8]>, yuv: Option<(VcamFormat, &[u8])>) {
        if !self.streaming.load(Ordering::Acquire) {
            return;
        }
        let target = PwFormat::from_raw(self.negotiated.load(Ordering::Acquire));
        let (src_fmt, bytes) = if target.is_rgb() {
            let Some(bgra) = bgra else { return };
            (SourceFormat::Bgra, bgra)
        } else {
            let Some((fmt, yuv)) = yuv else { return };
            let src = match fmt {
                VcamFormat::Nv12 => SourceFormat::Nv12,
                VcamFormat::I420 => SourceFormat::I420,
            };
            (src, yuv)
        };
        {
            let mut slot = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            slot.format = Some(src_fmt);
            slot.data.clear();
            slot.data.extend_from_slice(bytes);
        }
        let _ = self.tx.send(PwCommand::Frame);
    }
}

impl Drop for PipeWireCamera {
    fn drop(&mut self) {
        let _ = self.tx.send(PwCommand::Quit);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

enum Backend {
    PipeWire(PipeWireCamera),
    V4l2(v4l2::V4l2Camera),
}

pub(crate) struct VirtualCamera {
    width: u32,
    height: u32,
    backend: Backend,
}

impl VirtualCamera {
    pub(crate) fn new(
        target: &VirtualCameraTarget,
        width: u32,
        height: u32,
        preferred_yuv: VcamFormat,
    ) -> Result<Self> {
        Self::new_with_demand(target, width, height, preferred_yuv, None)
    }

    pub(crate) fn new_with_demand(
        target: &VirtualCameraTarget,
        width: u32,
        height: u32,
        preferred_yuv: VcamFormat,
        on_demand: Option<tokio::sync::mpsc::UnboundedSender<bool>>,
    ) -> Result<Self> {
        let backend = match target {
            VirtualCameraTarget::Native { name } => Backend::PipeWire(PipeWireCamera::new(
                name,
                width,
                height,
                preferred_yuv,
                on_demand,
            )?),
            VirtualCameraTarget::V4l2 { device } => {
                Backend::V4l2(v4l2::V4l2Camera::new(device, width, height)?)
            }
        };
        Ok(Self {
            width,
            height,
            backend,
        })
    }

    pub(crate) fn clear(&mut self) {
        match &mut self.backend {
            Backend::PipeWire(cam) => cam.clear(),
            Backend::V4l2(_) => {}
        }
    }

    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    pub(crate) fn height(&self) -> u32 {
        self.height
    }

    pub(crate) fn wants_bgra(&self) -> bool {
        match &self.backend {
            Backend::PipeWire(cam) => cam.wants_bgra(),
            Backend::V4l2(_) => false,
        }
    }

    pub(crate) fn wants_yuv(&self) -> bool {
        match &self.backend {
            Backend::PipeWire(cam) => cam.wants_yuv(),
            Backend::V4l2(_) => true,
        }
    }

    pub(crate) fn write(&mut self, bgra: Option<&[u8]>, yuv: Option<(VcamFormat, &[u8])>) {
        match &mut self.backend {
            Backend::PipeWire(cam) => cam.write(bgra, yuv),
            Backend::V4l2(cam) => {
                if let Some((fmt, packed)) = yuv {
                    cam.write_yuv(fmt, packed);
                }
            }
        }
    }
}

fn run_pw_loop(init: LoopInit) {
    let streaming = Arc::clone(&init.streaming);
    let ready_tx = init.ready_tx.clone();
    if let Err(err) = run_pw_loop_inner(init) {
        let _ = ready_tx.send(Err(err));
    }
    streaming.store(false, Ordering::Release);
}

fn run_pw_loop_inner(init: LoopInit) -> Result<()> {
    let LoopInit {
        display_name,
        node_name,
        width,
        height,
        preferred_yuv,
        streaming,
        negotiated,
        latest,
        on_demand,
        rx,
        ready_tx,
    } = init;

    let mainloop = pw::main_loop::MainLoopRc::new(None).context("create PipeWire main loop")?;
    let context =
        pw::context::ContextRc::new(&mainloop, None).context("create PipeWire context")?;
    let core = context
        .connect_rc(None)
        .context("connect to PipeWire daemon")?;

    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Source",
        *pw::keys::MEDIA_ROLE => "Camera",
        *pw::keys::MEDIA_CLASS => "Video/Source",
        *pw::keys::NODE_NAME => node_name.as_str(),
        *pw::keys::NODE_DESCRIPTION => display_name.as_str(),
        *pw::keys::MEDIA_NAME => display_name.as_str(),
    };
    let stream =
        StreamRc::new(core, &display_name, props).context("create PipeWire video stream")?;
    let streaming_state = Arc::clone(&streaming);
    let negotiated_param = Arc::clone(&negotiated);
    let latest_proc = Arc::clone(&latest);

    let _listener = stream
        .add_local_listener_with_user_data(PwFormat::Bgra)
        .state_changed(move |stream, _fmt, old, new| {
            let active = matches!(new, StreamState::Streaming);
            let prev = streaming_state.swap(active, Ordering::AcqRel);
            tracing::debug!("virtual camera state {old:?} -> {new:?}");
            if prev != active
                && let Some(tx) = &on_demand
            {
                let _ = tx.send(active);
            }
            if active {
                let _ = stream.trigger_process();
            }
        })
        .param_changed(move |stream, negotiated_fmt, id, param| {
            if id != ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else {
                return;
            };
            let mut info = VideoInfoRaw::new();
            if info.parse(param).is_err() {
                return;
            }
            let Some(fmt) = PwFormat::from_video_format(info.format()) else {
                tracing::warn!(
                    "virtual camera negotiated unexpected format {:?}",
                    info.format()
                );
                return;
            };
            *negotiated_fmt = fmt;
            negotiated_param.store(fmt as u8, Ordering::Release);
            let buf_bytes = build_buffers_pod(width, height, fmt);
            if let Some(pod) = Pod::from_bytes(&buf_bytes)
                && let Err(err) = stream.update_params(&mut [pod])
            {
                tracing::warn!("virtual camera update_params failed: {err}");
            }
        })
        .process(move |stream, negotiated_fmt| {
            fill_next_buffer(stream, width, height, *negotiated_fmt, &latest_proc);
        })
        .register()
        .context("register PipeWire virtual camera listener")?;

    let formats = advertised_formats(preferred_yuv);
    let fmt_buffers: Vec<Vec<u8>> = formats
        .into_iter()
        .map(|fmt| build_enum_format_pod(width, height, fmt))
        .collect();
    let mut fmt_pods: Vec<&Pod> = fmt_buffers
        .iter()
        .map(|bytes| Pod::from_bytes(bytes).context("invalid PipeWire format pod"))
        .collect::<Result<_>>()?;
    stream
        .connect(
            Direction::Output,
            None,
            StreamFlags::DRIVER | StreamFlags::MAP_BUFFERS,
            &mut fmt_pods,
        )
        .context("connect PipeWire virtual camera stream")?;

    let mainloop_cmd = mainloop.clone();
    let _attached = rx.attach(mainloop.loop_(), move |cmd| match cmd {
        PwCommand::Frame => {
            let _ = stream.trigger_process();
        }
        PwCommand::Quit => {
            let _ = stream.disconnect();
            mainloop_cmd.quit();
        }
    });

    tracing::info!(
        node = %node_name,
        "PipeWire virtual camera '{display_name}' ready ({width}x{height})"
    );
    let _ = ready_tx.send(Ok(()));
    mainloop.run();
    tracing::info!("PipeWire virtual camera '{display_name}' stopped");
    Ok(())
}

fn advertised_formats(preferred_yuv: VcamFormat) -> [PwFormat; 4] {
    match preferred_yuv {
        VcamFormat::Nv12 => [
            PwFormat::Bgra,
            PwFormat::Rgba,
            PwFormat::Nv12,
            PwFormat::I420,
        ],
        VcamFormat::I420 => [
            PwFormat::Bgra,
            PwFormat::Rgba,
            PwFormat::I420,
            PwFormat::Nv12,
        ],
    }
}

fn fill_next_buffer(
    stream: &Stream,
    width: u32,
    height: u32,
    target_format: PwFormat,
    latest: &Mutex<FrameSlot>,
) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let datas = buffer.datas_mut();
    let Some(data) = datas.first_mut() else {
        return;
    };
    let frame_size = target_format.frame_size(width, height);
    let written = if let Some(dst) = data.data() {
        let len = frame_size.min(dst.len());
        let slot = latest.lock().unwrap_or_else(|e| e.into_inner());
        match (slot.format, target_format) {
            (Some(SourceFormat::Bgra), PwFormat::Bgra) if !slot.data.is_empty() => {
                let n = len.min(slot.data.len());
                dst[..n].copy_from_slice(&slot.data[..n]);
                n
            }
            (Some(SourceFormat::Bgra), PwFormat::Rgba) if !slot.data.is_empty() => {
                write_bgra_as_rgba(&mut dst[..len], &slot.data)
            }
            (Some(SourceFormat::Nv12), PwFormat::Nv12) if !slot.data.is_empty() => {
                write_yuv_frame(
                    &mut dst[..len],
                    &slot.data,
                    VcamFormat::Nv12,
                    VcamFormat::Nv12,
                    width,
                    height,
                )
            }
            (Some(SourceFormat::Nv12), PwFormat::I420) if !slot.data.is_empty() => {
                write_yuv_frame(
                    &mut dst[..len],
                    &slot.data,
                    VcamFormat::Nv12,
                    VcamFormat::I420,
                    width,
                    height,
                )
            }
            (Some(SourceFormat::I420), PwFormat::I420) if !slot.data.is_empty() => {
                write_yuv_frame(
                    &mut dst[..len],
                    &slot.data,
                    VcamFormat::I420,
                    VcamFormat::I420,
                    width,
                    height,
                )
            }
            (Some(SourceFormat::I420), PwFormat::Nv12) if !slot.data.is_empty() => {
                write_yuv_frame(
                    &mut dst[..len],
                    &slot.data,
                    VcamFormat::I420,
                    VcamFormat::Nv12,
                    width,
                    height,
                )
            }
            _ => {
                fill_black(&mut dst[..len], target_format, width, height);
                len
            }
        }
    } else {
        0
    };
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = target_format.stride(width) as i32;
    *chunk.size_mut() = written as u32;
}

fn yuv420_frame_size(width: u32, height: u32) -> usize {
    let w = width as usize;
    let h = height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    w * h + cw * ch * 2
}

fn fill_black(dst: &mut [u8], format: PwFormat, width: u32, height: u32) {
    match format {
        PwFormat::Bgra | PwFormat::Rgba => {
            for px in dst.as_chunks_mut::<4>().0 {
                *px = [0, 0, 0, 255];
            }
        }
        PwFormat::Nv12 | PwFormat::I420 => fill_black_yuv420(dst, width, height),
    }
}

fn fill_black_yuv420(dst: &mut [u8], width: u32, height: u32) {
    let y_len = ((width as usize) * (height as usize)).min(dst.len());
    dst[..y_len].fill(0);
    dst[y_len..].fill(128);
}

fn write_bgra_as_rgba(dst: &mut [u8], src: &[u8]) -> usize {
    let pixels = dst.len().min(src.len()) / 4;
    let bytes = pixels * 4;
    for (d, &[b, g, r, a]) in dst[..bytes]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src[..bytes].as_chunks::<4>().0)
    {
        *d = [r, g, b, a];
    }
    bytes
}

fn write_yuv_frame(
    dst: &mut [u8],
    src: &[u8],
    src_format: VcamFormat,
    dst_format: VcamFormat,
    width: u32,
    height: u32,
) -> usize {
    if src_format == dst_format {
        let len = dst.len().min(src.len());
        dst[..len].copy_from_slice(&src[..len]);
        return len;
    }

    let y_len = (width as usize) * (height as usize);
    let chroma_plane = (width as usize).div_ceil(2) * (height as usize).div_ceil(2);
    let total = y_len + chroma_plane * 2;
    if dst.len() < total || src.len() < total {
        fill_black_yuv420(dst, width, height);
        return dst.len();
    }

    dst[..y_len].copy_from_slice(&src[..y_len]);
    match (src_format, dst_format) {
        (VcamFormat::Nv12, VcamFormat::I420) => {
            let uv = &src[y_len..y_len + chroma_plane * 2];
            let (u_dst, v_dst) = dst[y_len..total].split_at_mut(chroma_plane);
            for (i, &[u, v]) in uv.as_chunks::<2>().0.iter().enumerate() {
                u_dst[i] = u;
                v_dst[i] = v;
            }
        }
        (VcamFormat::I420, VcamFormat::Nv12) => {
            let u_src = &src[y_len..y_len + chroma_plane];
            let v_src = &src[y_len + chroma_plane..total];
            let uv_dst = &mut dst[y_len..total];
            for i in 0..chroma_plane {
                uv_dst[i * 2] = u_src[i];
                uv_dst[i * 2 + 1] = v_src[i];
            }
        }
        _ => unreachable!(),
    }
    total
}

/// Advertise one scalar format per `EnumFormat` pod with discrete enumerated framerates,
/// matching real PipeWire V4L2/libcamera nodes and OBS Studio's `camera-portal` parser.
fn build_enum_format_pod(width: u32, height: u32, format: PwFormat) -> Vec<u8> {
    let object = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: vec![
            Property::new(
                spa::sys::SPA_FORMAT_mediaType,
                Value::Id(spa::utils::Id(spa::sys::SPA_MEDIA_TYPE_video)),
            ),
            Property::new(
                spa::sys::SPA_FORMAT_mediaSubtype,
                Value::Id(spa::utils::Id(spa::sys::SPA_MEDIA_SUBTYPE_raw)),
            ),
            Property::new(
                spa::sys::SPA_FORMAT_VIDEO_format,
                Value::Id(spa::utils::Id(format.to_video_format().as_raw())),
            ),
            Property::new(
                spa::sys::SPA_FORMAT_VIDEO_size,
                Value::Rectangle(Rectangle { width, height }),
            ),
            Property::new(
                spa::sys::SPA_FORMAT_VIDEO_framerate,
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: Fraction { num: 30, denom: 1 },
                        alternatives: vec![
                            Fraction { num: 30, denom: 1 },
                            Fraction { num: 60, denom: 1 },
                        ],
                    },
                ))),
            ),
        ],
    };
    serialize_pod(&Value::Object(object))
}

fn build_buffers_pod(width: u32, height: u32, format: PwFormat) -> Vec<u8> {
    let size = format.frame_size(width, height) as i32;
    let stride = format.stride(width) as i32;
    let data_types = (1 << spa::sys::SPA_DATA_MemPtr) | (1 << spa::sys::SPA_DATA_MemFd);
    let object = Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            Property::new(
                spa::sys::SPA_PARAM_BUFFERS_buffers,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: 4,
                        min: 2,
                        max: 8,
                    },
                ))),
            ),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_size, Value::Int(size)),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_stride, Value::Int(stride)),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_dataType, Value::Int(data_types)),
        ],
    };
    serialize_pod(&Value::Object(object))
}

fn serialize_pod(value: &Value) -> Vec<u8> {
    PodSerializer::serialize(Cursor::new(Vec::new()), value)
        .expect("serialize SPA pod")
        .0
        .into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw::spa::pod::deserialize::PodDeserializer;

    #[test]
    fn nv12_and_i420_roundtrip_without_swscale() {
        let nv12 = vec![10, 11, 12, 13, 14, 15, 16, 17, 100, 200, 101, 201];
        let mut i420 = vec![0u8; 12];
        let written = write_yuv_frame(&mut i420, &nv12, VcamFormat::Nv12, VcamFormat::I420, 4, 2);
        assert_eq!(written, 12);
        assert_eq!(
            i420,
            vec![10, 11, 12, 13, 14, 15, 16, 17, 100, 101, 200, 201]
        );

        let mut back = vec![0u8; 12];
        let written = write_yuv_frame(&mut back, &i420, VcamFormat::I420, VcamFormat::Nv12, 4, 2);
        assert_eq!(written, 12);
        assert_eq!(back, nv12);
    }

    #[test]
    fn bgra_to_rgba_swaps_red_and_blue() {
        let bgra = [10, 20, 30, 255, 40, 50, 60, 128];
        let mut rgba = [0u8; 8];
        assert_eq!(write_bgra_as_rgba(&mut rgba, &bgra), 8);
        assert_eq!(rgba, [30, 20, 10, 255, 60, 50, 40, 128]);
    }

    #[test]
    fn enum_format_pods_use_scalar_format_id_and_discrete_framerates() {
        for fmt in advertised_formats(VcamFormat::Nv12) {
            let bytes = build_enum_format_pod(1280, 720, fmt);
            assert!(Pod::from_bytes(&bytes).is_some());
            let (_, Value::Object(obj)) =
                PodDeserializer::deserialize_any_from(&bytes).expect("deserialize EnumFormat pod")
            else {
                panic!("expected SPA object pod");
            };
            let format_prop = obj
                .properties
                .iter()
                .find(|p| p.key == spa::sys::SPA_FORMAT_VIDEO_format)
                .expect("format property");
            assert!(
                matches!(
                    format_prop.value,
                    Value::Id(spa::utils::Id(id)) if id == fmt.to_video_format().as_raw()
                ),
                "OBS requires scalar SPA_TYPE_Id for SPA_FORMAT_VIDEO_format"
            );

            let fps_prop = obj
                .properties
                .iter()
                .find(|p| p.key == spa::sys::SPA_FORMAT_VIDEO_framerate)
                .expect("framerate property");
            match &fps_prop.value {
                Value::Choice(ChoiceValue::Fraction(Choice(_, ChoiceEnum::Enum { default, alternatives }))) => {
                    assert_eq!(*default, Fraction { num: 30, denom: 1 });
                    assert_eq!(
                        alternatives,
                        &vec![
                            Fraction { num: 30, denom: 1 },
                            Fraction { num: 60, denom: 1 },
                        ]
                    );
                }
                other => panic!("expected discrete Enum framerate, got {other:?}"),
            }

            let bufs = build_buffers_pod(1280, 720, fmt);
            assert!(Pod::from_bytes(&bufs).is_some());
        }
    }

    #[test]
    fn node_slot_reuses_primary_name_after_drop() {
        let first = acquire_node_slot();
        assert_eq!(first.node_name, "hyperclix-camera");
        let second = acquire_node_slot();
        assert_eq!(second.node_name, "hyperclix-camera-2");
        drop(first);
        let third = acquire_node_slot();
        assert_eq!(third.node_name, "hyperclix-camera");
    }

    #[test]
    #[ignore = "requires a running PipeWire daemon"]
    fn pipewire_virtual_camera_registers_live_node() {
        let cam = VirtualCamera::new(
            &VirtualCameraTarget::Native {
                name: "HyperClix Camera".into(),
            },
            1280,
            720,
            VcamFormat::Nv12,
        )
        .expect("start PipeWire virtual camera");
        std::thread::sleep(std::time::Duration::from_millis(800));
        drop(cam);
    }
}
