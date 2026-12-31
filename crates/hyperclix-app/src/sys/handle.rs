use windows::Win32::Foundation::{CloseHandle, HANDLE};

/// Send-safe RAII wrapper around a Win32 kernel synchronization `HANDLE`.
pub(crate) struct OwnedHandle(isize);

impl OwnedHandle {
    pub(crate) fn new(handle: HANDLE) -> Self {
        Self(handle.0 as isize)
    }

    pub(crate) fn raw(&self) -> HANDLE {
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
