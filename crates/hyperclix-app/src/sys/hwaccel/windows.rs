//! Windows D3D11VA hardware video decoding backend for FFmpeg.
use ffmpeg_next as av;
use std::ffi::c_void;
use windows::{
    Win32::Graphics::{
        Direct3D11::{ID3D11Device, ID3D11DeviceContext},
        Dxgi::IDXGIDevice3,
    },
    core::Interface as _,
};

pub(crate) const BACKEND_NAME: &str = "D3D11VA";

/// Owns a reference to the per-decoder FFmpeg D3D11VA `AVHWDeviceContext` so teardown can
/// explicitly flush deferred D3D11 destruction and trim driver-cached graphics memory.
pub(crate) struct HwDevice {
    device: *mut av::ffi::AVBufferRef,
}

// SAFETY: `AVBufferRef` uses atomic refcounting and FFmpeg's D3D11VA device context serializes
// COM context access via `AVD3D11VADeviceContext::{lock, unlock}`.
unsafe impl Send for HwDevice {}

struct DeviceLockGuard {
    unlock: Option<unsafe extern "C" fn(*mut c_void)>,
    ctx: *mut c_void,
}

impl Drop for DeviceLockGuard {
    fn drop(&mut self) {
        if let Some(unlock) = self.unlock {
            unsafe { unlock(self.ctx) };
        }
    }
}

unsafe fn flush_and_trim_d3d11va(device_ref: *mut av::ffi::AVBufferRef) {
    let dev_ctx = unsafe { (*device_ref).data as *const av::ffi::AVHWDeviceContext };
    if dev_ctx.is_null() {
        return;
    }
    let dev_ctx = unsafe { &*dev_ctx };
    if dev_ctx.type_ != av::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA || dev_ctx.hwctx.is_null()
    {
        return;
    }
    let hwctx = unsafe { &*(dev_ctx.hwctx as *const av::ffi::AVD3D11VADeviceContext) };
    let _lock = hwctx.lock.map(|lock| {
        unsafe { lock(hwctx.lock_ctx) };
        DeviceLockGuard {
            unlock: hwctx.unlock,
            ctx: hwctx.lock_ctx,
        }
    });

    let raw_ctx: *mut c_void = hwctx.device_context.cast();
    if let Some(ctx) = unsafe { ID3D11DeviceContext::from_raw_borrowed(&raw_ctx) } {
        unsafe {
            ctx.ClearState();
            ctx.Flush();
        }
    }

    let raw_dev: *mut c_void = hwctx.device.cast();
    if let Some(dev) = unsafe { ID3D11Device::from_raw_borrowed(&raw_dev) }
        && let Ok(dxgi) = dev.cast::<IDXGIDevice3>()
    {
        unsafe { dxgi.Trim() };
    }
}

impl Drop for HwDevice {
    fn drop(&mut self) {
        if self.device.is_null() {
            return;
        }
        unsafe {
            flush_and_trim_d3d11va(self.device);
            av::ffi::av_buffer_unref(&mut self.device);
        }
    }
}

fn create_device() -> Option<(HwDevice, String)> {
    let mut device: *mut av::ffi::AVBufferRef = std::ptr::null_mut();
    let rc = unsafe {
        av::ffi::av_hwdevice_ctx_create(
            &mut device,
            av::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && !device.is_null() {
        return Some((HwDevice { device }, "Direct3D 11".into()));
    }
    None
}

/// Probe whether Windows D3D11VA hardware video decoding can be initialized on this host.
pub fn probe() -> Option<String> {
    let _ = av::init();
    let (device, label) = create_device()?;
    drop(device);
    Some(format!("{BACKEND_NAME} ({label})"))
}

unsafe extern "C" fn select_d3d11_format(
    _ctx: *mut av::ffi::AVCodecContext,
    pix_fmts: *const av::ffi::AVPixelFormat,
) -> av::ffi::AVPixelFormat {
    if pix_fmts.is_null() {
        return av::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
    }
    let mut cur = pix_fmts;
    let first = unsafe { *cur };
    while unsafe { *cur } != av::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
        if unsafe { *cur } == av::ffi::AVPixelFormat::AV_PIX_FMT_D3D11 {
            return av::ffi::AVPixelFormat::AV_PIX_FMT_D3D11;
        }
        cur = unsafe { cur.add(1) };
    }
    first
}

pub(crate) fn attach(context: &mut av::codec::context::Context) -> Option<(String, HwDevice)> {
    let (hw_dev, label) = create_device()?;
    unsafe {
        let raw = context.as_mut_ptr();
        let ctx_ref = av::ffi::av_buffer_ref(hw_dev.device);
        if ctx_ref.is_null() {
            return None;
        }
        (*raw).hw_device_ctx = ctx_ref;
        (*raw).get_format = Some(select_d3d11_format);
    }
    Some((label, hw_dev))
}

pub(crate) fn is_hw_frame(frame: &av::frame::Video) -> bool {
    frame.format() == av::format::Pixel::D3D11
}

pub(crate) fn transfer_to_sw(hw: &av::frame::Video, sw: &mut av::frame::Video) -> Result<(), i32> {
    let rc = unsafe {
        av::ffi::av_frame_unref(sw.as_mut_ptr());
        let rc = av::ffi::av_hwframe_transfer_data(sw.as_mut_ptr(), hw.as_ptr(), 0);
        if rc == 0 {
            let _ = av::ffi::av_frame_copy_props(sw.as_mut_ptr(), hw.as_ptr());
        }
        rc
    };
    if rc == 0 { Ok(()) } else { Err(rc) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_completes_safely() {
        let _ = probe();
    }
}
