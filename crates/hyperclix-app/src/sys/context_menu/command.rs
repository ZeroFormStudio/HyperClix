//! Native COM `IExplorerCommand` + `IEnumExplorerCommand` implementation for Windows Explorer.
use super::protocol::{
    CLSID_U128, COPYDATA_ACTIVATE, COPYDATA_SEND_FILES, INSTANCE_WINDOW_CLASS, MenuSnapshot,
    STATE_REG_SUBKEY, STATE_REG_VALUE, encode_send_payload,
};
use std::{
    ffi::c_void,
    path::PathBuf,
    ptr,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::{
            E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, HMODULE, HWND,
            LPARAM, S_FALSE, S_OK, WPARAM,
        },
        Globalization::GetUserDefaultLocaleName,
        System::{
            Com::{CoTaskMemAlloc, CoTaskMemFree, IBindCtx},
            DataExchange::COPYDATASTRUCT,
            LibraryLoader::GetModuleFileNameW,
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
        },
        UI::{
            Shell::{
                ECF_DEFAULT, ECF_HASSUBCOMMANDS, ECS_DISABLED, ECS_ENABLED, ECS_HIDDEN,
                IEnumExplorerCommand, IEnumExplorerCommand_Impl, IExplorerCommand,
                IExplorerCommand_Impl, IObjectWithSelection, IObjectWithSelection_Impl,
                IShellItemArray, SIGDN_FILESYSPATH, ShellExecuteW,
            },
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, FindWindowExW, HWND_MESSAGE, SMTO_ABORTIFHUNG,
                SW_SHOWNORMAL, SendMessageTimeoutW, WM_COPYDATA,
            },
        },
    },
    core::{BOOL, GUID, HRESULT, Interface, PCWSTR, PWSTR, Ref, Result, implement, w},
};

pub(super) const CLSID_HYPERCLIX_SEND: GUID = GUID::from_u128(CLSID_U128);

static OBJECTS: AtomicUsize = AtomicUsize::new(0);
static DLL_MODULE: AtomicUsize = AtomicUsize::new(0);

pub(super) struct Live;

impl Live {
    pub(super) fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::Release);
    }
}

pub(super) fn object_count() -> usize {
    OBJECTS.load(Ordering::Acquire)
}

pub(super) fn lock_server(lock: bool) {
    if lock {
        OBJECTS.fetch_add(1, Ordering::Relaxed);
    } else {
        OBJECTS.fetch_sub(1, Ordering::Release);
    }
}

pub(super) fn set_dll_module(module: HMODULE) {
    DLL_MODULE.store(module.0 as usize, Ordering::Relaxed);
}

pub(super) fn create_root() -> IExplorerCommand {
    RootCommand {
        selection: Mutex::new(None),
        _live: Live::new(),
    }
    .into()
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn alloc_co_task_str(s: &str) -> Result<PWSTR> {
    let wide = wide_null(s);
    let bytes = wide.len() * std::mem::size_of::<u16>();
    let mem = unsafe { CoTaskMemAlloc(bytes) };
    if mem.is_null() {
        return Err(E_OUTOFMEMORY.into());
    }
    unsafe {
        ptr::copy_nonoverlapping(wide.as_ptr(), mem.cast::<u16>(), wide.len());
    }
    Ok(PWSTR(mem.cast::<u16>()))
}

fn system_locale_tag() -> String {
    let mut buf = [0u16; 85];
    let len = unsafe { GetUserDefaultLocaleName(&mut buf) };
    if len > 1 {
        String::from_utf16_lossy(&buf[..(len as usize - 1)])
    } else {
        String::new()
    }
}

fn read_registry_state() -> Option<MenuSnapshot> {
    let subkey = wide_null(STATE_REG_SUBKEY);
    let value = wide_null(STATE_REG_VALUE);
    let mut bytes = 0u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
    };
    if status.is_err() || bytes < 2 {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if status.is_err() {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let text = String::from_utf16_lossy(&buf[..end]);
    MenuSnapshot::decode(&text)
}

fn dll_path() -> Option<PathBuf> {
    let raw = DLL_MODULE.load(Ordering::Relaxed);
    if raw == 0 {
        return None;
    }
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetModuleFileNameW(Some(HMODULE(raw as *mut c_void)), &mut buf) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

fn resolve_exe_path(snap: &MenuSnapshot) -> Option<PathBuf> {
    if !snap.exe_path.is_empty() {
        let p = PathBuf::from(&snap.exe_path);
        if p.is_file() {
            return Some(p);
        }
    }
    let dir = dll_path()?.parent()?.to_path_buf();
    for name in ["hyperclix.exe", "hyperclix-app.exe"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(parent) = dir.parent() {
        for name in ["hyperclix.exe", "hyperclix-app.exe"] {
            let candidate = parent.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn load_snapshot() -> MenuSnapshot {
    let mut fallback = MenuSnapshot::defaults_for_locale(&system_locale_tag());
    if let Some(stored) = read_registry_state() {
        if !stored.exe_path.is_empty() {
            fallback.exe_path = stored.exe_path;
        }
        if !stored.root_title.is_empty() {
            fallback.root_title = stored.root_title;
        }
        if !stored.open_label.is_empty() {
            fallback.open_label = stored.open_label;
        }
        if !stored.empty_label.is_empty() {
            fallback.empty_label = stored.empty_label;
        }
        fallback.targets = stored.targets;
    }
    fallback
}

fn find_instance_window() -> Option<HWND> {
    let class = wide_null(INSTANCE_WINDOW_CLASS);
    unsafe {
        FindWindowExW(
            Some(HWND_MESSAGE),
            None,
            PCWSTR(class.as_ptr()),
            PCWSTR::null(),
        )
    }
    .ok()
    .filter(|h| !h.is_invalid())
}

fn send_copydata(hwnd: HWND, kind: usize, payload: &[u8]) {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let cds = COPYDATASTRUCT {
        dwData: kind,
        cbData: payload.len() as u32,
        lpData: if payload.is_empty() {
            ptr::null_mut()
        } else {
            payload.as_ptr() as *mut c_void
        },
    };
    let mut _res = 0usize;
    unsafe {
        let _ = SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&cds as *const COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG,
            3000,
            Some(&mut _res),
        );
    }
}

fn collect_regular_files(items: &IShellItemArray) -> Vec<PathBuf> {
    let Ok(count) = (unsafe { items.GetCount() }) else {
        return Vec::new();
    };
    let mut files = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let Ok(item) = (unsafe { items.GetItemAt(idx) }) else {
            continue;
        };
        let Ok(raw_path) = (unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }) else {
            continue;
        };
        let path_str = unsafe { raw_path.to_string() }.ok();
        unsafe {
            CoTaskMemFree(Some(raw_path.0.cast()));
        }
        if let Some(s) = path_str {
            let p = PathBuf::from(s);
            if p.is_file() {
                files.push(p);
            }
        }
    }
    files
}

fn has_regular_file(items: &IShellItemArray) -> bool {
    let Ok(count) = (unsafe { items.GetCount() }) else {
        return false;
    };
    for idx in 0..count {
        let Ok(item) = (unsafe { items.GetItemAt(idx) }) else {
            continue;
        };
        let Ok(raw_path) = (unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }) else {
            continue;
        };
        let is_file = unsafe { raw_path.to_string() }
            .ok()
            .is_some_and(|s| PathBuf::from(s).is_file());
        unsafe {
            CoTaskMemFree(Some(raw_path.0.cast()));
        }
        if is_file {
            return true;
        }
    }
    false
}

#[implement(IExplorerCommand, IObjectWithSelection)]
struct RootCommand {
    selection: Mutex<Option<IShellItemArray>>,
    _live: Live,
}

impl IObjectWithSelection_Impl for RootCommand_Impl {
    fn SetSelection(&self, psia: Ref<IShellItemArray>) -> Result<()> {
        *self.selection.lock().unwrap_or_else(|e| e.into_inner()) = psia.as_ref().cloned();
        Ok(())
    }

    fn GetSelection(&self, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        if riid.is_null() || ppv.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *ppv = ptr::null_mut();
        }
        let guard = self.selection.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sel) = guard.as_ref() else {
            return Err(E_NOINTERFACE.into());
        };
        unsafe { sel.query(riid, ppv).ok() }
    }
}

impl IExplorerCommand_Impl for RootCommand_Impl {
    fn GetTitle(&self, _psiitemarray: Ref<IShellItemArray>) -> Result<PWSTR> {
        let snap = load_snapshot();
        alloc_co_task_str(&snap.root_title)
    }

    fn GetIcon(&self, _psiitemarray: Ref<IShellItemArray>) -> Result<PWSTR> {
        let snap = load_snapshot();
        let source = resolve_exe_path(&snap).or_else(dll_path);
        let Some(path) = source else {
            return Err(E_NOTIMPL.into());
        };
        alloc_co_task_str(&format!("{},0", path.display()))
    }

    fn GetToolTip(&self, _psiitemarray: Ref<IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(CLSID_HYPERCLIX_SEND)
    }

    fn GetState(&self, psiitemarray: Ref<IShellItemArray>, _foktobeslow: BOOL) -> Result<u32> {
        let items = psiitemarray.as_ref().cloned().or_else(|| {
            self.selection
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        });
        if let Some(items) = items
            && !has_regular_file(&items)
        {
            return Ok(ECS_HIDDEN.0 as u32);
        }
        Ok(ECS_ENABLED.0 as u32)
    }

    fn Invoke(&self, _psiitemarray: Ref<IShellItemArray>, _pbc: Ref<IBindCtx>) -> Result<()> {
        Ok(())
    }

    fn GetFlags(&self) -> Result<u32> {
        Ok(ECF_HASSUBCOMMANDS.0 as u32)
    }

    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        let snap = load_snapshot();
        let running = find_instance_window().is_some();
        let selection = self
            .selection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut commands: Vec<IExplorerCommand> = Vec::new();

        if running && !snap.targets.is_empty() {
            for (idx, target) in snap.targets.into_iter().enumerate() {
                commands.push(
                    SubCommand {
                        index: idx as u128 + 1,
                        title: target.label,
                        enabled: target.enabled,
                        action: SubAction::Send {
                            session_id: target.session_id,
                        },
                        selection: Mutex::new(selection.clone()),
                        _live: Live::new(),
                    }
                    .into(),
                );
            }
        } else if running {
            commands.push(
                SubCommand {
                    index: 1,
                    title: snap.empty_label,
                    enabled: false,
                    action: SubAction::None,
                    selection: Mutex::new(None),
                    _live: Live::new(),
                }
                .into(),
            );
            commands.push(
                SubCommand {
                    index: 2,
                    title: snap.open_label,
                    enabled: true,
                    action: SubAction::Open,
                    selection: Mutex::new(None),
                    _live: Live::new(),
                }
                .into(),
            );
        } else {
            let exe = resolve_exe_path(&snap);
            commands.push(
                SubCommand {
                    index: 1,
                    title: snap.open_label,
                    enabled: exe.is_some(),
                    action: match exe {
                        Some(exe_path) => SubAction::Launch { exe_path },
                        None => SubAction::None,
                    },
                    selection: Mutex::new(None),
                    _live: Live::new(),
                }
                .into(),
            );
        }

        let enumerator: IEnumExplorerCommand = SubCommandEnum {
            commands,
            index: Mutex::new(0),
            _live: Live::new(),
        }
        .into();
        Ok(enumerator)
    }
}

enum SubAction {
    Send { session_id: String },
    Open,
    Launch { exe_path: PathBuf },
    None,
}

#[implement(IExplorerCommand, IObjectWithSelection)]
struct SubCommand {
    index: u128,
    title: String,
    enabled: bool,
    action: SubAction,
    selection: Mutex<Option<IShellItemArray>>,
    _live: Live,
}

impl IObjectWithSelection_Impl for SubCommand_Impl {
    fn SetSelection(&self, psia: Ref<IShellItemArray>) -> Result<()> {
        *self.selection.lock().unwrap_or_else(|e| e.into_inner()) = psia.as_ref().cloned();
        Ok(())
    }

    fn GetSelection(&self, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        if riid.is_null() || ppv.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *ppv = ptr::null_mut();
        }
        let guard = self.selection.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sel) = guard.as_ref() else {
            return Err(E_NOINTERFACE.into());
        };
        unsafe { sel.query(riid, ppv).ok() }
    }
}

impl IExplorerCommand_Impl for SubCommand_Impl {
    fn GetTitle(&self, _psiitemarray: Ref<IShellItemArray>) -> Result<PWSTR> {
        alloc_co_task_str(&self.title)
    }

    fn GetIcon(&self, _psiitemarray: Ref<IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetToolTip(&self, _psiitemarray: Ref<IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(GUID::from_u128(CLSID_U128 ^ self.index))
    }

    fn GetState(&self, _psiitemarray: Ref<IShellItemArray>, _foktobeslow: BOOL) -> Result<u32> {
        let state = if self.enabled {
            ECS_ENABLED
        } else {
            ECS_DISABLED
        };
        Ok(state.0 as u32)
    }

    fn Invoke(&self, psiitemarray: Ref<IShellItemArray>, _pbc: Ref<IBindCtx>) -> Result<()> {
        match &self.action {
            SubAction::Send { session_id } => {
                let items = psiitemarray.as_ref().cloned().or_else(|| {
                    self.selection
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                });
                let Some(items) = items else {
                    return Ok(());
                };
                let files = collect_regular_files(&items);
                if files.is_empty() {
                    return Ok(());
                }
                if let Some(hwnd) = find_instance_window() {
                    let payload = encode_send_payload(session_id, &files);
                    send_copydata(hwnd, COPYDATA_SEND_FILES, &payload);
                }
            }
            SubAction::Open => {
                if let Some(hwnd) = find_instance_window() {
                    send_copydata(hwnd, COPYDATA_ACTIVATE, &[]);
                }
            }
            SubAction::Launch { exe_path } => {
                let exe_w = wide_null(&exe_path.to_string_lossy());
                unsafe {
                    let _ = ShellExecuteW(
                        None,
                        w!("open"),
                        PCWSTR(exe_w.as_ptr()),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SW_SHOWNORMAL,
                    );
                }
            }
            SubAction::None => {}
        }
        Ok(())
    }

    fn GetFlags(&self) -> Result<u32> {
        Ok(ECF_DEFAULT.0 as u32)
    }

    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        Err(E_NOTIMPL.into())
    }
}

#[implement(IEnumExplorerCommand)]
struct SubCommandEnum {
    commands: Vec<IExplorerCommand>,
    index: Mutex<usize>,
    _live: Live,
}

impl IEnumExplorerCommand_Impl for SubCommandEnum_Impl {
    fn Next(
        &self,
        celt: u32,
        puicommand: *mut Option<IExplorerCommand>,
        pceltfetched: *mut u32,
    ) -> HRESULT {
        if puicommand.is_null() {
            return E_POINTER;
        }
        if celt > 1 && pceltfetched.is_null() {
            return E_INVALIDARG;
        }
        let mut cursor = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let mut fetched = 0u32;
        while fetched < celt && *cursor < self.commands.len() {
            let cmd = self.commands[*cursor].clone();
            unsafe {
                ptr::write(puicommand.add(fetched as usize), Some(cmd));
            }
            *cursor += 1;
            fetched += 1;
        }
        if !pceltfetched.is_null() {
            unsafe {
                *pceltfetched = fetched;
            }
        }
        if fetched == celt { S_OK } else { S_FALSE }
    }

    fn Skip(&self, celt: u32) -> Result<()> {
        let mut cursor = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let next = cursor.saturating_add(celt as usize);
        if next <= self.commands.len() {
            *cursor = next;
            Ok(())
        } else {
            *cursor = self.commands.len();
            Err(S_FALSE.into())
        }
    }

    fn Reset(&self) -> Result<()> {
        *self.index.lock().unwrap_or_else(|e| e.into_inner()) = 0;
        Ok(())
    }

    fn Clone(&self) -> Result<IEnumExplorerCommand> {
        let idx = *self.index.lock().unwrap_or_else(|e| e.into_inner());
        let clone: IEnumExplorerCommand = SubCommandEnum {
            commands: self.commands.clone(),
            index: Mutex::new(idx),
            _live: Live::new(),
        }
        .into();
        Ok(clone)
    }
}
