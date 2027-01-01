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
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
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

pub(crate) fn unavailable_reason() -> Option<&'static str> {
    if create_camera_fn().is_none() {
        return Some("camera.requiresWindows11");
    }
    let key = HSTRING::from(format!(
        r"SOFTWARE\Classes\CLSID\{{{SOURCE_ID:?}}}\InprocServer32"
    ));
    let registered = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            None,
            RRF_RT_REG_SZ,
            None,
            None,
            None,
        )
    };
    registered.is_err().then_some("camera.sourceNotInstalled")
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
                        loop {
                            match quit.recv_timeout(Duration::from_millis(150)) {
                                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                Err(mpsc::RecvTimeoutError::Timeout) => {}
                            }
                            let now_active = match probe_slot.as_mut() {
                                Some(slot) => {
                                    if producer::is_active(slot, spec) {
                                        true
                                    } else {
                                        probe_slot = None;
                                        false
                                    }
                                }
                                None => match producer::open(spec, "Global") {
                                    Ok(mut slot) => {
                                        if producer::is_active(&mut slot, spec) {
                                            probe_slot = Some(slot);
                                            true
                                        } else {
                                            false
                                        }
                                    }
                                    Err(_) => false,
                                },
                            };
                            if now_active != active {
                                active = now_active;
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
            if !producer::is_active(slot, self.spec) {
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
        if let Some(slot) = &mut self.slot {
            if !producer::is_active(slot, self.spec) {
                self.slot = None;
                return;
            }
            producer::write(slot, self.spec, format, packed);
        }
    }
}

impl Drop for VirtualCamera {
    fn drop(&mut self) {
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
    use windows::Win32::System::Com::IClassFactory;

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
            for _ in 0..12 {
                let mut sample = None;
                let mut flags = 0;
                reader
                    .ReadSample(0, 0, None, Some(&mut flags), None, Some(&mut sample))
                    .context("read virtual camera frame")?;
                let mut slot =
                    producer::open(spec, "Global").context("open Frame Server mapping")?;
                producer::write(&mut slot, spec, VcamFormat::Nv12, &input);
                let Some(sample) = sample else {
                    continue;
                };
                let buffer: IMF2DBuffer = sample.GetBufferByIndex(0)?.cast()?;
                buffer.ContiguousCopyTo(&mut output)?;
                if output == input {
                    return Ok(());
                }
            }
            anyhow::bail!("Frame Server did not return the published NV12 frame")
        }
    }

    #[test]
    fn camera_source_delivers_i420_and_nv12_as_timed_nv12() -> windows::core::Result<()> {
        let _com = ComGuard::enter_mta()?;
        let _mf = Foundation::start()?;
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
                let mut producer = producer::open(spec, "Local")?;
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
                    producer::write(&mut producer, spec, VcamFormat::Nv12, &input);
                } else {
                    producer::write(&mut producer, spec, VcamFormat::I420, &input);
                }
            }
            assert!(seen_i420 && output == input);
            drop(reader);
        }
        Ok(())
    }
}
