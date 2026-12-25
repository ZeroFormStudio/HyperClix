//! Flatpak sandbox detection, runtime path helpers, and XDG Desktop Portal calls via `zbus`.
//! Compiled only when the optional `flatpak` Cargo feature is enabled.
use anyhow::{Context, Result, bail};
use directories::{BaseDirs, UserDirs};
use futures_util::StreamExt;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use zbus::{
    Connection, Proxy,
    zvariant::{Fd, OwnedObjectPath, OwnedValue, Value},
};

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const BACKGROUND_IFACE: &str = "org.freedesktop.portal.Background";
const NOTIFICATION_IFACE: &str = "org.freedesktop.portal.Notification";
const OPEN_URI_IFACE: &str = "org.freedesktop.portal.OpenURI";
const BACKGROUND_TIMEOUT: Duration = Duration::from_secs(60);

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

/// Returns `true` when running inside a Flatpak sandbox.
pub fn is_sandboxed() -> bool {
    std::env::var_os("FLATPAK_ID").is_some_and(|v| !v.is_empty())
        || Path::new("/.flatpak-info").exists()
}

/// Returns the active Flatpak application ID when sandboxed.
pub fn app_id() -> Option<String> {
    if let Ok(id) = std::env::var("FLATPAK_ID") {
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    Path::new("/.flatpak-info")
        .exists()
        .then(|| crate::APP_ID.to_owned())
}

/// Single-instance UI lock path shared across separate `flatpak run` instances.
///
/// Flatpak isolates `$XDG_RUNTIME_DIR` per instance except under
/// `$XDG_RUNTIME_DIR/app/$FLATPAK_ID`, which is bind-mounted across all instances
/// of the same app.
pub fn runtime_lock_path() -> Option<PathBuf> {
    let id = app_id()?;
    let runtime = BaseDirs::new()?.runtime_dir()?.to_path_buf();
    Some(runtime.join("app").join(id).join("hyperclix-ui.lock"))
}

/// Default MiShare receive directory inside Flatpak (`$XDG_DOWNLOAD_DIR/HyperClix`).
pub fn default_received_dir() -> Option<PathBuf> {
    if !is_sandboxed() {
        return None;
    }
    UserDirs::new().and_then(|u| u.download_dir().map(|d| d.join("HyperClix")))
}

fn next_token(prefix: &str) -> String {
    let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{seq}", std::process::id())
}

fn request_object_path(unique_name: &str, token: &str) -> String {
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    format!("/org/freedesktop/portal/desktop/request/{sender}/{token}")
}

/// Request background execution and login autostart via `org.freedesktop.portal.Background`.
/// Returns the `autostart` state confirmed by the desktop portal.
pub async fn request_background(
    autostart: bool,
    commandline: &[&str],
    reason: &str,
) -> Result<bool> {
    let bus = Connection::session()
        .await
        .context("failed to connect to Session D-Bus for Background portal")?;
    let unique_name = bus
        .unique_name()
        .context("Session D-Bus connection has no unique name")?
        .as_str()
        .to_owned();
    let token = next_token("hc_bg");
    let req_path = request_object_path(&unique_name, &token);

    let req_proxy = Proxy::new(&bus, PORTAL_BUS, req_path.as_str(), REQUEST_IFACE)
        .await
        .context("failed to create portal Request proxy")?;
    let mut responses = req_proxy
        .receive_signal("Response")
        .await
        .context("failed to subscribe to Background portal Response")?;

    let bg_proxy = Proxy::new(&bus, PORTAL_BUS, PORTAL_PATH, BACKGROUND_IFACE)
        .await
        .context("failed to connect to Background portal")?;
    let cmd_vec: Vec<String> = commandline.iter().map(|s| (*s).to_owned()).collect();
    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("handle_token", Value::from(token.as_str()));
    options.insert("reason", Value::from(reason));
    options.insert("autostart", Value::from(autostart));
    options.insert("background", Value::from(true));
    options.insert("dbus-activatable", Value::from(false));
    options.insert("commandline", Value::from(cmd_vec));

    let _: OwnedObjectPath = bg_proxy
        .call("RequestBackground", &("", options))
        .await
        .context("Background portal RequestBackground failed")?;

    let msg = tokio::time::timeout(BACKGROUND_TIMEOUT, responses.next())
        .await
        .context("timed out waiting for Background portal response")?
        .context("Background portal closed without a response")?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg
        .body()
        .deserialize()
        .context("failed to decode Background portal response")?;
    match code {
        0 => {
            let granted = results
                .get("autostart")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(autostart);
            Ok(granted)
        }
        1 => bail!("background autostart request was cancelled"),
        other => bail!("background autostart request failed (portal code {other})"),
    }
}

/// Open a file or directory on the host via `org.freedesktop.portal.OpenURI` using a file descriptor.
/// When `highlight_in_dir` is `true`, asks the host file manager to reveal `path` (`OpenDirectory`).
pub async fn open_uri_fd(
    bus: &Connection,
    path: &Path,
    highlight_in_dir: bool,
    activation_token: Option<&str>,
) -> Result<()> {
    let file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("failed to open {} for OpenURI portal", path.display()))?
        .into_std()
        .await;
    let fd = Fd::from(&file);
    let proxy = Proxy::new(bus, PORTAL_BUS, PORTAL_PATH, OPEN_URI_IFACE)
        .await
        .context("failed to connect to OpenURI portal")?;
    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    if let Some(token) = activation_token.filter(|t| !t.is_empty()) {
        options.insert("activation_token", Value::from(token));
    }
    let method = if highlight_in_dir {
        "OpenDirectory"
    } else {
        "OpenFile"
    };
    let _: OwnedObjectPath = proxy
        .call(method, &("", fd, options))
        .await
        .with_context(|| format!("OpenURI portal {method} failed for {}", path.display()))?;
    Ok(())
}

/// Action button attached to an XDG Portal desktop notification.
pub struct NotificationButton<'a> {
    pub label: &'a str,
    pub action: &'a str,
}

/// Payload for an XDG Portal desktop notification (`org.freedesktop.portal.Notification`).
pub struct PortalNotification<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub category: &'a str,
    pub priority: &'a str,
    pub buttons: &'a [NotificationButton<'a>],
}

/// Create a D-Bus proxy for `org.freedesktop.portal.Notification`.
pub async fn notification_proxy(bus: &Connection) -> Result<Proxy<'static>> {
    Proxy::new(bus, PORTAL_BUS, PORTAL_PATH, NOTIFICATION_IFACE)
        .await
        .context("failed to connect to Notification portal")
}

/// Publish or replace a desktop notification via `org.freedesktop.portal.Notification.AddNotification`,
/// returning the portal notification ID used to match `ActionInvoked` or call `RemoveNotification`.
/// When `replace_id` is `Some`, reuses that ID so the portal updates the notification in place.
pub async fn add_notification(
    proxy: &Proxy<'_>,
    spec: &PortalNotification<'_>,
    replace_id: Option<&str>,
) -> Result<String> {
    let id = replace_id
        .map(str::to_owned)
        .unwrap_or_else(|| next_token("hc_notify"));
    let mut payload: HashMap<&str, Value<'_>> = HashMap::new();
    payload.insert("title", Value::from(spec.title));
    payload.insert("body", Value::from(spec.body));
    payload.insert("category", Value::from(spec.category));
    if !spec.priority.is_empty() {
        payload.insert("priority", Value::from(spec.priority));
    }
    payload.insert("default-action", Value::from("default"));
    if !spec.buttons.is_empty() {
        let encoded: Vec<HashMap<&str, Value<'_>>> = spec
            .buttons
            .iter()
            .map(|b| {
                let mut m = HashMap::new();
                m.insert("label", Value::from(b.label));
                m.insert("action", Value::from(b.action));
                m
            })
            .collect();
        payload.insert("buttons", Value::from(encoded));
    }

    let _: () = proxy
        .call("AddNotification", &(id.as_str(), payload))
        .await
        .context("Notification portal AddNotification failed")?;
    Ok(id)
}

/// Dismiss a previously posted portal notification via `org.freedesktop.portal.Notification.RemoveNotification`.
pub async fn remove_notification(proxy: &Proxy<'_>, id: &str) -> Result<()> {
    let _: () = proxy
        .call("RemoveNotification", &(id,))
        .await
        .with_context(|| format!("Notification portal RemoveNotification failed for {id}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_spec_compliant_portal_request_path() {
        assert_eq!(
            request_object_path(":1.245", "hc_bg_100_1"),
            "/org/freedesktop/portal/desktop/request/1_245/hc_bg_100_1"
        );
    }
}
