//! Freedesktop desktop notifications via `notify-rust` (`zbus`) and `open`.
use crate::i18n;
use hyperclix_core::mishare::TransferSummary;
use hyperclix_ipc::APP_ID;
use notify_rust::{Hint, Notification, NotificationResponse};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use url::Url;
use zbus::Connection;

const ACTION_WAIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Spawn a non-blocking desktop notification for a completed incoming file transfer.
pub(crate) fn spawn_files_received(
    bus: Connection,
    locale: String,
    summary: TransferSummary,
    fallback_dir: PathBuf,
) {
    if summary.files.is_empty() {
        return;
    }
    tokio::spawn(async move {
        send_files_received(bus, &locale, &summary, &fallback_dir).await;
    });
}

async fn send_files_received(
    bus: Connection,
    locale: &str,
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

    let mut note = Notification::new();
    note.appname("HyperClix")
        .icon(APP_ID)
        .hint(Hint::DesktopEntry(APP_ID.into()))
        .hint(Hint::Category("transfer.complete".into()));

    let single_file = if summary.files.len() == 1 {
        note.summary(i18n::translate(locale, "notify.fileReceivedTitle"))
            .body(&i18n::format(
                locale,
                "notify.fileReceivedSingle",
                &[("name", first_name), ("size", &size)],
            ))
            .action("default", open_dir_label)
            .action("open-file", open_file_label);
        Some(first.path.clone())
    } else {
        let count = summary.files.len().to_string();
        note.summary(&i18n::format(
            locale,
            "notify.filesReceivedTitle",
            &[("count", &count)],
        ))
        .body(&i18n::format(
            locale,
            "notify.filesReceivedMulti",
            &[("name", first_name), ("count", &count), ("size", &size)],
        ))
        .action("default", open_dir_label);
        None
    };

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

    match chosen.as_deref() {
        None => {}
        Some("open-file") => {
            if let Some(file) = single_file.as_ref()
                && let Err(err) = open::that_detached(file)
            {
                tracing::warn!("[hyperclixd] failed to open {}: {err}", file.display());
            }
        }
        Some(_) => {
            if let Some(file) = single_file.as_ref()
                && show_item_via_file_manager(&bus, file).await.is_ok()
            {
                return;
            }
            if let Err(err) = open::that_detached(&dir) {
                tracing::warn!("[hyperclixd] failed to open {}: {err}", dir.display());
            }
        }
    }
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
