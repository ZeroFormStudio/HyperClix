//! COM entry points and Media Foundation activation for the Frame Server.
use super::{SOURCE_ID, source::CameraSource};
use std::{
    ffi::c_void,
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};
use windows::{
    Win32::{
        Foundation::{
            CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_NOTIMPL, E_POINTER, S_FALSE, S_OK,
        },
        Media::MediaFoundation::*,
        System::Com::{IClassFactory, IClassFactory_Impl, StructuredStorage::PROPVARIANT},
    },
    core::{BOOL, GUID, HRESULT, IUnknown, Interface, PCWSTR, PWSTR, Ref, Result, implement},
};

static OBJECTS: AtomicUsize = AtomicUsize::new(0);
pub(super) struct Live;

impl Live {
    pub fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::Release);
    }
}

#[unsafe(no_mangle)]
pub(super) extern "system" fn HyperClixVcamProtocolVersion() -> u32 {
    super::frame::PROTOCOL_VERSION
}

#[unsafe(no_mangle)]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    if OBJECTS.load(Ordering::Acquire) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "system" fn DllGetClassObject(
    class: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if class.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    unsafe {
        *out = ptr::null_mut();
    }
    if unsafe { *class } != SOURCE_ID {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = CameraFactory { _live: Live::new() }.into();
    unsafe { factory.query(iid, out) }
}

#[implement(IClassFactory)]
struct CameraFactory {
    _live: Live,
}

impl IClassFactory_Impl for CameraFactory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        if iid.is_null() || out.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *out = ptr::null_mut();
        }
        if !outer.is_null() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let activation: IMFActivate = Activation {
            attrs: attributes()?,
            _live: Live::new(),
        }
        .into();
        unsafe { activation.query(iid, out).ok() }
    }

    fn LockServer(&self, lock: BOOL) -> Result<()> {
        if lock.as_bool() {
            OBJECTS.fetch_add(1, Ordering::Relaxed);
        } else {
            OBJECTS.fetch_sub(1, Ordering::Release);
        }
        Ok(())
    }
}

pub(super) fn attributes() -> Result<IMFAttributes> {
    let mut attrs = None;
    unsafe { MFCreateAttributes(&mut attrs, 8)? };
    attrs.ok_or_else(|| E_POINTER.into())
}

#[implement(IMFActivate)]
struct Activation {
    attrs: IMFAttributes,
    _live: Live,
}

impl IMFActivate_Impl for Activation_Impl {
    fn ActivateObject(&self, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if iid.is_null() || out.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *out = ptr::null_mut();
        }
        let source = CameraSource::create(&self.attrs)?;
        unsafe { source.query(iid, out).ok() }
    }

    fn ShutdownObject(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn DetachObject(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

// IMFActivate inherits the full IMFAttributes interface. Delegate the attribute
// store to Media Foundation, preserving its COM ownership and buffer semantics.
macro_rules! attributes {
    ($($method:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(fn $method(&self, $($arg: $ty),*) -> Result<$ret> {
            unsafe { self.attrs.$method($($arg),*) }
        })*
    };
}

impl IMFAttributes_Impl for Activation_Impl {
    attributes! {
        GetItemType(key: *const GUID) -> MF_ATTRIBUTE_TYPE;
        CompareItem(key: *const GUID, value: *const PROPVARIANT) -> BOOL;
        GetUINT32(key: *const GUID) -> u32;
        GetUINT64(key: *const GUID) -> u64;
        GetDouble(key: *const GUID) -> f64;
        GetGUID(key: *const GUID) -> GUID;
        GetStringLength(key: *const GUID) -> u32;
        GetAllocatedString(key: *const GUID, value: *mut PWSTR, len: *mut u32) -> ();
        GetBlobSize(key: *const GUID) -> u32;
        GetAllocatedBlob(key: *const GUID, data: *mut *mut u8, size: *mut u32) -> ();
        SetItem(key: *const GUID, value: *const PROPVARIANT) -> ();
        DeleteItem(key: *const GUID) -> ();
        DeleteAllItems() -> ();
        SetUINT32(key: *const GUID, value: u32) -> ();
        SetUINT64(key: *const GUID, value: u64) -> ();
        SetDouble(key: *const GUID, value: f64) -> ();
        SetGUID(key: *const GUID, value: *const GUID) -> ();
        LockStore() -> ();
        UnlockStore() -> ();
        GetCount() -> u32;
    }

    fn GetItem(&self, key: *const GUID, value: *mut PROPVARIANT) -> Result<()> {
        unsafe { self.attrs.GetItem(key, Some(value)) }
    }
    fn GetItemByIndex(&self, index: u32, key: *mut GUID, value: *mut PROPVARIANT) -> Result<()> {
        unsafe { self.attrs.GetItemByIndex(index, key, Some(value)) }
    }
    fn Compare(&self, other: Ref<IMFAttributes>, kind: MF_ATTRIBUTES_MATCH_TYPE) -> Result<BOOL> {
        unsafe { self.attrs.Compare(other.ok()?, kind) }
    }
    fn CopyAllItems(&self, dst: Ref<IMFAttributes>) -> Result<()> {
        unsafe { self.attrs.CopyAllItems(dst.ok()?) }
    }
    fn SetUnknown(&self, key: *const GUID, value: Ref<IUnknown>) -> Result<()> {
        unsafe { self.attrs.SetUnknown(key, value.as_ref()) }
    }
    fn SetString(&self, key: *const GUID, value: &PCWSTR) -> Result<()> {
        unsafe { self.attrs.SetString(key, *value) }
    }
    fn GetString(&self, key: *const GUID, buf: PWSTR, size: u32, len: *mut u32) -> Result<()> {
        unsafe { (self.attrs.vtable().GetString)(self.attrs.as_raw(), key, buf, size, len).ok() }
    }
    fn GetBlob(&self, key: *const GUID, buf: *mut u8, size: u32, len: *mut u32) -> Result<()> {
        unsafe { (self.attrs.vtable().GetBlob)(self.attrs.as_raw(), key, buf, size, len).ok() }
    }
    fn SetBlob(&self, key: *const GUID, buf: *const u8, size: u32) -> Result<()> {
        unsafe { (self.attrs.vtable().SetBlob)(self.attrs.as_raw(), key, buf, size).ok() }
    }
    fn GetUnknown(&self, key: *const GUID, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        unsafe { (self.attrs.vtable().GetUnknown)(self.attrs.as_raw(), key, iid, out).ok() }
    }
}
