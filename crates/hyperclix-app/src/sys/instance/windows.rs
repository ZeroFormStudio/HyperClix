//! Windows single-instance lock, activation handoff, and `WM_COPYDATA` shell command receiver.
use super::{
    context_menu::{
        decode_send_payload,
        protocol::{COPYDATA_ACTIVATE, COPYDATA_SEND_FILES, INSTANCE_WINDOW_CLASS},
    },
    windows::OwnedHandle,
};
use crate::Lifecycle;
use anyhow::{Context, Result};
use std::{
    ffi::c_void,
    mem::size_of,
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::mpsc::UnboundedSender;
use windows::{
    Win32::{
        Foundation::{
            ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0,
            WPARAM,
        },
        System::{
            DataExchange::COPYDATASTRUCT,
            LibraryLoader::GetModuleHandleW,
            Threading::{
                CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent,
            },
        },
        UI::WindowsAndMessaging::{
            ASFW_ANY, AllowSetForegroundWindow, CREATESTRUCTW, ChangeWindowMessageFilterEx,
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
            GetWindowLongPtrW, HWND_MESSAGE, MSG, MSGFLT_ALLOW, MsgWaitForMultipleObjects,
            PM_REMOVE, PeekMessageW, QS_ALLINPUT, RegisterClassExW, SetWindowLongPtrW,
            TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_COPYDATA, WM_CREATE, WM_DESTROY,
            WNDCLASSEXW,
        },
    },
    core::PCWSTR,
};

const DEFAULT_MUTEX_NAME: &str = r"Local\io.hyperclix.App.SingleInstance";
const DEFAULT_ACTIVATE_EVENT: &str = r"Local\io.hyperclix.App.Activate";

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct Instance {
    stop_event: Arc<OwnedHandle>,
    watcher: Option<JoinHandle<()>>,
}

impl Instance {
    /// Acquire the per-session single-instance mutex; if another instance holds it,
    /// signal its activation event and return `Ok(None)`.
    pub async fn acquire(tx: UnboundedSender<Lifecycle>) -> Result<Option<Self>> {
        tokio::task::spawn_blocking(move || {
            Self::acquire_named(
                DEFAULT_MUTEX_NAME,
                DEFAULT_ACTIVATE_EVENT,
                INSTANCE_WINDOW_CLASS,
                tx,
            )
        })
        .await?
    }

    fn acquire_named(
        mutex_name: &str,
        event_name: &str,
        window_class: &str,
        tx: UnboundedSender<Lifecycle>,
    ) -> Result<Option<Self>> {
        let mutex_wide = wide_null(mutex_name);
        let event_wide = wide_null(event_name);

        let mutex_raw = unsafe { CreateMutexW(None, false, PCWSTR(mutex_wide.as_ptr())) }
            .context("create single-instance mutex")?;
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let mutex = OwnedHandle::new(mutex_raw);

        if already_exists {
            drop(mutex);
            unsafe {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
            }
            // Retry briefly in case the primary instance is still creating its named event.
            for _ in 0..10 {
                if let Ok(ev) =
                    unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event_wide.as_ptr())) }
                {
                    let ev = OwnedHandle::new(ev);
                    unsafe {
                        let _ = SetEvent(ev.raw());
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            return Ok(None);
        }

        let activate_raw = unsafe { CreateEventW(None, false, false, PCWSTR(event_wide.as_ptr())) }
            .context("create single-instance activation event")?;
        let activate_event = OwnedHandle::new(activate_raw);

        let stop_raw = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .context("create single-instance stop event")?;
        let stop_event = Arc::new(OwnedHandle::new(stop_raw));
        let stop_for_thread = Arc::clone(&stop_event);
        let class_owned = window_class.to_owned();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);

        // Keep mutex and stop_event alive inside the watcher thread so kernel handles
        // are never closed while MsgWaitForMultipleObjects is still referencing them.
        let watcher = thread::Builder::new()
            .name("hyperclix-instance".into())
            .spawn(move || {
                let _mutex_guard = mutex;
                let hwnd = create_message_window(&class_owned, tx.clone()).ok();
                let _ = ready_tx.send(());
                let handles = [stop_for_thread.raw(), activate_event.raw()];
                loop {
                    let signaled = unsafe {
                        MsgWaitForMultipleObjects(Some(&handles), false, INFINITE, QS_ALLINPUT)
                    };
                    if signaled == WAIT_OBJECT_0 {
                        break;
                    }
                    if signaled.0 == WAIT_OBJECT_0.0 + 1 {
                        if tx.send(Lifecycle::Open).is_err() {
                            break;
                        }
                    } else if signaled.0 == WAIT_OBJECT_0.0 + handles.len() as u32 {
                        let mut msg = MSG::default();
                        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                            unsafe {
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                        }
                    } else {
                        break;
                    }
                }
                if let Some(hwnd) = hwnd {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
            })
            .context("spawn single-instance activation thread")?;

        let _ = ready_rx.recv();

        Ok(Some(Self {
            stop_event,
            watcher: Some(watcher),
        }))
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop_event.raw());
        }
        if let Some(handle) = self.watcher.take() {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn_blocking(move || {
                    let _ = handle.join();
                });
            } else {
                let _ = handle.join();
            }
        }
    }
}

fn create_message_window(class_name: &str, tx: UnboundedSender<Lifecycle>) -> Result<HWND> {
    let hmodule = unsafe { GetModuleHandleW(None) }.context("GetModuleHandleW")?;
    let hinstance = HINSTANCE(hmodule.0);
    let class_wide = wide_null(class_name);
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(instance_wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_wide.as_ptr()),
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    let data_ptr = Box::into_raw(Box::new(tx));
    let hwnd = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_wide.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            Some(data_ptr as *const c_void),
        )
    } {
        Ok(hwnd) => hwnd,
        Err(err) => {
            unsafe {
                drop(Box::from_raw(data_ptr));
            }
            return Err(err).context("CreateWindowExW for single-instance handoff");
        }
    };
    unsafe {
        let _ = ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, None);
    }
    Ok(hwnd)
}

unsafe extern "system" fn instance_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = lparam.0 as *const CREATESTRUCTW;
        if !cs.is_null() {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
            }
        }
        return LRESULT(0);
    }

    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut UnboundedSender<Lifecycle>;
    if !ptr.is_null() {
        if msg == WM_COPYDATA {
            let cds = lparam.0 as *const COPYDATASTRUCT;
            if !cds.is_null() {
                let tx = unsafe { &*ptr };
                let kind = unsafe { (*cds).dwData };
                if kind == COPYDATA_ACTIVATE {
                    let _ = tx.send(Lifecycle::Open);
                    return LRESULT(1);
                }
                if kind == COPYDATA_SEND_FILES {
                    let len = unsafe { (*cds).cbData } as usize;
                    let data = unsafe { (*cds).lpData };
                    if len > 0 && !data.is_null() {
                        let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) };
                        if let Some((session_id, paths)) = decode_send_payload(bytes) {
                            let _ = tx.send(Lifecycle::SendFiles { session_id, paths });
                            return LRESULT(1);
                        }
                    }
                }
            }
            return LRESULT(0);
        }
        if msg == WM_DESTROY {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            return LRESULT(0);
        }
    }

    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::context_menu::protocol::encode_send_payload;
    use std::path::PathBuf;
    use tokio::time::{Duration, timeout};
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
    };

    #[tokio::test]
    async fn second_instance_activates_first_via_named_event_and_copydata() -> Result<()> {
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let mutex = format!(r"Local\io.hyperclix.Test.{suffix}.Mutex");
        let event = format!(r"Local\io.hyperclix.Test.{suffix}.Activate");
        let class = format!("HyperClixTestInstance.{suffix}");

        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();

        let first = Instance::acquire_named(&mutex, &event, &class, tx1)?
            .expect("first instance must acquire mutex");
        assert!(
            Instance::acquire_named(&mutex, &event, &class, tx2)?.is_none(),
            "second instance must hand off to primary"
        );
        assert_eq!(
            timeout(Duration::from_secs(2), rx1.recv()).await?,
            Some(Lifecycle::Open)
        );

        let class_w = wide_null(&class);
        let hwnd = unsafe {
            FindWindowExW(
                Some(HWND_MESSAGE),
                None,
                PCWSTR(class_w.as_ptr()),
                PCWSTR::null(),
            )?
        };
        let files = vec![PathBuf::from(r"C:\Temp\demo.txt")];
        let payload = encode_send_payload("sess-9", &files);
        let cds = COPYDATASTRUCT {
            dwData: COPYDATA_SEND_FILES,
            cbData: payload.len() as u32,
            lpData: payload.as_ptr() as *mut c_void,
        };
        let mut out = 0usize;
        unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_COPYDATA,
                WPARAM(0),
                LPARAM(&cds as *const COPYDATASTRUCT as isize),
                SMTO_ABORTIFHUNG,
                2000,
                Some(&mut out),
            );
        }
        assert_eq!(
            timeout(Duration::from_secs(2), rx1.recv()).await?,
            Some(Lifecycle::SendFiles {
                session_id: "sess-9".into(),
                paths: files,
            })
        );
        drop(first);
        Ok(())
    }
}
