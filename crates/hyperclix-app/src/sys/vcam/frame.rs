//! One pagefile-backed NV12 frame shared with the system camera source.
//! The source owns creation in session 0. Only the requesting user and the
//! camera services can access the randomly named mapping and its mutex.
use super::OwnedHandle;
use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, WAIT_ABANDONED, WAIT_OBJECT_0},
        System::{
            Memory::{FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, UnmapViewOfFile},
            Threading::{ReleaseMutex, WaitForSingleObject},
        },
    },
    core::{Error, GUID, HSTRING, Result},
};

pub(super) const SOURCE_ID: GUID = GUID::from_u128(0xe676c947_36d5_44e7_b629_3479146d83ec);
pub(super) const SLOT_ID: GUID = GUID::from_u128(0x35ee95a8_00d7_4710_8f93_2868e107b54d);
pub(super) const SLOT_SIZE: GUID = GUID::from_u128(0x948f3499_6f93_4656_87d9_e2f49b4e98e7);
pub(super) const OWNER_SID: GUID = GUID::from_u128(0x8db00200_1d66_40d2_9c68_b37d36b2c841);
/// Shared-memory protocol version verified between `hyperclix-app` and `hyperclix_vcam.dll`.
/// v2 adds the trailing 4-byte active-streaming flag after the NV12 frame payload.
pub(super) const PROTOCOL_VERSION: u32 = 2;

#[derive(Clone, Copy)]
pub(super) struct FrameSpec {
    pub id: GUID,
    pub width: u32,
    pub height: u32,
}

impl FrameSpec {
    pub fn checked(id: GUID, width: u32, height: u32) -> Result<Self> {
        if [width, height]
            .iter()
            .any(|d| *d == 0 || *d > 4096 || !d.is_multiple_of(2))
        {
            return Err(E_INVALIDARG.into());
        }
        Ok(Self { id, width, height })
    }

    pub fn size(self) -> u64 {
        (u64::from(self.width) << 32) | u64::from(self.height)
    }

    pub fn bytes(self) -> usize {
        (self.width * self.height * 3 / 2) as usize
    }

    /// Section size: NV12 pixel data followed by a 4-byte little-endian streaming flag (`0`/`1`).
    pub fn section_bytes(self) -> usize {
        self.bytes() + size_of::<u32>()
    }

    pub fn names(self, scope: &str) -> (HSTRING, HSTRING) {
        let prefix = format!(r"{scope}\HyperClix.{:?}", self.id);
        (
            HSTRING::from(format!("{prefix}.NV12")),
            HSTRING::from(format!("{prefix}.Lock")),
        )
    }
}

pub(super) struct FrameMap {
    // Keep the section name open so the producer can attach after activation.
    _mapping: OwnedHandle,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    mutex: OwnedHandle,
    len: usize,
}

// SAFETY: `MapViewOfFile` returns a process-wide virtual address valid on any thread.
// Access to the mapped bytes requires `&mut self` and acquires the kernel mutex on the
// calling thread for the duration of the closure, so moving `FrameMap` across threads is sound.
unsafe impl Send for FrameMap {}

impl FrameMap {
    pub fn map(mapping: OwnedHandle, mutex: OwnedHandle, len: usize) -> Result<Self> {
        let view = unsafe { MapViewOfFile(mapping.raw(), FILE_MAP_WRITE, 0, 0, len) };
        if view.Value.is_null() {
            return Err(Error::from_thread());
        }
        Ok(Self {
            _mapping: mapping,
            view,
            mutex,
            len,
        })
    }

    pub fn access<T>(&mut self, timeout_ms: u32, f: impl FnOnce(&mut [u8]) -> T) -> Option<T> {
        let mutex = self.mutex.raw();
        if !matches!(
            unsafe { WaitForSingleObject(mutex, timeout_ms) },
            WAIT_OBJECT_0 | WAIT_ABANDONED
        ) {
            return None;
        }
        // All views of this pagefile region share the same kernel mutex.
        let frame = unsafe { std::slice::from_raw_parts_mut(self.view.Value.cast(), self.len) };
        let result = f(frame);
        unsafe {
            let _ = ReleaseMutex(mutex);
        }
        Some(result)
    }
}

impl Drop for FrameMap {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
        }
    }
}
