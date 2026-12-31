//! Shared Win32 resource lifetimes for dedicated desktop and media threads.
use std::marker::PhantomData;
use windows::Win32::System::Com::{
    COINIT, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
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

#[path = "handle.rs"]
mod handle;
pub(crate) use handle::OwnedHandle;
