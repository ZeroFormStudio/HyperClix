//! Windows toast notifications (WinRT `ToastNotificationManager`) and Explorer file reveal.
use super::{instance::Instance, window::MAIN_APP_ID, windows::ComGuard};
use crate::notify::ProgressNotice;
use anyhow::{Context, Result, anyhow, ensure};
use hyperclix_core::paths;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Once,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    thread::{self, JoinHandle},
};
use tokio::sync::{mpsc, oneshot};
use url::Url;
use windows::{
    Data::Xml::Dom::XmlDocument,
    Foundation::TypedEventHandler,
    UI::Notifications::{
        NotificationData, NotificationUpdateResult, ToastActivatedEventArgs,
        ToastDismissedEventArgs, ToastFailedEventArgs, ToastNotification, ToastNotificationManager,
        ToastNotifier,
    },
    Win32::{
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
            RegCreateKeyExW, RegSetValueExW,
        },
        UI::Shell::{
            ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems,
            SetCurrentProcessExplicitAppUserModelID,
        },
    },
    core::{HSTRING, IInspectable, Interface as _, PCWSTR, h},
};

const APP_DISPLAY_NAME: &str = "HyperClix";
const TOAST_GROUP: &str = "hyperclix";
const TOAST_ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/128x128.png");

static AUMID_INIT: Once = Once::new();

enum ToastKind {
    Text { body: String, incoming_call: bool },
    Progress(ProgressNotice),
}

enum Cmd {
    Emit {
        replace_id: Option<u32>,
        title: String,
        kind: ToastKind,
        actions: Vec<(String, String)>,
        reply: oneshot::Sender<Result<u32>>,
    },
    Close {
        id: u32,
        reply: oneshot::Sender<Result<()>>,
    },
    Done {
        id: u32,
        emitted: Arc<AtomicBool>,
    },
    Quit,
}

struct ActiveToast {
    toast: ToastNotification,
    emitted: Arc<AtomicBool>,
    seq: u32,
    is_progress: bool,
}

pub struct Backend {
    cmd_tx: std_mpsc::Sender<Cmd>,
    events: mpsc::UnboundedReceiver<(u32, Option<String>)>,
    thread: Option<JoinHandle<()>>,
}

impl Backend {
    pub async fn new(_instance: &Instance) -> Result<Self> {
        let (cmd_tx, cmd_rx) = std_mpsc::channel::<Cmd>();
        let (event_tx, events) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();

        let cmd_for_worker = cmd_tx.clone();
        let thread = thread::Builder::new()
            .name("hyperclix-notify".into())
            .spawn(move || run_toast_worker(cmd_for_worker, cmd_rx, event_tx, ready_tx))
            .context("spawn Windows notification thread")?;

        match ready_rx.await {
            Ok(Ok(())) => Ok(Self {
                cmd_tx,
                events,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = thread.join();
                })
                .await;
                Err(err)
            }
            Err(_) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = thread.join();
                })
                .await;
                Err(anyhow!("Windows notification thread exited unexpectedly"))
            }
        }
    }

    pub async fn show(
        &self,
        replace_id: Option<u32>,
        title: &str,
        body: &str,
        actions: &[&str],
        timeout: i32,
    ) -> Result<u32> {
        self.emit(
            replace_id,
            title.to_owned(),
            ToastKind::Text {
                body: body.to_owned(),
                incoming_call: timeout == 0,
            },
            actions,
        )
        .await
    }

    pub async fn show_progress(
        &self,
        replace_id: Option<u32>,
        notice: ProgressNotice,
        actions: &[&str],
    ) -> Result<u32> {
        let title = notice.title.clone();
        self.emit(replace_id, title, ToastKind::Progress(notice), actions)
            .await
    }

    async fn emit(
        &self,
        replace_id: Option<u32>,
        title: String,
        kind: ToastKind,
        actions: &[&str],
    ) -> Result<u32> {
        let pairs = actions
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[k, l]| (k.to_owned(), l.to_owned()))
            .collect();
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(Cmd::Emit {
                replace_id,
                title,
                kind,
                actions: pairs,
                reply,
            })
            .map_err(|_| anyhow!("Windows notification worker stopped"))?;
        rx.await.context("Windows notification worker dropped")?
    }

    pub async fn close(&self, id: u32) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(Cmd::Close { id, reply })
            .map_err(|_| anyhow!("Windows notification worker stopped"))?;
        rx.await.context("Windows notification worker dropped")?
    }

    pub async fn next(&mut self) -> Result<(u32, Option<String>)> {
        self.events
            .recv()
            .await
            .context("notification stream closed")
    }

    pub async fn reveal(&self, uri: &Url) -> Result<()> {
        let path = uri
            .to_file_path()
            .map_err(|()| anyhow!("invalid file URI for Explorer reveal"))?;
        tokio::task::spawn_blocking(move || reveal_in_explorer(&path)).await?
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(Cmd::Quit);
        if let Some(handle) = self.thread.take() {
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

fn run_toast_worker(
    cmd_tx: std_mpsc::Sender<Cmd>,
    cmd_rx: std_mpsc::Receiver<Cmd>,
    event_tx: mpsc::UnboundedSender<(u32, Option<String>)>,
    ready_tx: oneshot::Sender<Result<()>>,
) {
    let _com = match ComGuard::enter_mta() {
        Ok(guard) => guard,
        Err(err) => {
            let _ = ready_tx.send(Err(err.into()));
            return;
        }
    };
    let notifier = match init_notifier() {
        Ok(notifier) => {
            let _ = ready_tx.send(Ok(()));
            notifier
        }
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    let mut next_id = 1u32;
    let mut active: HashMap<u32, ActiveToast> = HashMap::new();

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            Cmd::Emit {
                replace_id,
                title,
                kind,
                actions,
                reply,
            } => {
                if let ToastKind::Progress(ref notice) = kind
                    && let Some(id) = replace_id
                    && let Some(entry) = active.get_mut(&id)
                    && entry.is_progress
                {
                    entry.seq = entry.seq.saturating_add(1);
                    let _ = reply
                        .send(update_progress_toast(&notifier, id, notice, entry.seq).map(|()| id));
                    continue;
                }
                let id = replace_id.unwrap_or_else(|| {
                    let id = next_id;
                    next_id = next_id.wrapping_add(1).max(1);
                    id
                });
                if let Some(old) = active.remove(&id) {
                    old.emitted.store(true, Ordering::Release);
                }
                match send_toast(&notifier, id, &title, &kind, &actions, &event_tx, &cmd_tx) {
                    Ok(entry) => {
                        active.insert(id, entry);
                        let _ = reply.send(Ok(id));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            Cmd::Close { id, reply } => {
                if let Some(entry) = active.remove(&id) {
                    entry.emitted.store(true, Ordering::Release);
                    if let Err(err) = notifier.Hide(&entry.toast) {
                        tracing::debug!(id, "failed to hide toast notification: {err}");
                    }
                }
                let _ = reply.send(Ok(()));
            }
            Cmd::Done { id, emitted } => {
                if active
                    .get(&id)
                    .is_some_and(|entry| Arc::ptr_eq(&entry.emitted, &emitted))
                {
                    active.remove(&id);
                }
            }
            Cmd::Quit => break,
        }
    }
}

fn init_notifier() -> Result<ToastNotifier> {
    AUMID_INIT.call_once(|| {
        let aumid_wide = wide_null(MAIN_APP_ID);
        unsafe {
            let _ = SetCurrentProcessExplicitAppUserModelID(PCWSTR(aumid_wide.as_ptr()));
        }
        if let Err(err) = register_aumid() {
            tracing::warn!("failed to register Windows AppUserModelID: {err:#}");
        }
    });
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(MAIN_APP_ID))
        .context("CreateToastNotifierWithId")
}

fn register_aumid() -> Result<()> {
    let subkey = wide_null(&format!(r"Software\Classes\AppUserModelId\{MAIN_APP_ID}"));
    let mut key = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        )
    };
    status.ok().context("RegCreateKeyExW AppUserModelId")?;

    let write_res = (|| -> Result<()> {
        reg_set_sz(key, "DisplayName", APP_DISPLAY_NAME)?;
        if let Some(icon_path) = ensure_toast_icon_file() {
            let _ = reg_set_sz(key, "IconUri", &icon_path);
        }
        Ok(())
    })();
    unsafe {
        let _ = RegCloseKey(key);
    }
    write_res
}

fn reg_set_sz(key: HKEY, name: &str, value: &str) -> Result<()> {
    let name_w = wide_null(name);
    let val_w = wide_null(value);
    let bytes = unsafe {
        std::slice::from_raw_parts(val_w.as_ptr().cast::<u8>(), std::mem::size_of_val(&*val_w))
    };
    let status = unsafe { RegSetValueExW(key, PCWSTR(name_w.as_ptr()), None, REG_SZ, Some(bytes)) };
    status
        .ok()
        .with_context(|| format!("RegSetValueExW({name})"))
}

fn ensure_toast_icon_file() -> Option<String> {
    let dir = paths::cache_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("toast-icon-128.png");
    if !path.is_file() {
        std::fs::write(&path, TOAST_ICON_PNG).ok()?;
    }
    Some(path.to_string_lossy().into_owned())
}

fn build_toast_xml(
    title: &str,
    kind: &ToastKind,
    actions: &[(String, String)],
) -> Result<XmlDocument> {
    let doc = XmlDocument::new().context("XmlDocument::new")?;
    let toast = doc.CreateElement(h!("toast"))?;
    toast.SetAttribute(h!("launch"), h!("default"))?;
    if matches!(
        kind,
        ToastKind::Text {
            incoming_call: true,
            ..
        }
    ) {
        toast.SetAttribute(h!("scenario"), h!("incomingCall"))?;
    }
    doc.AppendChild(&toast)?;

    let visual = doc.CreateElement(h!("visual"))?;
    toast.AppendChild(&visual)?;
    let binding = doc.CreateElement(h!("binding"))?;
    binding.SetAttribute(h!("template"), h!("ToastGeneric"))?;
    visual.AppendChild(&binding)?;

    let title_el = doc.CreateElement(h!("text"))?;
    title_el.SetInnerText(&HSTRING::from(title))?;
    binding.AppendChild(&title_el)?;

    match kind {
        ToastKind::Text { body, .. } => {
            let body_el = doc.CreateElement(h!("text"))?;
            body_el.SetInnerText(&HSTRING::from(body.as_str()))?;
            binding.AppendChild(&body_el)?;
        }
        ToastKind::Progress(_) => {
            let progress = doc.CreateElement(h!("progress"))?;
            progress.SetAttribute(h!("title"), h!("{progressTitle}"))?;
            progress.SetAttribute(h!("value"), h!("{progressValue}"))?;
            progress.SetAttribute(h!("valueStringOverride"), h!("{progressValueString}"))?;
            progress.SetAttribute(h!("status"), h!("{progressStatus}"))?;
            binding.AppendChild(&progress)?;
        }
    }

    if !actions.is_empty() {
        let actions_el = doc.CreateElement(h!("actions"))?;
        toast.AppendChild(&actions_el)?;
        for (key, label) in actions {
            let act = doc.CreateElement(h!("action"))?;
            act.SetAttribute(h!("content"), &HSTRING::from(label.as_str()))?;
            act.SetAttribute(h!("arguments"), &HSTRING::from(key.as_str()))?;
            act.SetAttribute(h!("activationType"), h!("foreground"))?;
            actions_el.AppendChild(&act)?;
        }
    }
    Ok(doc)
}

fn build_progress_data(notice: &ProgressNotice, seq: u32) -> Result<NotificationData> {
    let data = NotificationData::new().context("NotificationData::new")?;
    data.SetSequenceNumber(seq).context("SetSequenceNumber")?;
    let values = data.Values().context("NotificationData::Values")?;
    let value_str = notice
        .progress
        .map(|r| format!("{:.4}", r.clamp(0.0, 1.0)))
        .unwrap_or_else(|| "indeterminate".to_owned());
    values.Insert(
        h!("progressTitle"),
        &HSTRING::from(notice.subtitle.as_str()),
    )?;
    values.Insert(h!("progressValue"), &HSTRING::from(value_str))?;
    values.Insert(
        h!("progressValueString"),
        &HSTRING::from(notice.value_label.as_str()),
    )?;
    values.Insert(h!("progressStatus"), &HSTRING::from(notice.status.as_str()))?;
    Ok(data)
}

fn send_toast(
    notifier: &ToastNotifier,
    id: u32,
    title: &str,
    kind: &ToastKind,
    actions: &[(String, String)],
    event_tx: &mpsc::UnboundedSender<(u32, Option<String>)>,
    cmd_tx: &std_mpsc::Sender<Cmd>,
) -> Result<ActiveToast> {
    let doc = build_toast_xml(title, kind, actions)?;
    let toast =
        ToastNotification::CreateToastNotification(&doc).context("CreateToastNotification")?;
    let is_progress = if let ToastKind::Progress(notice) = kind {
        let data = build_progress_data(notice, 1)?;
        toast.SetData(&data).context("ToastNotification::SetData")?;
        true
    } else {
        false
    };
    let _ = toast.SetTag(&HSTRING::from(format!("hc-{id}")));
    let _ = toast.SetGroup(&HSTRING::from(TOAST_GROUP));

    let emitted = Arc::new(AtomicBool::new(false));
    fn emit_once(
        id: u32,
        flag: &Arc<AtomicBool>,
        tx: &mpsc::UnboundedSender<(u32, Option<String>)>,
        cmd: &std_mpsc::Sender<Cmd>,
        action: Option<String>,
    ) {
        if !flag.swap(true, Ordering::AcqRel) {
            let _ = tx.send((id, action));
            let _ = cmd.send(Cmd::Done {
                id,
                emitted: Arc::clone(flag),
            });
        }
    }

    let (act_tx, act_cmd, act_done) = (event_tx.clone(), cmd_tx.clone(), Arc::clone(&emitted));
    toast.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
        move |_, args| {
            let action = args
                .as_ref()
                .and_then(|a| a.cast::<ToastActivatedEventArgs>().ok())
                .and_then(|a| a.Arguments().ok())
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "default".to_owned());
            emit_once(id, &act_done, &act_tx, &act_cmd, Some(action));
            Ok(())
        },
    ))?;

    let (dis_tx, dis_cmd, dis_done) = (event_tx.clone(), cmd_tx.clone(), Arc::clone(&emitted));
    toast.Dismissed(&TypedEventHandler::<
        ToastNotification,
        ToastDismissedEventArgs,
    >::new(move |_, _| {
        emit_once(id, &dis_done, &dis_tx, &dis_cmd, None);
        Ok(())
    }))?;

    let (fail_tx, fail_cmd, fail_done) = (event_tx.clone(), cmd_tx.clone(), Arc::clone(&emitted));
    toast.Failed(
        &TypedEventHandler::<ToastNotification, ToastFailedEventArgs>::new(move |_, args| {
            if let Some(a) = args.as_ref()
                && let Ok(code) = a.ErrorCode()
            {
                tracing::warn!(id, ?code, "Windows toast notification failed");
            }
            emit_once(id, &fail_done, &fail_tx, &fail_cmd, None);
            Ok(())
        }),
    )?;

    notifier.Show(&toast).context("ToastNotifier::Show")?;
    Ok(ActiveToast {
        toast,
        emitted,
        seq: u32::from(is_progress),
        is_progress,
    })
}

fn update_progress_toast(
    notifier: &ToastNotifier,
    id: u32,
    notice: &ProgressNotice,
    seq: u32,
) -> Result<()> {
    let data = build_progress_data(notice, seq)?;
    let result = notifier
        .UpdateWithTagAndGroup(
            &data,
            &HSTRING::from(format!("hc-{id}")),
            &HSTRING::from(TOAST_GROUP),
        )
        .context("ToastNotifier::UpdateWithTagAndGroup")?;
    if result == NotificationUpdateResult::Failed {
        tracing::debug!(id, seq, "Windows progress toast update reported failure");
    }
    Ok(())
}

fn reveal_in_explorer(path: &Path) -> Result<()> {
    let _com = ComGuard::enter_sta()?;
    let raw = path.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let wide = wide_null(clean);
    let pidl = unsafe { ILCreateFromPathW(PCWSTR(wide.as_ptr())) };
    ensure!(
        !pidl.is_null(),
        "ILCreateFromPathW failed for {}",
        path.display()
    );
    let res = unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) };
    unsafe {
        ILFree(Some(pidl));
    }
    res.context("SHOpenFolderAndSelectItems")
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_escaped_toast_xml_for_files_calls_and_progress() -> Result<()> {
        let _com = ComGuard::enter_mta()?;
        let file_doc = build_toast_xml(
            "File Received",
            &ToastKind::Text {
                body: "report & <final>.pdf (12 B)".into(),
                incoming_call: false,
            },
            &[
                ("reveal".into(), "Open Folder".into()),
                ("open".into(), "Open File".into()),
            ],
        )?;
        let file_xml = file_doc.GetXml()?.to_string();
        assert!(file_xml.contains("report &amp; &lt;final&gt;.pdf"));
        assert!(file_xml.contains(r#"arguments="reveal""#));
        assert!(file_xml.contains(r#"arguments="open""#));
        assert!(!file_xml.contains("incomingCall"));

        let call_doc = build_toast_xml(
            "Incoming Call",
            &ToastKind::Text {
                body: "Alice via Phone".into(),
                incoming_call: true,
            },
            &[
                ("answer".into(), "Answer".into()),
                ("reject".into(), "Decline".into()),
            ],
        )?;
        let call_xml = call_doc.GetXml()?.to_string();
        assert!(call_xml.contains(r#"scenario="incomingCall""#));
        assert!(call_xml.contains(r#"arguments="answer""#));
        assert!(call_xml.contains(r#"arguments="reject""#));

        let prog_doc = build_toast_xml(
            "Receiving Files",
            &ToastKind::Progress(ProgressNotice {
                title: "Receiving Files".into(),
                subtitle: "a.bin".into(),
                status: "1 MB/s".into(),
                value_label: "50%".into(),
                progress: Some(0.5),
            }),
            &[("cancel".into(), "Cancel".into())],
        )?;
        let prog_xml = prog_doc.GetXml()?.to_string();
        assert!(prog_xml.contains(r#"title="{progressTitle}""#));
        assert!(prog_xml.contains(r#"value="{progressValue}""#));
        assert!(prog_xml.contains(r#"valueStringOverride="{progressValueString}""#));
        assert!(prog_xml.contains(r#"status="{progressStatus}""#));
        assert!(prog_xml.contains(r#"arguments="cancel""#));
        Ok(())
    }
}
