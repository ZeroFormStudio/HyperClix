//! Single-stream NV12 capture source loaded by Windows Camera Frame Server.
use super::{
    activation::{Live, attributes},
    frame::{FrameMap, FrameSpec},
};
use std::{
    ffi::c_void,
    ptr,
    sync::{Mutex, OnceLock},
};
use windows::{
    Win32::{
        Foundation::{E_NOTIMPL, E_POINTER, ERROR_SET_NOT_FOUND, S_OK},
        Media::{
            KernelStreaming::{
                IKsControl, IKsControl_Impl, KSCATEGORY_VIDEO_CAMERA, KSIDENTIFIER,
                PINNAME_VIDEO_CAPTURE,
            },
            MediaFoundation::*,
        },
        System::Com::StructuredStorage::PROPVARIANT,
    },
    core::{
        BOOL, ComObject, GUID, HRESULT, IUnknown, IUnknownImpl, Interface, Ref, Result, Weak,
        implement,
    },
};

const FPS: u32 = 30;
const DURATION: i64 = 10_000_000 / FPS as i64;

#[implement(IMFMediaSourceEx, IMFGetService, IKsControl, IMFSampleAllocatorControl)]
pub(super) struct CameraSource {
    events: IMFMediaEventQueue,
    presentation: IMFPresentationDescriptor,
    stream: ComObject<CameraStream>,
    _live: Live,
}

#[implement(IMFMediaStream2, IMFAsyncCallback)]
struct CameraStream {
    attributes: IMFAttributes,
    source: OnceLock<Weak<IMFMediaSource>>,
    events: IMFMediaEventQueue,
    descriptor: IMFStreamDescriptor,
    spec: FrameSpec,
    state: Mutex<StreamState>,
    _live: Live,
}

struct StreamState {
    spec: FrameSpec,
    shutdown: bool,
    running: bool,
    announced: bool,
    next_time: i64,
    slot: Option<FrameMap>,
}

impl StreamState {
    fn deactivate(&mut self) {
        if let Some(mut slot) = self.slot.take() {
            super::host::mark_inactive(&mut slot, self.spec);
        }
    }
}

impl Drop for StreamState {
    fn drop(&mut self) {
        self.deactivate();
    }
}

impl CameraSource {
    pub fn create(activation: &IMFAttributes) -> Result<IMFMediaSource> {
        let spec = super::host::spec(activation)?;
        let attrs = attributes()?;
        unsafe {
            activation.CopyAllItems(&attrs)?;
            attrs.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )?;
            attrs.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_CATEGORY,
                &KSCATEGORY_VIDEO_CAMERA,
            )?;
            let ty = MFCreateMediaType()?;
            ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            ty.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            ty.SetUINT64(&MF_MT_FRAME_SIZE, spec.size())?;
            ty.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(FPS) << 32) | 1)?;
            ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            ty.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            ty.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
            ty.SetUINT32(&MF_MT_DEFAULT_STRIDE, spec.width)?;
            ty.SetUINT32(&MF_MT_SAMPLE_SIZE, spec.bytes() as u32)?;
            let descriptor = MFCreateStreamDescriptor(0, &[Some(ty.clone())])?;
            descriptor.GetMediaTypeHandler()?.SetCurrentMediaType(&ty)?;
            descriptor.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
            descriptor.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
            descriptor.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
            descriptor.SetUINT32(
                &MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES,
                MFFrameSourceTypes_Color.0 as u32,
            )?;
            let presentation = MFCreatePresentationDescriptor(Some(&[Some(descriptor.clone())]))?;
            presentation.SelectStream(0)?;
            let stream = ComObject::new(CameraStream {
                attributes: attrs,
                source: OnceLock::new(),
                events: MFCreateEventQueue()?,
                descriptor,
                spec,
                state: Mutex::new(StreamState {
                    spec,
                    shutdown: false,
                    running: false,
                    announced: false,
                    next_time: 0,
                    slot: None,
                }),
                _live: Live::new(),
            });
            let source = ComObject::new(Self {
                events: MFCreateEventQueue()?,
                presentation,
                stream,
                _live: Live::new(),
            });
            let interface: IMFMediaSource = source.to_interface::<IMFMediaSourceEx>().cast()?;
            let _ = source.get().stream.get().source.set(interface.downgrade()?);
            Ok(interface)
        }
    }
}

// Both objects must implement their own event generator and queue.
macro_rules! event_generator {
    ($implementation:ty) => {
        impl IMFMediaEventGenerator_Impl for $implementation {
            fn GetEvent(
                &self,
                flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
            ) -> Result<IMFMediaEvent> {
                unsafe { self.events.GetEvent(flags.0) }
            }
            fn BeginGetEvent(
                &self,
                callback: Ref<IMFAsyncCallback>,
                state: Ref<IUnknown>,
            ) -> Result<()> {
                unsafe { self.events.BeginGetEvent(callback.ok()?, state.as_ref()) }
            }
            fn EndGetEvent(&self, result: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
                unsafe { self.events.EndGetEvent(result.ok()?) }
            }
            fn QueueEvent(
                &self,
                kind: u32,
                extended: *const GUID,
                status: HRESULT,
                value: *const PROPVARIANT,
            ) -> Result<()> {
                unsafe {
                    self.events
                        .QueueEventParamVar(kind, extended, status, value)
                }
            }
        }
    };
}
event_generator!(CameraSource_Impl);
event_generator!(CameraStream_Impl);

impl CameraStream {
    fn active(&self) -> Result<std::sync::MutexGuard<'_, StreamState>> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        Ok(state)
    }

    fn sample(&self, state: &mut StreamState, token: Option<IUnknown>) -> Result<IMFSample> {
        // Enumeration can activate a source under the caller's identity. Only
        // the Frame Server delivering samples should create the global section.
        let slot = match &mut state.slot {
            Some(slot) => slot,
            None => state
                .slot
                .insert(super::host::create_slot(&self.attributes, self.spec)?),
        };
        unsafe {
            let buffer = MFCreate2DMediaBuffer(
                self.spec.width,
                self.spec.height,
                MFVideoFormat_NV12.data1,
                false,
            )?;
            let plane: IMF2DBuffer = buffer.cast()?;
            let bytes = self.spec.bytes();
            slot.access(30, |frame| plane.ContiguousCopyFrom(&frame[..bytes]))
                .ok_or(MF_E_INVALIDREQUEST)??;
            buffer.SetCurrentLength(bytes as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(MFGetSystemTime())?;
            sample.SetSampleDuration(DURATION)?;
            if let Some(token) = token {
                sample.SetUnknown(&MFSampleExtension_Token, &token)?;
            }
            Ok(sample)
        }
    }
}

impl IMFMediaSource_Impl for CameraSource_Impl {
    fn GetCharacteristics(&self) -> Result<u32> {
        drop(self.stream.get().active()?);
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }

    fn CreatePresentationDescriptor(&self) -> Result<IMFPresentationDescriptor> {
        drop(self.stream.get().active()?);
        unsafe { self.presentation.Clone() }
    }

    fn Start(
        &self,
        presentation: Ref<IMFPresentationDescriptor>,
        format: *const GUID,
        position: *const PROPVARIANT,
    ) -> Result<()> {
        let stream = self.stream.get();
        let mut state = stream.active()?;
        unsafe {
            if !format.is_null() && *format != GUID::zeroed() {
                return Err(MF_E_UNSUPPORTED_TIME_FORMAT.into());
            }
            let mut selected = BOOL::default();
            let mut descriptor = None;
            presentation
                .ok()?
                .GetStreamDescriptorByIndex(0, &mut selected, &mut descriptor)?;
            if !selected.as_bool() || descriptor.ok_or(E_POINTER)?.GetStreamIdentifier()? != 0 {
                return Err(MF_E_INVALIDSTREAMNUMBER.into());
            }
            let event = if state.announced {
                MEUpdatedStream
            } else {
                MENewStream
            };
            self.events.QueueEventParamUnk(
                event.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &self.stream.to_interface::<IMFMediaStream2>(),
            )?;
            state.running = true;
            state.announced = true;
            state.next_time = 0;
            stream.events.QueueEventParamVar(
                MEStreamStarted.0 as u32,
                &GUID::zeroed(),
                S_OK,
                position,
            )?;
            self.events.QueueEventParamVar(
                MESourceStarted.0 as u32,
                &GUID::zeroed(),
                S_OK,
                position,
            )
        }
    }

    fn Stop(&self) -> Result<()> {
        let stream = self.stream.get();
        let mut state = stream.active()?;
        state.running = false;
        state.deactivate();
        unsafe {
            stream.events.QueueEventParamVar(
                MEStreamStopped.0 as u32,
                &GUID::zeroed(),
                S_OK,
                ptr::null(),
            )?;
            self.events.QueueEventParamVar(
                MESourceStopped.0 as u32,
                &GUID::zeroed(),
                S_OK,
                ptr::null(),
            )
        }
    }

    fn Pause(&self) -> Result<()> {
        Err(MF_E_INVALID_STATE_TRANSITION.into())
    }

    fn Shutdown(&self) -> Result<()> {
        let stream = self.stream.get();
        {
            let mut state = stream.active()?;
            state.shutdown = true;
            state.running = false;
            state.deactivate();
        }
        unsafe {
            stream.events.Shutdown()?;
            self.events.Shutdown()
        }
    }
}

impl IMFMediaSourceEx_Impl for CameraSource_Impl {
    fn GetSourceAttributes(&self) -> Result<IMFAttributes> {
        drop(self.stream.get().active()?);
        Ok(self.stream.get().attributes.clone())
    }
    fn GetStreamAttributes(&self, id: u32) -> Result<IMFAttributes> {
        if id != 0 {
            return Err(MF_E_INVALIDSTREAMNUMBER.into());
        }
        drop(self.stream.get().active()?);
        self.stream.get().descriptor.cast()
    }
    fn SetD3DManager(&self, _: Ref<IUnknown>) -> Result<()> {
        // All capture samples are Media Foundation system-memory buffers.
        Err(E_NOTIMPL.into())
    }
}

impl IMFMediaStream_Impl for CameraStream_Impl {
    fn GetMediaSource(&self) -> Result<IMFMediaSource> {
        drop(self.active()?);
        self.source
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| MF_E_SHUTDOWN.into())
    }
    fn GetStreamDescriptor(&self) -> Result<IMFStreamDescriptor> {
        drop(self.active()?);
        Ok(self.descriptor.clone())
    }
    fn RequestSample(&self, token: Ref<IUnknown>) -> Result<()> {
        let mut state = self.active()?;
        if !state.running {
            return Err(MF_E_INVALIDREQUEST.into());
        }
        let now = unsafe { MFGetSystemTime() };
        let at = state.next_time.max(now);
        state.next_time = at + DURATION;
        // A relative MF timer is in negative milliseconds. Do not sleep on a capture client.
        let delay = ((at - now) / 10_000).max(1);
        let callback = self.to_interface::<IMFAsyncCallback>();
        unsafe { MFScheduleWorkItem(&callback, token.as_ref(), -delay, None) }
    }
}

impl IMFAsyncCallback_Impl for CameraStream_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Invoke(&self, result: Ref<IMFAsyncResult>) -> Result<()> {
        let mut state = self.active()?;
        if !state.running {
            return Ok(());
        }
        let token = unsafe { result.ok()?.GetState().ok() };
        unsafe {
            match self.sample(&mut state, token) {
                Ok(sample) => self.events.QueueEventParamUnk(
                    MEMediaSample.0 as u32,
                    &GUID::zeroed(),
                    S_OK,
                    &sample,
                ),
                Err(err) => self.events.QueueEventParamVar(
                    MEError.0 as u32,
                    &GUID::zeroed(),
                    err.code(),
                    ptr::null(),
                ),
            }
        }
    }
}

impl IMFMediaStream2_Impl for CameraStream_Impl {
    fn SetStreamState(&self, value: MF_STREAM_STATE) -> Result<()> {
        let mut state = self.active()?;
        match value {
            MF_STREAM_STATE_RUNNING => {
                state.running = true;
                state.next_time = 0;
            }
            MF_STREAM_STATE_STOPPED => {
                state.running = false;
                state.deactivate();
            }
            _ => return Err(MF_E_INVALID_STATE_TRANSITION.into()),
        }
        Ok(())
    }
    fn GetStreamState(&self) -> Result<MF_STREAM_STATE> {
        Ok(if self.active()?.running {
            MF_STREAM_STATE_RUNNING
        } else {
            MF_STREAM_STATE_STOPPED
        })
    }
}

impl IMFSampleAllocatorControl_Impl for CameraSource_Impl {
    fn SetDefaultAllocator(&self, _: u32, _: Ref<IUnknown>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetAllocatorUsage(
        &self,
        id: u32,
        input: *mut u32,
        usage: *mut MFSampleAllocatorUsage,
    ) -> Result<()> {
        if id != 0 {
            return Err(MF_E_INVALIDSTREAMNUMBER.into());
        }
        if usage.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            if !input.is_null() {
                *input = 0;
            }
            *usage = MFSampleAllocatorUsage_UsesCustomAllocator;
        }
        Ok(())
    }
}

impl IMFGetService_Impl for CameraSource_Impl {
    fn GetService(&self, _: *const GUID, _: *const GUID, _: *mut *mut c_void) -> Result<()> {
        Err(MF_E_UNSUPPORTED_SERVICE.into())
    }
}

// This software-only stream advertises no hardware controls.
impl IKsControl_Impl for CameraSource_Impl {
    fn KsProperty(
        &self,
        _: *const KSIDENTIFIER,
        _: u32,
        _: *mut c_void,
        _: u32,
        _: *mut u32,
    ) -> Result<()> {
        Err(ERROR_SET_NOT_FOUND.to_hresult().into())
    }
    fn KsMethod(
        &self,
        _: *const KSIDENTIFIER,
        _: u32,
        _: *mut c_void,
        _: u32,
        _: *mut u32,
    ) -> Result<()> {
        Err(ERROR_SET_NOT_FOUND.to_hresult().into())
    }
    fn KsEvent(
        &self,
        _: *const KSIDENTIFIER,
        _: u32,
        _: *mut c_void,
        _: u32,
        _: *mut u32,
    ) -> Result<()> {
        Err(ERROR_SET_NOT_FOUND.to_hresult().into())
    }
}
