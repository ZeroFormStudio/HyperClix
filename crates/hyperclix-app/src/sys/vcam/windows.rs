//! Windows 11 session camera. Only the system Frame Server hosts the source DLL.
#[cfg(test)]
#[path = "activation.rs"]
mod activation;
#[path = "frame.rs"]
mod frame;
#[cfg(test)]
#[path = "host.rs"]
mod host;
#[path = "producer.rs"]
mod producer;
#[cfg(test)]
#[path = "source.rs"]
mod source;

use crate::{
    media::{DEFAULT_VIRTUAL_CAMERA_NAME, VirtualCameraTarget},
    sys::windows::{ComGuard, OwnedHandle},
};
use anyhow::{Context, Result, bail, ensure};
use frame::{FrameMap, FrameSpec, SOURCE_ID};
use std::{
    ffi::c_void,
    ptr,
    sync::{OnceLock, mpsc},
    thread,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, FreeLibrary},
        Media::MediaFoundation::*,
        System::{
            LibraryLoader::{
                GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
                LoadLibraryExW,
            },
            Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW},
        },
    },
    core::{GUID, HRESULT, HSTRING, Interface, PCWSTR, s, w},
};

type CreateCamera = unsafe extern "system" fn(
    MFVirtualCameraType,
    MFVirtualCameraLifetime,
    MFVirtualCameraAccess,
    PCWSTR,
    PCWSTR,
    *const GUID,
    u32,
    *mut *mut c_void,
) -> HRESULT;

// Importing this export statically would prevent even launching on Windows 10.
fn create_camera_fn() -> Option<CreateCamera> {
    static CREATE: OnceLock<Option<CreateCamera>> = OnceLock::new();
    *CREATE.get_or_init(|| unsafe {
        let module =
            LoadLibraryExW(w!("mfsensorgroup.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let Some(proc) = GetProcAddress(module, s!("MFCreateVirtualCamera")) else {
            let _ = FreeLibrary(module);
            return None;
        };
        // Keep the system module loaded for the lifetime of this function pointer.
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            CreateCamera,
        >(proc))
    })
}

type ProtocolVersionFn = unsafe extern "system" fn() -> u32;

enum SourceStatus {
    Ready,
    Missing,
    Outdated(Option<u32>),
}

fn registered_source_path() -> Option<String> {
    let key = HSTRING::from(format!(
        r"SOFTWARE\Classes\CLSID\{{{SOURCE_ID:?}}}\InprocServer32"
    ));
    let mut bytes = 0u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            None,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
        .ok()
        .ok()?;
    }
    if bytes < 2 {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            None,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
        .ok()
        .ok()?;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let path = String::from_utf16_lossy(&buf[..len]).trim().to_owned();
    (!path.is_empty()).then_some(path)
}

fn probe_source_protocol(path: &str) -> SourceStatus {
    if !std::path::Path::new(path).is_file() {
        return SourceStatus::Missing;
    }
    let wide = HSTRING::from(path);
    let Ok(module) = (unsafe {
        LoadLibraryExW(
            &wide,
            None,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    }) else {
        return SourceStatus::Missing;
    };
    let version = unsafe {
        GetProcAddress(module, s!("HyperClixVcamProtocolVersion")).map(|proc| {
            let get_version = std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                ProtocolVersionFn,
            >(proc);
            get_version()
        })
    };
    unsafe {
        let _ = FreeLibrary(module);
    }
    if version == Some(frame::PROTOCOL_VERSION) {
        SourceStatus::Ready
    } else {
        SourceStatus::Outdated(version)
    }
}

pub(crate) fn unavailable_reason() -> Option<&'static str> {
    if create_camera_fn().is_none() {
        return Some("camera.requiresWindows11");
    }
    let Some(dll_path) = registered_source_path() else {
        return Some("camera.sourceNotInstalled");
    };
    match probe_source_protocol(&dll_path) {
        SourceStatus::Ready => None,
        SourceStatus::Missing => Some("camera.sourceNotInstalled"),
        SourceStatus::Outdated(found) => {
            tracing::warn!(
                path = %dll_path,
                found_protocol = ?found,
                expected_protocol = frame::PROTOCOL_VERSION,
                "registered HyperClix virtual camera DLL is outdated; rebuild and reinstall hyperclix_vcam.dll"
            );
            Some("camera.sourceOutdated")
        }
    }
}

struct Foundation;

impl Foundation {
    fn start() -> windows::core::Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)? };
        Ok(Self)
    }
}

impl Drop for Foundation {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VcamFormat {
    Nv12,
    I420,
}

pub(crate) struct VirtualCamera {
    spec: FrameSpec,
    slot: Option<FrameMap>,
    stop: mpsc::Sender<()>,
    worker: Option<thread::JoinHandle<()>>,
}

impl VirtualCamera {
    pub(crate) fn new(
        target: &VirtualCameraTarget,
        width: u32,
        height: u32,
        preferred: VcamFormat,
    ) -> Result<Self> {
        Self::new_with_demand(target, width, height, preferred, None)
    }

    pub(crate) fn new_with_demand(
        target: &VirtualCameraTarget,
        width: u32,
        height: u32,
        _preferred: VcamFormat,
        on_demand: Option<tokio::sync::mpsc::UnboundedSender<bool>>,
    ) -> Result<Self> {
        let display_name = match target {
            VirtualCameraTarget::Native { name } => match name.trim() {
                "" => DEFAULT_VIRTUAL_CAMERA_NAME,
                other => other,
            },
            VirtualCameraTarget::V4l2 { .. } => {
                bail!("V4L2 virtual camera output is only supported on Linux")
            }
        };
        let name = display_name.to_owned();
        ensure!(
            !name.is_empty() && !name.contains('\0'),
            "invalid virtual camera name"
        );
        let spec = FrameSpec::checked(GUID::new()?, width, height)?;
        let (stop, quit) = mpsc::channel();
        let (ready, status) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("hyperclix-vcam".into())
            .spawn(move || {
                let mut ready = Some(ready);
                let result = (|| -> Result<()> {
                    let _com = ComGuard::enter_mta()?;
                    let _mf = Foundation::start()?;
                    let camera = start_camera(&name, spec)?;
                    let _ = ready.take().unwrap().send(Ok(()));
                    if let Some(tx) = on_demand {
                        let mut probe_slot: Option<FrameMap> = None;
                        let mut active = false;
                        let mut last_err: Option<HRESULT> = None;
                        loop {
                            match quit.recv_timeout(Duration::from_millis(150)) {
                                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                Err(mpsc::RecvTimeoutError::Timeout) => {}
                            }
                            let now_active = match probe_slot.as_mut() {
                                Some(slot) => match producer::poll_active(slot, spec) {
                                    Some(true) | None => true,
                                    Some(false) => {
                                        probe_slot = None;
                                        false
                                    }
                                },
                                None => match producer::open(spec, "Global") {
                                    Ok(mut slot) => {
                                        last_err = None;
                                        if producer::poll_active(&mut slot, spec) == Some(true) {
                                            probe_slot = Some(slot);
                                            true
                                        } else {
                                            false
                                        }
                                    }
                                    Err(err) if err.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {
                                        last_err = None;
                                        false
                                    }
                                    Err(err) => {
                                        if last_err != Some(err.code()) {
                                            last_err = Some(err.code());
                                            tracing::warn!(
                                                camera = %name,
                                                "cannot open virtual camera shared frame: {err}"
                                            );
                                        }
                                        false
                                    }
                                },
                            };
                            if now_active != active {
                                active = now_active;
                                tracing::info!(
                                    camera = %name,
                                    active,
                                    "Windows virtual camera client demand changed"
                                );
                                let _ = tx.send(active);
                            }
                        }
                    } else {
                        let _ = quit.recv();
                    }
                    unsafe {
                        let _ = camera.Stop();
                        let removed = camera.Remove();
                        camera.Shutdown()?;
                        removed?;
                    }
                    Ok(())
                })();
                if let Err(err) = result {
                    if let Some(tx) = ready {
                        let _ = tx.send(Err(err));
                    } else {
                        tracing::warn!("Virtual camera cleanup failed: {err:#}");
                    }
                }
            })?;
        // Construction and shutdown run on the decoder's blocking thread.
        status.recv().context("virtual camera worker exited")??;
        tracing::info!(width, height, "Media Foundation virtual camera ready");
        Ok(Self {
            spec,
            slot: None,
            stop,
            worker: Some(worker),
        })
    }

    pub(crate) fn clear(&mut self) {
        if let Some(slot) = &mut self.slot {
            producer::clear(slot, self.spec);
            if producer::poll_active(slot, self.spec) == Some(false) {
                self.slot = None;
            }
        }
    }

    pub(crate) fn width(&self) -> u32 {
        self.spec.width
    }
    pub(crate) fn height(&self) -> u32 {
        self.spec.height
    }

    pub(crate) fn wants_bgra(&self) -> bool {
        false
    }

    pub(crate) fn wants_yuv(&self) -> bool {
        true
    }

    pub(crate) fn write(&mut self, _bgra: Option<&[u8]>, yuv: Option<(VcamFormat, &[u8])>) {
        let Some((format, packed)) = yuv else {
            return;
        };
        if self.slot.is_none() {
            // The system creates the mapping only when it activates our source.
            match producer::open(self.spec, "Global") {
                Ok(slot) => self.slot = Some(slot),
                Err(err) if err.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return,
                Err(err) => {
                    tracing::error!("Cannot access virtual camera frame: {err}");
                    return;
                }
            }
        }
        if let Some(slot) = &mut self.slot
            && !producer::write_if_active(slot, self.spec, format, packed)
        {
            self.slot = None;
        }
    }
}

impl Drop for VirtualCamera {
    fn drop(&mut self) {
        self.slot = None;
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn start_camera(name: &str, spec: FrameSpec) -> Result<IMFVirtualCamera> {
    let create = create_camera_fn().context("virtual camera requires Windows 11")?;
    let name = HSTRING::from(name);
    let clsid = HSTRING::from(format!("{{{SOURCE_ID:?}}}"));
    let mut ptr = ptr::null_mut();
    unsafe {
        create(
            MFVirtualCameraType_SoftwareCameraSource,
            MFVirtualCameraLifetime_Session,
            MFVirtualCameraAccess_CurrentUser,
            PCWSTR(name.as_ptr()),
            PCWSTR(clsid.as_ptr()),
            ptr::null(),
            0,
            &mut ptr,
        )
        .ok()
        .context("MFCreateVirtualCamera")?;
        let camera = IMFVirtualCamera::from_raw(ptr);
        producer::configure(spec, &camera)?;
        if let Err(err) = camera.Start(None) {
            let _ = camera.Shutdown();
            return Err(err)
                .context("start virtual camera with the registered HyperClix media source");
        }
        Ok(camera)
    }
}

#[cfg(test)]
mod tests {
    use super::activation::DllGetClassObject;
    use super::*;
    use windows::{Win32::System::Com::IClassFactory, core::IUnknown};

    #[test]
    #[ignore = "requires Windows 11 and the installed HyperClix camera DLL"]
    fn windows_virtual_camera_round_trip() -> Result<()> {
        let _com = ComGuard::enter_mta()?;
        let _mf = Foundation::start()?;
        assert_eq!(unavailable_reason(), None);
        let spec = FrameSpec::checked(GUID::new()?, 1280, 720)?;
        let camera = start_camera("HyperClix Test Camera", spec)?;
        let result = read_camera(&camera, spec);
        unsafe {
            let _ = camera.Stop();
            let removed = camera.Remove();
            camera.Shutdown()?;
            removed?;
        }
        result
    }

    fn read_camera(camera: &IMFVirtualCamera, spec: FrameSpec) -> Result<()> {
        unsafe {
            let key = &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK;
            let mut link = vec![0u16; camera.GetStringLength(key)? as usize + 1];
            camera.GetString(key, &mut link, None)?;
            let attrs = activation::attributes()?;
            attrs.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )?;
            attrs.SetString(key, PCWSTR(link.as_ptr()))?;
            let source = MFCreateDeviceSource(&attrs).context("open virtual camera device")?;
            let reader = MFCreateSourceReaderFromMediaSource(&source, None)
                .context("create camera reader")?;
            let ty = reader.GetCurrentMediaType(0)?;
            ensure!(
                ty.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12,
                "expected NV12"
            );
            ensure!(
                ty.GetUINT64(&MF_MT_FRAME_SIZE)? == spec.size(),
                "incorrect frame size"
            );
            let mut input = vec![128; spec.bytes()];
            input[..spec.bytes() * 2 / 3].fill(89);
            let mut output = vec![0; spec.bytes()];
            let mut slot = None;
            let mut matched = false;
            for _ in 0..12 {
                let mut sample = None;
                let mut flags = 0;
                reader
                    .ReadSample(0, 0, None, Some(&mut flags), None, Some(&mut sample))
                    .context("read virtual camera frame")?;
                let Some(sample) = sample else {
                    continue;
                };
                let mapped = match &mut slot {
                    Some(mapped) => mapped,
                    None => slot.insert(
                        producer::open(spec, "Global").context("open Frame Server mapping")?,
                    ),
                };
                ensure!(
                    producer::poll_active(mapped, spec) == Some(true),
                    "Frame Server source did not report active streaming flag"
                );
                ensure!(
                    producer::write_if_active(mapped, spec, VcamFormat::Nv12, &input),
                    "Frame Server mapping unexpectedly became inactive"
                );
                let buffer: IMF2DBuffer = sample.GetBufferByIndex(0)?.cast()?;
                buffer.ContiguousCopyTo(&mut output)?;
                if output == input {
                    matched = true;
                    break;
                }
            }
            drop(reader);
            drop(source);
            ensure!(
                matched,
                "Frame Server did not return the published NV12 frame"
            );
            Ok(())
        }
    }

    #[test]
    fn camera_source_delivers_i420_and_nv12_as_timed_nv12() -> windows::core::Result<()> {
        let _com = ComGuard::enter_mta()?;
        let _mf = Foundation::start()?;
        assert_eq!(
            activation::HyperClixVcamProtocolVersion(),
            frame::PROTOCOL_VERSION
        );
        assert!(FrameSpec::checked(GUID::new()?, 3, 4).is_err());
        let spec = FrameSpec::checked(GUID::new()?, 640, 480)?;
        let mut raw = ptr::null_mut();
        unsafe {
            DllGetClassObject(&SOURCE_ID, &IClassFactory::IID, &mut raw).ok()?;
            let factory = IClassFactory::from_raw(raw);
            let activation: IMFActivate = factory.CreateInstance(None)?;
            producer::configure(spec, &activation)?;
            let source: IMFMediaSource = activation.ActivateObject()?;
            let reader = MFCreateSourceReaderFromMediaSource(&source, None)?;
            let ty = reader.GetCurrentMediaType(0)?;
            assert_eq!(ty.GetGUID(&MF_MT_SUBTYPE)?, MFVideoFormat_NV12);
            assert_eq!(ty.GetUINT64(&MF_MT_FRAME_SIZE)?, spec.size());
            let mut input = vec![44; spec.bytes()];
            let pixels = spec.bytes() * 2 / 3;
            input[pixels..pixels + pixels / 4].fill(96);
            input[pixels + pixels / 4..].fill(131);
            let mut output = vec![0; spec.bytes()];
            let mut last = 0;
            let mut seen_i420 = false;
            let mut producer = None;
            for _ in 0..8 {
                let mut sample = None;
                let mut flags = 0;
                reader
                    .ReadSample(0, 0, None, Some(&mut flags), None, Some(&mut sample))
                    .expect("read camera sample");
                let sample = sample.unwrap_or_else(|| panic!("missing sample, flags {flags:#x}"));
                assert!(sample.GetSampleTime()? > last);
                last = sample.GetSampleTime()?;
                let buffer: IMF2DBuffer = sample.GetBufferByIndex(0)?.cast()?;
                buffer.ContiguousCopyTo(&mut output)?;
                let mapped = match &mut producer {
                    Some(mapped) => mapped,
                    None => producer.insert(producer::open(spec, "Local")?),
                };
                assert_eq!(producer::poll_active(mapped, spec), Some(true));
                if !seen_i420 && output[0] == 44 {
                    assert!(output[..pixels].iter().all(|&v| v == 44));
                    assert!(
                        output[pixels..]
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .all(|p| *p == [96, 131])
                    );
                    seen_i420 = true;
                    input.fill(123);
                }
                if seen_i420 {
                    if output == input {
                        break;
                    }
                    assert!(producer::write_if_active(
                        mapped,
                        spec,
                        VcamFormat::Nv12,
                        &input
                    ));
                } else {
                    assert!(producer::write_if_active(
                        mapped,
                        spec,
                        VcamFormat::I420,
                        &input
                    ));
                }
            }
            assert!(seen_i420 && output == input);
            drop(reader);
            let mut producer = producer.expect("opened local frame slot");
            assert_eq!(producer::poll_active(&mut producer, spec), Some(false));
        }
        Ok(())
    }

    #[test]
    fn set_stream_state_toggles_active_streaming_flag() -> windows::core::Result<()> {
        let _com = ComGuard::enter_mta()?;
        let _mf = Foundation::start()?;
        let spec = FrameSpec::checked(GUID::new()?, 320, 240)?;
        let mut raw = ptr::null_mut();
        unsafe {
            DllGetClassObject(&SOURCE_ID, &IClassFactory::IID, &mut raw).ok()?;
            let factory = IClassFactory::from_raw(raw);
            let activation: IMFActivate = factory.CreateInstance(None)?;
            producer::configure(spec, &activation)?;
            let source: IMFMediaSource = activation.ActivateObject()?;
            let pd = source.CreatePresentationDescriptor()?;
            source.Start(&pd, ptr::null(), ptr::null())?;

            let mut stream: Option<IMFMediaStream2> = None;
            for _ in 0..4 {
                let ev = source.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))?;
                if ev.GetType()? == MENewStream.0 as u32 {
                    let unk: IUnknown = (&ev.GetValue()?).try_into()?;
                    stream = Some(unk.cast()?);
                    break;
                }
            }
            let stream = stream.expect("MENewStream event");
            let started = stream.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))?;
            assert_eq!(started.GetType()?, MEStreamStarted.0 as u32);

            stream.RequestSample(None)?;
            let sample_ev = stream.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))?;
            assert_eq!(sample_ev.GetType()?, MEMediaSample.0 as u32);

            let mut producer = producer::open(spec, "Local")?;
            assert_eq!(producer::poll_active(&mut producer, spec), Some(true));

            stream.SetStreamState(MF_STREAM_STATE_STOPPED)?;
            assert_eq!(producer::poll_active(&mut producer, spec), Some(false));

            stream.SetStreamState(MF_STREAM_STATE_RUNNING)?;
            stream.RequestSample(None)?;
            let resumed_ev = stream.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))?;
            assert_eq!(resumed_ev.GetType()?, MEMediaSample.0 as u32);
            assert_eq!(producer::poll_active(&mut producer, spec), Some(true));

            source.Shutdown()?;
            assert_eq!(producer::poll_active(&mut producer, spec), Some(false));
        }
        Ok(())
    }
}
