//! Native COM Shell Extension DLL (`IExplorerCommand`) for Windows 10/11 File Explorer.
//! No GPUI, FFmpeg, or Tokio runtime is linked into this library.
#![cfg(target_os = "windows")]

mod command;
mod protocol;

use command::{CLSID_HYPERCLIX_SEND, Live, create_root, lock_server, object_count, set_dll_module};
use std::{ffi::c_void, ptr};
use windows::{
    Win32::{
        Foundation::{
            CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_POINTER, HMODULE, S_FALSE, S_OK,
        },
        System::Com::{IClassFactory, IClassFactory_Impl},
    },
    core::{BOOL, GUID, HRESULT, IUnknown, Interface, Ref, Result, implement},
};

const DLL_PROCESS_ATTACH: u32 = 1;

#[unsafe(no_mangle)]
extern "system" fn DllMain(module: HMODULE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        set_dll_module(module);
    }
    BOOL(1)
}

#[unsafe(no_mangle)]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    if object_count() == 0 { S_OK } else { S_FALSE }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn DllGetClassObject(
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
    if unsafe { *class } != CLSID_HYPERCLIX_SEND {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = ShellFactory { _live: Live::new() }.into();
    unsafe { factory.query(iid, out) }
}

#[implement(IClassFactory)]
struct ShellFactory {
    _live: Live,
}

impl IClassFactory_Impl for ShellFactory_Impl {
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
        let cmd = create_root();
        unsafe { cmd.query(iid, out).ok() }
    }

    fn LockServer(&self, lock: BOOL) -> Result<()> {
        lock_server(lock.as_bool());
        Ok(())
    }
}
