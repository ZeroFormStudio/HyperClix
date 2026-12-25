//! Freedesktop desktop notifications via `notify-rust` (`zbus`) and `open`.
use crate::{i18n, state::HyperClixDaemon};
use futures_util::StreamExt;
use hyperclix_core::{
    calling::{CallController, CallPhase},
    mishare::TransferSummary,
};
use hyperclix_ipc::{APP_ID, actions};
use notify_rust::{Hint, Notification, NotificationResponse};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};
use url::Url;
use zbus::{Connection, zvariant::Value};

const ACTION_WAIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Open a file or directory on the host, routing through the XDG OpenURI portal when sandboxed.
pub(crate) async fn open_path_on_host(bus: &Connection, path: &Path, highlight_in_dir: bool) {
    #[cfg(feature = "flatpak")]
    if hyperclix_ipc::flatpak::is_sandboxed() {
        if let Err(err) = hyperclix_ipc::flatpak::open_uri_fd(bus, path, highlight_in_dir).await {
            tracing::warn!(
                "[hyperclixd] failed to open {} via portal: {err:#}",
                path.display()
            );
        }
        return;
    }
    if highlight_in_dir && show_item_via_file_manager(bus, path).await.is_ok() {
        return;
    }
    let target = if highlight_in_dir {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    if let Err(err) = open::that_detached(target) {
        tracing::warn!("[hyperclixd] failed to open {}: {err}", target.display());
    }
}

async fn handle_files_received_action(
    bus: &Connection,
    chosen: Option<&str>,
    single_file: Option<&Path>,
    dir: &Path,
) {
    match chosen {
        None => {}
        Some("open-file") => {
            if let Some(file) = single_file {
                open_path_on_host(bus, file, false).await;
            }
        }
        Some(_) => {
            if let Some(file) = single_file {
                open_path_on_host(bus, file, true).await;
            } else {
                open_path_on_host(bus, dir, false).await;
            }
        }
    }
}

/// Spawn a non-blocking desktop notification for a completed incoming file transfer.
pub(crate) fn spawn_files_received(
    bus: Connection,
    locale: String,
    device_name: String,
    summary: TransferSummary,
    fallback_dir: PathBuf,
) {
    if summary.files.is_empty() {
        return;
    }
    tokio::spawn(async move {
        send_files_received(bus, &locale, &device_name, &summary, &fallback_dir).await;
    });
}

async fn send_files_received(
    bus: Connection,
    locale: &str,
    device_name: &str,
    summary: &TransferSummary,
    fallback_dir: &Path,
) {
    let size = format_bytes(summary.bytes);
    let open_dir_label = i18n::translate(locale, "notify.openDir");
    let open_file_label = i18n::translate(locale, "notify.openFile");
    let first = &summary.files[0];
    let first_name = first
        .path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&first.info.name);
    let dir = first
        .path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| fallback_dir.to_path_buf());

    let (title, base_body, single_file) = if summary.files.len() == 1 {
        (
            i18n::translate(locale, "notify.fileReceivedTitle").to_owned(),
            i18n::format(
                locale,
                "notify.fileReceivedSingle",
                &[("name", first_name), ("size", &size)],
            ),
            Some(first.path.as_path()),
        )
    } else {
        let count = summary.files.len().to_string();
        (
            i18n::format(locale, "notify.filesReceivedTitle", &[("count", &count)]),
            i18n::format(
                locale,
                "notify.filesReceivedMulti",
                &[("name", first_name), ("count", &count), ("size", &size)],
            ),
            None,
        )
    };
    let body = format_with_device(device_name, &base_body);

    #[cfg(feature = "flatpak")]
    if hyperclix_ipc::flatpak::is_sandboxed() {
        send_files_received_portal(&bus, open_file_label, &title, &body, single_file, &dir).await;
        return;
    }

    let mut note = Notification::new();
    note.appname("HyperClix")
        .icon(APP_ID)
        .hint(Hint::DesktopEntry(APP_ID.into()))
        .hint(Hint::Category("transfer.complete".into()))
        .summary(&title)
        .body(&body)
        .action("default", open_dir_label);
    if single_file.is_some() {
        note.action("open-file", open_file_label);
    }

    let handle = match note.show_async().await {
        Ok(h) => h,
        Err(err) => {
            tracing::debug!("[hyperclixd] desktop notification skipped: {err}");
            return;
        }
    };

    let mut chosen = None;
    let _ = tokio::time::timeout(
        ACTION_WAIT_TIMEOUT,
        handle.wait_for_action_async(|resp| {
            chosen = match resp {
                NotificationResponse::Default => Some(String::from("default")),
                NotificationResponse::Action(action) => Some(action.clone()),
                NotificationResponse::Closed(_) | NotificationResponse::Reply(_) => None,
            };
        }),
    )
    .await;

    handle_files_received_action(&bus, chosen.as_deref(), single_file, &dir).await;
}

async fn show_item_via_file_manager(bus: &Connection, file: &Path) -> anyhow::Result<()> {
    let uri = Url::from_file_path(file)
        .map_err(|()| anyhow::anyhow!("cannot convert path to file URI"))?;
    let proxy = zbus::Proxy::new(
        bus,
        "org.freedesktop.FileManager1",
        "/org/freedesktop/FileManager1",
        "org.freedesktop.FileManager1",
    )
    .await?;
    let uris = [uri.as_str()];
    proxy
        .call::<_, _, ()>("ShowItems", &(&uris[..], ""))
        .await?;
    Ok(())
}

fn format_with_device(device_name: &str, body: &str) -> String {
    let trimmed = device_name.trim();
    if trimmed.is_empty() {
        body.to_owned()
    } else {
        format!("{trimmed} · {body}")
    }
}

#[cfg(feature = "flatpak")]
async fn send_files_received_portal(
    bus: &Connection,
    open_file_label: &str,
    title: &str,
    body: &str,
    single_file: Option<&Path>,
    dir: &Path,
) {
    use hyperclix_ipc::flatpak::{NotificationButton, show_notification_and_wait};
    let buttons = if single_file.is_some() {
        vec![NotificationButton {
            label: open_file_label,
            action: "open-file",
        }]
    } else {
        Vec::new()
    };

    let chosen = match show_notification_and_wait(
        bus,
        title,
        body,
        "transfer.complete",
        &buttons,
        ACTION_WAIT_TIMEOUT,
    )
    .await
    {
        Ok(action) => action,
        Err(err) => {
            tracing::debug!("[hyperclixd] portal desktop notification skipped: {err:#}");
            return;
        }
    };

    handle_files_received_action(bus, chosen.as_deref(), single_file, dir).await;
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else if val >= 10.0 {
        format!("{val:.1} {}", UNITS[idx])
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}

/// Spawn a critical desktop notification for an incoming phone call with Answer / Decline actions.
///
/// Uses the daemon's own `zbus::Connection` for both `Notify` and `ActionInvoked` so Wayland
/// notification daemons (e.g. Noctalia, SwayNC, Plasma) that unicast `ActionInvoked` back to the
/// caller's D-Bus unique name always deliver button clicks reliably.
pub(crate) fn spawn_incoming_call(
    locale: String,
    device_id: String,
    caller: String,
    device_name: String,
    controller: CallController,
    daemon: HyperClixDaemon,
) {
    tokio::spawn(send_incoming_call(
        locale,
        device_id,
        caller,
        device_name,
        controller,
        daemon,
    ));
}

async fn send_incoming_call(
    locale: String,
    device_id: String,
    caller: String,
    device_name: String,
    controller: CallController,
    daemon: HyperClixDaemon,
) {
    let title = i18n::translate(&locale, "notify.incomingCallTitle");
    let body = i18n::format(
        &locale,
        "notify.incomingCallBody",
        &[("caller", &caller), ("device", &device_name)],
    );
    let answer_label = i18n::translate(&locale, "notify.answerCall");
    let reject_label = i18n::translate(&locale, "notify.rejectCall");

    #[cfg(feature = "flatpak")]
    if hyperclix_ipc::flatpak::is_sandboxed() {
        let buttons = [
            hyperclix_ipc::flatpak::NotificationButton {
                label: answer_label,
                action: "answer",
            },
            hyperclix_ipc::flatpak::NotificationButton {
                label: reject_label,
                action: "reject",
            },
        ];
        let chosen = tokio::select! {
            biased;
            _ = wait_ringing_ended(&controller) => None,
            res = hyperclix_ipc::flatpak::show_notification_and_wait(
                &daemon.bus,
                title,
                &body,
                "call.incoming",
                &buttons,
                Duration::from_secs(60),
            ) => res.ok().flatten(),
        };
        handle_incoming_call_action(&daemon, &device_id, &controller, chosen.as_deref()).await;
        return;
    }

    let proxy = match zbus::Proxy::new(
        &daemon.bus,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
    .await
    {
        Ok(p) => p,
        Err(err) => {
            tracing::debug!("[hyperclixd] notification proxy failed: {err}");
            return;
        }
    };
    let Ok(action_stream) = proxy.receive_signal("ActionInvoked").await else {
        return;
    };
    let Ok(closed_stream) = proxy.receive_signal("NotificationClosed").await else {
        return;
    };

    let actions: Vec<&str> = vec![
        "default",
        title,
        "answer",
        answer_label,
        "reject",
        reject_label,
    ];
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("desktop-entry", Value::from(APP_ID));
    hints.insert("category", Value::from("call.incoming"));
    hints.insert("urgency", Value::U8(2));

    let id: u32 = match proxy
        .call(
            "Notify",
            &(
                "HyperClix",
                0u32,
                APP_ID,
                title,
                body.as_str(),
                actions,
                hints,
                0i32,
            ),
        )
        .await
    {
        Ok(id) => id,
        Err(err) => {
            tracing::debug!("[hyperclixd] incoming call notification skipped: {err}");
            return;
        }
    };

    let chosen =
        wait_incoming_call_action(&proxy, id, action_stream, closed_stream, &controller).await;
    tracing::info!("[hyperclixd] incoming call notification id={id} action={chosen:?}");
    handle_incoming_call_action(&daemon, &device_id, &controller, chosen.as_deref()).await;
}

async fn handle_incoming_call_action(
    daemon: &HyperClixDaemon,
    device_id: &str,
    controller: &CallController,
    action: Option<&str>,
) {
    match action {
        Some("answer") => {
            if let Err(err) = daemon.answer_call_for(device_id).await {
                tracing::warn!("[hyperclixd] notification answer failed: {err:#}");
            }
        }
        Some("reject") => {
            if let Err(err) = controller.reject().await {
                tracing::warn!("[hyperclixd] notification reject failed: {err:#}");
            }
        }
        Some("default") => daemon.launch_or_activate_ui(actions::SHOW).await,
        _ => {}
    }
}

async fn wait_ringing_ended(controller: &CallController) {
    let mut rx = controller.subscribe();
    while rx.changed().await.is_ok() {
        if !rx
            .borrow_and_update()
            .as_ref()
            .is_some_and(|c| c.phase == CallPhase::Ringing)
        {
            break;
        }
    }
}

async fn wait_incoming_call_action(
    proxy: &zbus::Proxy<'_>,
    id: u32,
    mut action_stream: zbus::proxy::SignalStream<'_>,
    mut closed_stream: zbus::proxy::SignalStream<'_>,
    controller: &CallController,
) -> Option<String> {
    let wait_stop = wait_ringing_ended(controller);
    tokio::pin!(wait_stop);
    let timeout = tokio::time::sleep(Duration::from_secs(60));
    tokio::pin!(timeout);
    let mut close_grace: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;

    loop {
        tokio::select! {
            biased;
            Some(sig) = action_stream.next() => {
                if let Ok((nid, key)) = sig.body().deserialize::<(u32, String)>()
                    && nid == id
                {
                    return Some(key);
                }
            }
            _ = &mut wait_stop => {
                let _ = proxy.call::<_, _, ()>("CloseNotification", &(id,)).await;
                return None;
            }
            _ = &mut timeout => {
                let _ = proxy.call::<_, _, ()>("CloseNotification", &(id,)).await;
                return None;
            }
            Some(sig) = closed_stream.next(), if close_grace.is_none() => {
                if let Ok((nid, _)) = sig.body().deserialize::<(u32, u32)>()
                    && nid == id
                {
                    // Some notification daemons emit NotificationClosed right before ActionInvoked.
                    close_grace = Some(Box::pin(tokio::time::sleep(Duration::from_millis(400))));
                }
            }
            _ = async {
                if let Some(sleep) = close_grace.as_mut() {
                    sleep.await;
                }
            }, if close_grace.is_some() => return None,
        }
    }
}
