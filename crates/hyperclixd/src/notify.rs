//! Freedesktop desktop notifications via pure `zbus` (`org.freedesktop.Notifications`
//! and Flatpak `org.freedesktop.portal.Notification`) plus host file/folder opening.
use crate::{i18n, state::HyperClixDaemon};
use futures_util::StreamExt;
use hyperclix_core::{
    calling::{CallController, CallPhase, CallSnapshot},
    mishare::TransferSummary,
};
use hyperclix_ipc::{APP_ID, actions};
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    hash::Hash,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};
use url::Url;
use zbus::{Connection, Proxy, zvariant::Value};

const NOTIF_BUS: &str = "org.freedesktop.Notifications";
const NOTIF_PATH: &str = "/org/freedesktop/Notifications";
const NOTIF_IFACE: &str = "org.freedesktop.Notifications";

const FILE_MANAGER_BUS: &str = "org.freedesktop.FileManager1";
const FILE_MANAGER_PATH: &str = "/org/freedesktop/FileManager1";
const FILE_MANAGER_IFACE: &str = "org.freedesktop.FileManager1";

const DBUS_CALL_TIMEOUT: Duration = Duration::from_secs(5);
const FILE_MANAGER_TIMEOUT: Duration = Duration::from_secs(3);
const CLOSE_GRACE_PERIOD: Duration = Duration::from_secs(2);
const INCOMING_CALL_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_TRACKED_FILE_NOTIFS: usize = 64;
const HUB_CHANNEL_CAPACITY: usize = 64;

const CLOSE_REASON_EXPIRED: u32 = 1;

/// Persistent notification dispatcher backed by `daemon.bus` (`zbus`).
///
/// Reuses the daemon's own Session D-Bus connection and subscribes to signals once
/// before posting any notification, guaranteeing reliable unicast delivery, FIFO
/// `ActivationToken` → `ActionInvoked` ordering, close-before-action immunity, and
/// working clicks from Notification Center history.
#[derive(Clone)]
pub(crate) struct NotificationHub {
    tx: mpsc::Sender<HubCommand>,
}

impl NotificationHub {
    pub(crate) fn spawn(bus: Connection) -> Self {
        let (tx, rx) = mpsc::channel(HUB_CHANNEL_CAPACITY);
        tokio::spawn(async move {
            #[cfg(feature = "flatpak")]
            if hyperclix_ipc::flatpak::is_sandboxed() {
                run_portal_loop(bus, rx).await;
                return;
            }
            run_native_loop(bus, rx).await;
        });
        Self { tx }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    pub(crate) async fn shutdown(&self) {
        let _ = self.tx.send(HubCommand::Shutdown).await;
    }

    async fn send_detached(&self, spec: NotifySpec, action: NotificationAction) {
        if self
            .tx
            .send(HubCommand::Send {
                spec,
                action,
                reply: None,
            })
            .await
            .is_err()
        {
            tracing::warn!("[hyperclixd] notification hub channel closed; dropping notification");
        }
    }

    async fn send(&self, spec: NotifySpec, action: NotificationAction) -> Option<NotificationId> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(HubCommand::Send {
                spec,
                action,
                reply: Some(reply_tx),
            })
            .await
            .is_err()
        {
            tracing::warn!("[hyperclixd] notification hub channel closed; dropping notification");
            return None;
        }
        reply_rx.await.ok().flatten()
    }

    async fn update(&self, id: NotificationId, spec: NotifySpec) {
        let _ = self.tx.send(HubCommand::Update { id, spec }).await;
    }

    async fn close(&self, id: NotificationId) {
        let _ = self.tx.send(HubCommand::Close(id)).await;
    }
}

#[derive(Clone)]
enum NotificationId {
    Native(u32),
    #[cfg(feature = "flatpak")]
    Portal(String),
}

enum HubCommand {
    Send {
        spec: NotifySpec,
        action: NotificationAction,
        reply: Option<oneshot::Sender<Option<NotificationId>>>,
    },
    Update {
        id: NotificationId,
        spec: NotifySpec,
    },
    Close(NotificationId),
    Shutdown,
}

struct NotifySpec {
    title: String,
    body: String,
    category: &'static str,
    urgency: u8,
    expire_timeout_ms: i32,
    #[cfg(feature = "flatpak")]
    portal_priority: &'static str,
    actions: Vec<(String, String)>,
}

enum NotificationAction {
    FilesReceived {
        single_file: Option<PathBuf>,
        dir: PathBuf,
    },
    IncomingCall {
        daemon: HyperClixDaemon,
        device_id: String,
        controller: CallController,
        done: Option<oneshot::Sender<()>>,
    },
}

enum InvokedAction {
    FilesReceived {
        single_file: Option<PathBuf>,
        dir: PathBuf,
        activation_token: Option<String>,
    },
    IncomingCall {
        daemon: HyperClixDaemon,
        device_id: String,
        controller: CallController,
    },
}

struct TrackedEntry {
    action: NotificationAction,
    activation_token: Option<String>,
    expires_at: Option<Instant>,
}

struct NotificationRegistry<K> {
    entries: HashMap<K, TrackedEntry>,
    file_order: VecDeque<K>,
    max_file_entries: usize,
}

impl<K: Eq + Hash + Clone> NotificationRegistry<K> {
    fn new(max_file_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            file_order: VecDeque::new(),
            max_file_entries,
        }
    }

    fn insert(&mut self, id: K, action: NotificationAction) {
        let is_file = matches!(action, NotificationAction::FilesReceived { .. });
        self.entries.insert(
            id.clone(),
            TrackedEntry {
                action,
                activation_token: None,
                expires_at: None,
            },
        );
        if is_file {
            self.file_order.retain(|existing| existing != &id);
            self.file_order.push_back(id);
            self.evict_excess_files();
        }
    }

    fn evict_excess_files(&mut self) {
        let mut live_files = self
            .entries
            .values()
            .filter(|e| matches!(e.action, NotificationAction::FilesReceived { .. }))
            .count();
        while live_files > self.max_file_entries {
            let Some(oldest) = self.file_order.pop_front() else {
                break;
            };
            if matches!(
                self.entries.get(&oldest).map(|e| &e.action),
                Some(NotificationAction::FilesReceived { .. })
            ) {
                self.entries.remove(&oldest);
                live_files -= 1;
            }
        }
    }

    fn set_activation_token(&mut self, id: &K, token: String) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.activation_token = Some(token);
        }
    }

    fn should_evict_on_close(&self, id: &K, reason: u32) -> bool {
        let Some(entry) = self.entries.get(id) else {
            return false;
        };
        match entry.action {
            // Keep expired file-received notifications interactive in Notification Center history.
            NotificationAction::FilesReceived { .. } => reason != CLOSE_REASON_EXPIRED,
            NotificationAction::IncomingCall { .. } => true,
        }
    }

    fn schedule_eviction(&mut self, id: &K, deadline: Instant) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.expires_at = Some(deadline);
        }
    }

    fn next_expiry(&self) -> Option<Instant> {
        self.entries.values().filter_map(|e| e.expires_at).min()
    }

    fn prune_expired(&mut self, now: Instant) {
        self.entries
            .retain(|_, entry| entry.expires_at.is_none_or(|deadline| deadline > now));
        self.file_order.retain(|id| self.entries.contains_key(id));
    }

    fn contains(&self, id: &K) -> bool {
        self.entries.contains_key(id)
    }

    fn remove(&mut self, id: &K) {
        self.entries.remove(id);
        self.file_order.retain(|existing| existing != id);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.file_order.clear();
    }

    fn invoke(&mut self, id: &K) -> Option<InvokedAction> {
        let is_call = matches!(
            self.entries.get(id).map(|e| &e.action),
            Some(NotificationAction::IncomingCall { .. })
        );
        if is_call {
            let entry = self.entries.remove(id)?;
            if let NotificationAction::IncomingCall {
                daemon,
                device_id,
                controller,
                done,
            } = entry.action
            {
                if let Some(tx) = done {
                    let _ = tx.send(());
                }
                return Some(InvokedAction::IncomingCall {
                    daemon,
                    device_id,
                    controller,
                });
            }
            return None;
        }
        let entry = self.entries.get_mut(id)?;
        let token = entry.activation_token.take();
        match &entry.action {
            NotificationAction::FilesReceived { single_file, dir } => {
                Some(InvokedAction::FilesReceived {
                    single_file: single_file.clone(),
                    dir: dir.clone(),
                    activation_token: token,
                })
            }
            NotificationAction::IncomingCall { .. } => None,
        }
    }
}

async fn run_native_loop(bus: Connection, mut rx: mpsc::Receiver<HubCommand>) {
    let proxy = match Proxy::new(&bus, NOTIF_BUS, NOTIF_PATH, NOTIF_IFACE).await {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!("[hyperclixd] failed to build notification proxy: {err:#}");
            return;
        }
    };

    let mut signals = match proxy.receive_all_signals().await {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!("[hyperclixd] failed to subscribe to notification signals: {err:#}");
            return;
        }
    };
    let mut owner_changes = proxy.receive_owner_changed().await.ok();
    let mut supports_markup: Option<bool> = None;
    let mut registry = NotificationRegistry::<u32>::new(MAX_TRACKED_FILE_NOTIFS);

    loop {
        let next_expiry = registry.next_expiry();
        let sleep_expiry = async {
            match next_expiry {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        let next_owner = async {
            match owner_changes.as_mut() {
                Some(stream) => stream.next().await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            cmd = rx.recv() => match cmd {
                None | Some(HubCommand::Shutdown) => break,
                Some(HubCommand::Send { spec, action, reply }) => {
                    let id = send_native_notification(&proxy, &mut supports_markup, 0, &spec).await;
                    if let Some(id) = id {
                        registry.insert(id, action);
                    }
                    if let Some(tx) = reply {
                        let _ = tx.send(id.map(NotificationId::Native));
                    }
                }
                Some(HubCommand::Update { id: NotificationId::Native(id), spec }) => {
                    if registry.contains(&id) {
                        send_native_notification(&proxy, &mut supports_markup, id, &spec).await;
                    }
                }
                #[cfg(feature = "flatpak")]
                Some(HubCommand::Update { id: NotificationId::Portal(_), .. }) => {}
                Some(HubCommand::Close(NotificationId::Native(id))) => {
                    registry.remove(&id);
                    close_native_notification(&proxy, id).await;
                }
                #[cfg(feature = "flatpak")]
                Some(HubCommand::Close(NotificationId::Portal(_))) => {}
            },
            sig = signals.next() => match sig {
                Some(sig) => handle_native_signal(&bus, &mut registry, &sig),
                None => break,
            },
            owner = next_owner => match owner {
                Some(owner) => {
                    tracing::debug!("[hyperclixd] notification service owner changed: {owner:?}");
                    registry.clear();
                    supports_markup = None;
                }
                None => owner_changes = None,
            },
            () = sleep_expiry, if next_expiry.is_some() => {
                registry.prune_expired(Instant::now());
            }
        }
    }
}

async fn send_native_notification(
    proxy: &Proxy<'_>,
    supports_markup: &mut Option<bool>,
    replaces_id: u32,
    spec: &NotifySpec,
) -> Option<u32> {
    if supports_markup.is_none()
        && let Ok(Ok(caps)) = tokio::time::timeout(
            DBUS_CALL_TIMEOUT,
            proxy.call::<_, _, Vec<String>>("GetCapabilities", &()),
        )
        .await
    {
        let markup = caps.iter().any(|c| c == "body-markup");
        *supports_markup = Some(markup);
        tracing::debug!("[hyperclixd] notification capabilities: body-markup={markup}");
    }

    let body: Cow<'_, str> = if supports_markup.unwrap_or(false) {
        Cow::Owned(escape_markup(&spec.body))
    } else {
        Cow::Borrowed(spec.body.as_str())
    };
    let flat_actions: Vec<&str> = spec
        .actions
        .iter()
        .flat_map(|(key, label)| [key.as_str(), label.as_str()])
        .collect();
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("desktop-entry", Value::from(APP_ID));
    hints.insert("category", Value::from(spec.category));
    hints.insert("urgency", Value::U8(spec.urgency));

    match tokio::time::timeout(
        DBUS_CALL_TIMEOUT,
        proxy.call::<_, _, u32>(
            "Notify",
            &(
                "HyperClix",
                replaces_id,
                APP_ID,
                spec.title.as_str(),
                body.as_ref(),
                &flat_actions,
                hints,
                spec.expire_timeout_ms,
            ),
        ),
    )
    .await
    {
        Ok(Ok(id)) => {
            let keys: Vec<&str> = spec.actions.iter().map(|(k, _)| k.as_str()).collect();
            tracing::info!(
                "[hyperclixd] desktop notification sent id={id} replaces_id={replaces_id} category={} actions={keys:?}",
                spec.category
            );
            Some(id)
        }
        Ok(Err(err)) => {
            tracing::warn!(
                "[hyperclixd] desktop notification failed (category={}): {err}",
                spec.category
            );
            None
        }
        Err(_) => {
            tracing::warn!(
                "[hyperclixd] desktop notification timed out (category={})",
                spec.category
            );
            None
        }
    }
}

async fn close_native_notification(proxy: &Proxy<'_>, id: u32) {
    let _ = tokio::time::timeout(
        DBUS_CALL_TIMEOUT,
        proxy.call::<_, _, ()>("CloseNotification", &(id,)),
    )
    .await;
}

fn handle_native_signal(
    bus: &Connection,
    registry: &mut NotificationRegistry<u32>,
    sig: &zbus::Message,
) {
    match sig.header().member().map(|m| m.as_str()) {
        Some("ActivationToken") => {
            if let Ok((id, token)) = sig.body().deserialize::<(u32, String)>() {
                registry.set_activation_token(&id, token);
            }
        }
        Some("ActionInvoked") => {
            if let Ok((id, key)) = sig.body().deserialize::<(u32, String)>()
                && let Some(invoked) = registry.invoke(&id)
            {
                tracing::info!("[hyperclixd] notification action id={id} key={key}");
                spawn_invoked_action(bus.clone(), invoked, key);
            }
        }
        Some("NotificationClosed") => {
            if let Ok((id, reason)) = sig.body().deserialize::<(u32, u32)>() {
                tracing::debug!("[hyperclixd] notification closed id={id} reason={reason}");
                if registry.should_evict_on_close(&id, reason) {
                    registry.schedule_eviction(&id, Instant::now() + CLOSE_GRACE_PERIOD);
                }
            }
        }
        _ => {}
    }
}

#[cfg(feature = "flatpak")]
async fn send_portal_notification(
    proxy: &Proxy<'_>,
    spec: &NotifySpec,
    replace_id: Option<&str>,
) -> Option<String> {
    use hyperclix_ipc::flatpak::{NotificationButton, PortalNotification, add_notification};

    let buttons: Vec<NotificationButton<'_>> = spec
        .actions
        .iter()
        .filter(|(k, _)| k != "default")
        .map(|(k, label)| NotificationButton {
            label: label.as_str(),
            action: k.as_str(),
        })
        .collect();
    let portal_spec = PortalNotification {
        title: &spec.title,
        body: &spec.body,
        category: spec.category,
        priority: spec.portal_priority,
        buttons: &buttons,
    };
    match tokio::time::timeout(
        DBUS_CALL_TIMEOUT,
        add_notification(proxy, &portal_spec, replace_id),
    )
    .await
    {
        Ok(Ok(id)) => {
            tracing::info!(
                "[hyperclixd] portal notification sent id={id} replaced={} category={}",
                replace_id.is_some(),
                spec.category
            );
            Some(id)
        }
        Ok(Err(err)) => {
            tracing::warn!(
                "[hyperclixd] portal notification failed (category={}): {err:#}",
                spec.category
            );
            None
        }
        Err(_) => {
            tracing::warn!(
                "[hyperclixd] portal notification timed out (category={})",
                spec.category
            );
            None
        }
    }
}

#[cfg(feature = "flatpak")]
async fn run_portal_loop(bus: Connection, mut rx: mpsc::Receiver<HubCommand>) {
    use hyperclix_ipc::flatpak::{notification_proxy, remove_notification};
    use zbus::zvariant::OwnedValue;

    let proxy = match notification_proxy(&bus).await {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!("[hyperclixd] failed to connect to Notification portal: {err:#}");
            return;
        }
    };
    let mut actions = match proxy.receive_signal("ActionInvoked").await {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(
                "[hyperclixd] failed to subscribe to Notification portal ActionInvoked: {err:#}"
            );
            return;
        }
    };
    let mut registry = NotificationRegistry::<String>::new(MAX_TRACKED_FILE_NOTIFS);

    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                None | Some(HubCommand::Shutdown) => break,
                Some(HubCommand::Send { spec, action, reply }) => {
                    let id = send_portal_notification(&proxy, &spec, None).await;
                    if let Some(ref id) = id {
                        registry.insert(id.clone(), action);
                    }
                    if let Some(tx) = reply {
                        let _ = tx.send(id.map(NotificationId::Portal));
                    }
                }
                Some(HubCommand::Update { id: NotificationId::Portal(id), spec }) => {
                    if registry.contains(&id) {
                        send_portal_notification(&proxy, &spec, Some(&id)).await;
                    }
                }
                Some(HubCommand::Update { id: NotificationId::Native(_), .. }) => {}
                Some(HubCommand::Close(NotificationId::Portal(id))) => {
                    registry.remove(&id);
                    let _ = tokio::time::timeout(
                        DBUS_CALL_TIMEOUT,
                        remove_notification(&proxy, &id),
                    )
                    .await;
                }
                Some(HubCommand::Close(NotificationId::Native(_))) => {}
            },
            sig = actions.next() => match sig {
                Some(msg) => {
                    if let Ok((event_id, key, _params)) = msg
                        .body()
                        .deserialize::<(String, String, Vec<OwnedValue>)>()
                        && let Some(invoked) = registry.invoke(&event_id)
                    {
                        tracing::info!(
                            "[hyperclixd] portal notification action id={event_id} key={key}"
                        );
                        spawn_invoked_action(bus.clone(), invoked, key);
                    }
                }
                None => break,
            },
        }
    }
}

fn spawn_invoked_action(bus: Connection, invoked: InvokedAction, key: String) {
    tokio::spawn(async move {
        match invoked {
            InvokedAction::FilesReceived {
                single_file,
                dir,
                activation_token,
            } => {
                handle_files_received_action(
                    &bus,
                    &key,
                    single_file.as_deref(),
                    &dir,
                    activation_token.as_deref(),
                )
                .await;
            }
            InvokedAction::IncomingCall {
                daemon,
                device_id,
                controller,
            } => {
                handle_incoming_call_action(&daemon, &device_id, &controller, &key).await;
            }
        }
    });
}

/// Open a file or directory on the host, routing through the XDG OpenURI portal when sandboxed.
pub(crate) async fn open_path_on_host(
    bus: &Connection,
    path: &Path,
    highlight_in_dir: bool,
    activation_token: Option<&str>,
) {
    #[cfg(feature = "flatpak")]
    if hyperclix_ipc::flatpak::is_sandboxed() {
        match hyperclix_ipc::flatpak::open_uri_fd(bus, path, highlight_in_dir, activation_token)
            .await
        {
            Ok(()) => return,
            Err(err) => {
                tracing::warn!(
                    "[hyperclixd] failed to open {} via portal (highlight={highlight_in_dir}): {err:#}",
                    path.display()
                );
                if highlight_in_dir {
                    let fallback = path.parent().unwrap_or(path);
                    if let Err(fb_err) =
                        hyperclix_ipc::flatpak::open_uri_fd(bus, fallback, false, activation_token)
                            .await
                    {
                        tracing::warn!(
                            "[hyperclixd] portal fallback open failed for {}: {fb_err:#}",
                            fallback.display()
                        );
                    }
                }
                return;
            }
        }
    }

    let startup_id = activation_token.unwrap_or("");
    if highlight_in_dir {
        if tokio::fs::try_exists(path).await.unwrap_or(false) {
            match call_file_manager(bus, "ShowItems", path, startup_id).await {
                Ok(()) => {
                    tracing::info!(
                        "[hyperclixd] revealed {} via FileManager1.ShowItems",
                        path.display()
                    );
                    return;
                }
                Err(err) => {
                    tracing::debug!(
                        "[hyperclixd] FileManager1.ShowItems failed for {}: {err:#}; falling back to directory open",
                        path.display()
                    );
                }
            }
        }
        let dir = path.parent().unwrap_or(path);
        open_via_launcher(dir).await;
        return;
    }

    if tokio::fs::metadata(path)
        .await
        .is_ok_and(|meta| meta.is_dir())
    {
        match call_file_manager(bus, "ShowFolders", path, startup_id).await {
            Ok(()) => {
                tracing::info!(
                    "[hyperclixd] opened folder {} via FileManager1.ShowFolders",
                    path.display()
                );
                return;
            }
            Err(err) => {
                tracing::debug!(
                    "[hyperclixd] FileManager1.ShowFolders failed for {}: {err:#}; falling back to launcher",
                    path.display()
                );
            }
        }
    }

    open_via_launcher(path).await;
}

async fn call_file_manager(
    bus: &Connection,
    method: &str,
    path: &Path,
    startup_id: &str,
) -> anyhow::Result<()> {
    let uri = Url::from_file_path(path)
        .map_err(|()| anyhow::anyhow!("cannot convert path to file URI: {}", path.display()))?;
    let proxy = Proxy::new(bus, FILE_MANAGER_BUS, FILE_MANAGER_PATH, FILE_MANAGER_IFACE).await?;
    let uris = [uri.as_str()];
    tokio::time::timeout(
        FILE_MANAGER_TIMEOUT,
        proxy.call::<_, _, ()>(method, &(&uris[..], startup_id)),
    )
    .await
    .map_err(|_| anyhow::anyhow!("FileManager1.{method} timed out"))??;
    Ok(())
}

async fn open_via_launcher(target: &Path) {
    let owned = target.to_path_buf();
    let path_text = owned.display().to_string();
    match tokio::task::spawn_blocking(move || open::that_detached(&owned)).await {
        Ok(Ok(())) => tracing::info!("[hyperclixd] opened {path_text} via desktop launcher"),
        Ok(Err(err)) => tracing::warn!("[hyperclixd] failed to open {path_text}: {err}"),
        Err(err) => {
            tracing::warn!("[hyperclixd] desktop launcher task failed for {path_text}: {err}")
        }
    }
}

async fn handle_files_received_action(
    bus: &Connection,
    key: &str,
    single_file: Option<&Path>,
    dir: &Path,
    activation_token: Option<&str>,
) {
    match key {
        "open-file" => {
            if let Some(file) = single_file {
                open_path_on_host(bus, file, false, activation_token).await;
            }
        }
        "default" | "open-dir" => {
            if let Some(file) = single_file {
                open_path_on_host(bus, file, true, activation_token).await;
            } else {
                open_path_on_host(bus, dir, false, activation_token).await;
            }
        }
        other => {
            tracing::debug!("[hyperclixd] ignoring unknown file notification action: {other}");
        }
    }
}

fn build_files_received_actions(
    open_dir_label: &str,
    open_file_label: &str,
    has_single_file: bool,
) -> Vec<(String, String)> {
    let mut actions = vec![
        ("default".to_owned(), open_dir_label.to_owned()),
        ("open-dir".to_owned(), open_dir_label.to_owned()),
    ];
    if has_single_file {
        actions.push(("open-file".to_owned(), open_file_label.to_owned()));
    }
    actions
}

/// Spawn a non-blocking desktop notification for a completed incoming file transfer.
pub(crate) fn spawn_files_received(
    daemon: HyperClixDaemon,
    locale: String,
    device_name: String,
    summary: TransferSummary,
    fallback_dir: PathBuf,
) {
    if summary.files.is_empty() {
        return;
    }
    tokio::spawn(async move {
        send_files_received(&daemon, &locale, &device_name, &summary, &fallback_dir).await;
    });
}

async fn send_files_received(
    daemon: &HyperClixDaemon,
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
            Some(first.path.clone()),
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
    let actions =
        build_files_received_actions(open_dir_label, open_file_label, single_file.is_some());

    let spec = NotifySpec {
        title,
        body,
        category: "transfer.complete",
        urgency: 1,
        expire_timeout_ms: -1,
        #[cfg(feature = "flatpak")]
        portal_priority: "normal",
        actions,
    };

    daemon
        .notification_hub()
        .await
        .send_detached(spec, NotificationAction::FilesReceived { single_file, dir })
        .await;
}

/// Spawn a critical desktop notification for an incoming phone call with Answer / Decline actions,
/// replacing it in place if caller metadata updates while ringing.
pub(crate) fn spawn_incoming_call(
    locale: String,
    device_id: String,
    controller: CallController,
    daemon: HyperClixDaemon,
) {
    tokio::spawn(send_incoming_call(locale, device_id, controller, daemon));
}

fn ringing_display(snap: Option<&CallSnapshot>) -> Option<(String, String)> {
    let call = snap.filter(|c| c.phase == CallPhase::Ringing)?;
    let caller = call
        .contact_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&call.number)
        .to_owned();
    Some((caller, call.host_device_name.clone()))
}

fn build_incoming_call_spec(locale: &str, caller: &str, device_name: &str) -> NotifySpec {
    let title = i18n::translate(locale, "notify.incomingCallTitle");
    let body = i18n::format(
        locale,
        "notify.incomingCallBody",
        &[("caller", caller), ("device", device_name)],
    );
    let answer_label = i18n::translate(locale, "notify.answerCall");
    let reject_label = i18n::translate(locale, "notify.rejectCall");
    let actions = vec![
        ("default".to_owned(), title.to_owned()),
        ("answer".to_owned(), answer_label.to_owned()),
        ("reject".to_owned(), reject_label.to_owned()),
    ];

    NotifySpec {
        title: title.to_owned(),
        body,
        category: "call.incoming",
        urgency: 2,
        expire_timeout_ms: 0,
        #[cfg(feature = "flatpak")]
        portal_priority: "urgent",
        actions,
    }
}

async fn send_incoming_call(
    locale: String,
    device_id: String,
    controller: CallController,
    daemon: HyperClixDaemon,
) {
    let mut rx = controller.subscribe();
    let Some(mut shown) = ringing_display(rx.borrow_and_update().as_ref()) else {
        return;
    };

    let spec = build_incoming_call_spec(&locale, &shown.0, &shown.1);
    let (done_tx, mut done_rx) = oneshot::channel();
    let hub = daemon.notification_hub().await;
    let Some(id) = hub
        .send(
            spec,
            NotificationAction::IncomingCall {
                daemon,
                device_id,
                controller,
                done: Some(done_tx),
            },
        )
        .await
    else {
        return;
    };

    let timeout = tokio::time::sleep(INCOMING_CALL_TIMEOUT);
    tokio::pin!(timeout);
    loop {
        tokio::select! {
            biased;
            _ = &mut done_rx => break,
            () = &mut timeout => {
                hub.close(id).await;
                break;
            }
            changed = rx.changed() => {
                if changed.is_err() {
                    hub.close(id).await;
                    break;
                }
                let next = ringing_display(rx.borrow_and_update().as_ref());
                match next {
                    Some(next) if next != shown => {
                        let spec = build_incoming_call_spec(&locale, &next.0, &next.1);
                        shown = next;
                        hub.update(id.clone(), spec).await;
                    }
                    Some(_) => {}
                    None => {
                        hub.close(id).await;
                        break;
                    }
                }
            }
        }
    }
}

async fn handle_incoming_call_action(
    daemon: &HyperClixDaemon,
    device_id: &str,
    controller: &CallController,
    key: &str,
) {
    match key {
        "answer" => {
            if let Err(err) = daemon.answer_call_for(device_id).await {
                tracing::warn!("[hyperclixd] notification answer failed: {err:#}");
            }
        }
        "reject" => {
            if let Err(err) = controller.reject().await {
                tracing::warn!("[hyperclixd] notification reject failed: {err:#}");
            }
        }
        "default" => daemon.launch_or_activate_ui(actions::SHOW).await,
        other => {
            tracing::debug!("[hyperclixd] ignoring unknown call notification action: {other}");
        }
    }
}

fn is_ringing(controller: &CallController) -> bool {
    controller
        .subscribe()
        .borrow()
        .as_ref()
        .is_some_and(|c| c.phase == CallPhase::Ringing)
}

async fn wait_ringing_ended(controller: &CallController) {
    let mut rx = controller.subscribe();
    if !rx
        .borrow_and_update()
        .as_ref()
        .is_some_and(|c| c.phase == CallPhase::Ringing)
    {
        return;
    }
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

fn format_with_device(device_name: &str, body: &str) -> String {
    let trimmed = device_name.trim();
    if trimmed.is_empty() {
        body.to_owned()
    } else {
        format!("{trimmed} · {body}")
    }
}

fn escape_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    fn file_action(name: &str) -> NotificationAction {
        NotificationAction::FilesReceived {
            single_file: Some(PathBuf::from(format!("/tmp/{name}"))),
            dir: PathBuf::from("/tmp"),
        }
    }

    #[test]
    fn escapes_xml_markup_characters() {
        assert_eq!(
            escape_markup("R&D <draft> & \"quote\""),
            "R&amp;D &lt;draft&gt; &amp; \"quote\""
        );
        assert_eq!(escape_markup("plain.txt"), "plain.txt");
    }

    #[test]
    fn builds_explicit_open_dir_and_optional_open_file_actions() {
        let single = build_files_received_actions("Open Folder", "Open File", true);
        assert_eq!(
            single,
            vec![
                ("default".into(), "Open Folder".into()),
                ("open-dir".into(), "Open Folder".into()),
                ("open-file".into(), "Open File".into()),
            ]
        );
        let multi = build_files_received_actions("Open Folder", "Open File", false);
        assert_eq!(
            multi,
            vec![
                ("default".into(), "Open Folder".into()),
                ("open-dir".into(), "Open Folder".into()),
            ]
        );
    }

    #[test]
    fn registry_retains_expired_file_notifs_and_honors_close_grace() {
        let mut reg = NotificationRegistry::new(2);
        reg.insert(1u32, file_action("a.txt"));
        reg.set_activation_token(&1, "tok-1".into());

        // Banner timeout (reason 1) must NOT evict file notification so Notification Center clicks work.
        assert!(!reg.should_evict_on_close(&1, CLOSE_REASON_EXPIRED));
        // User dismissal (reason 2) schedules grace eviction; action arriving during grace still succeeds.
        assert!(reg.should_evict_on_close(&1, 2));
        let now = Instant::now();
        reg.schedule_eviction(&1, now + Duration::from_secs(2));

        let invoked = reg
            .invoke(&1)
            .expect("file action still available during grace");
        match invoked {
            InvokedAction::FilesReceived {
                single_file,
                activation_token,
                ..
            } => {
                assert_eq!(single_file, Some(PathBuf::from("/tmp/a.txt")));
                assert_eq!(activation_token.as_deref(), Some("tok-1"));
            }
            InvokedAction::IncomingCall { .. } => panic!("unexpected variant"),
        }
        // Subsequent invoke (e.g. second click) still works before expiry, with consumed token cleared.
        match reg.invoke(&1).expect("file action remains reusable") {
            InvokedAction::FilesReceived {
                activation_token, ..
            } => assert!(activation_token.is_none()),
            InvokedAction::IncomingCall { .. } => panic!("unexpected variant"),
        }

        reg.prune_expired(now + Duration::from_secs(3));
        assert!(reg.invoke(&1).is_none());
    }

    #[test]
    fn registry_evicts_oldest_file_notifications_past_cap() {
        let mut reg = NotificationRegistry::new(2);
        reg.insert(10u32, file_action("1.txt"));
        reg.insert(20u32, file_action("2.txt"));
        reg.insert(30u32, file_action("3.txt"));

        assert!(reg.invoke(&10).is_none());
        assert!(reg.invoke(&20).is_some());
        assert!(reg.invoke(&30).is_some());

        reg.clear();
        assert!(reg.invoke(&20).is_none());
        assert!(!reg.contains(&20));
    }

    #[test]
    fn ringing_display_prefers_contact_name_and_tracks_ringing_phase() {
        use hyperclix_core::calling::CallDirection;

        let mut snap = CallSnapshot {
            number: "13800138000".into(),
            contact_name: None,
            host_device_name: "LoveU".into(),
            phase: CallPhase::Ringing,
            direction: CallDirection::Incoming,
            mic_muted: false,
            connected_at_ms: None,
        };
        assert_eq!(
            ringing_display(Some(&snap)),
            Some(("13800138000".into(), "LoveU".into()))
        );

        snap.contact_name = Some("Alice".into());
        assert_eq!(
            ringing_display(Some(&snap)),
            Some(("Alice".into(), "LoveU".into()))
        );

        let spec = build_incoming_call_spec("en-US", "Alice", "LoveU");
        assert_eq!(spec.category, "call.incoming");
        assert_eq!(spec.urgency, 2);
        assert_eq!(spec.expire_timeout_ms, 0);
        assert!(spec.body.contains("Alice"));
        assert!(spec.body.contains("LoveU"));

        snap.phase = CallPhase::Active;
        assert_eq!(ringing_display(Some(&snap)), None);
        assert_eq!(ringing_display(None), None);
    }
}
