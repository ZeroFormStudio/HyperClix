//! Shared Win32 resource lifetimes for dedicated desktop and media threads.
use std::marker::PhantomData;
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::Com::{
        COINIT, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
    },
};

/// A COM apartment must be released on the thread that entered it.
pub(super) struct ComGuard(PhantomData<*mut ()>);

impl ComGuard {
    fn enter(mode: COINIT) -> windows::core::Result<Self> {
        unsafe { CoInitializeEx(None, mode).ok()? };
        Ok(Self(PhantomData))
    }

    pub(super) fn enter_mta() -> windows::core::Result<Self> {
        Self::enter(COINIT_MULTITHREADED)
    }

    pub(super) fn enter_sta() -> windows::core::Result<Self> {
        Self::enter(COINIT_APARTMENTTHREADED)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// Send-safe RAII wrapper around a Win32 kernel synchronization `HANDLE`.
pub(super) struct OwnedHandle(isize);

impl OwnedHandle {
    pub(super) fn new(handle: HANDLE) -> Self {
        Self(handle.0 as isize)
    }

    pub(super) fn raw(&self) -> HANDLE {
        HANDLE(self.0 as *mut _)
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                let _ = CloseHandle(self.raw());
            }
            self.0 = 0;
        }
    }
}
