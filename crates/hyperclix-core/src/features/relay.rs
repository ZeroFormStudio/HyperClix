//! Phone application relay over the Mirror CAST message channel.
//!
//! The phone advertises its foreground application as a `RelayApplication`
//! (Mirror type 22) on `com.xiaomi.mirror:cast`, followed by Browser (32),
//! Office (23) and generic intent (30) payloads. This monitor holds a shared
//! CAST lease so relay messages stay active independently of screen windows.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, RwLock},
    time::Duration,
};

use anyhow::{Context, ensure};
use prost::Message as _;
use tokio::{
    sync::{Mutex, broadcast},
    task::JoinHandle,
};

use crate::{
    Result,
    features::desktop::{AppOptions, Screen},
    paths,
    protocol::messages::mirror::{
        FrameDecoder, RelayAppIntent, RelayApplication, RelayBrowser, RelayOffice, SimpleEventMsg,
        TYPE_RELAY_APP, TYPE_RELAY_APP_INTENT, TYPE_RELAY_BROWSER, TYPE_RELAY_OFFICE,
        TYPE_SIMPLE_EVENT, decode_relay_application, open_mirror_from_send_app, simple_event,
    },
    session::{Channel, ChannelEvent, Session},
};

const EVENT_CHANNEL_SIZE: usize = 64;
const MAX_OFFICE_BYTES: u64 = 256 * 1024 * 1024;

pub use hyperclix_ipc::{RelayApp, RelayContent, RelayKind};

fn relay_kind_from_proto(value: u32) -> RelayKind {
    match value {
        1 => RelayKind::Browser,
        2 => RelayKind::Office,
        3 => RelayKind::Intent,
        _ => RelayKind::Mirror,
    }
}

#[derive(Clone, Debug, Default)]
pub struct RelayState {
    pub app: Option<RelayApp>,
    pub content: Option<RelayContent>,
    pub channel_id: Option<u32>,
    pub link_kind: Option<crate::LinkKind>,
}

#[derive(Clone, Debug)]
pub enum RelayEvent {
    AppChanged(Option<RelayApp>),
    Content(RelayContent),
    /// Phone requested a PC mirror window (reason=2 of prepare event 16).
    MirrorRequested {
        session_id: u64,
    },
    /// Phone accepted a send-app prepare; the phone now creates an app screen
    /// itself and the PC only attaches to it (reason=1).
    AttachRequested {
        session_id: u64,
    },
    Error(String),
    Closed(String),
}

/// What `RelayMonitor::open` did for the current relay state.
pub enum RelayOpened {
    App(Screen),
    External(String),
    File(PathBuf),
}

struct RelayRuntime {
    start: Mutex<()>,
    channel: Mutex<Option<Channel>>,
    reader: StdMutex<Option<JoinHandle<()>>>,
    state: RwLock<RelayState>,
    events: broadcast::Sender<RelayEvent>,
}

impl RelayRuntime {
    fn new() -> Self {
        let (events, _) = broadcast::channel(EVENT_CHANNEL_SIZE);
        Self {
            start: Mutex::new(()),
            channel: Mutex::new(None),
            reader: StdMutex::new(None),
            state: RwLock::new(RelayState::default()),
            events,
        }
    }

    fn emit(&self, event: RelayEvent) {
        let _ = self.events.send(event);
    }
}

/// One session-scoped relay listener.  It keeps the shared CAST lease alive
/// until `close`; dropping a clone alone does not stop the listener.
#[derive(Clone)]
pub struct RelayMonitor {
    runtime: Arc<RelayRuntime>,
    session: Session,
}

impl RelayMonitor {
    pub fn state(&self) -> RelayState {
        self.runtime.state.read().unwrap().clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<RelayEvent> {
        self.runtime.events.subscribe()
    }

    /// Open the current application in a standalone Mirror app window.
    pub async fn open_app(&self, options: AppOptions) -> Result<Screen> {
        let app = self
            .state()
            .app
            .context("no relayable app currently available on phone")?;
        ensure!(!app.package.is_empty(), "relay app package name is empty");
        tracing::info!(
            "[relay] open app package={} name={} kind={:?}",
            app.package,
            app.name,
            app.kind
        );
        Screen::open_app(&self.session, &app.package, options).await
    }

    /// Handle the last relayed Browser/Office/Intent payload locally via the system opener.
    /// Returns `Ok(None)` when the relay should fall back to opening an Android app window.
    pub async fn open_external_content(&self) -> Result<Option<RelayOpened>> {
        let Some(content) = self.state().content else {
            return Ok(None);
        };
        match content {
            RelayContent::Browser { url, .. } => {
                if is_network_url(&url) {
                    open_external(&url)?;
                    tracing::info!("[relay] opened browser url={url}");
                    return Ok(Some(RelayOpened::External(url)));
                }
                tracing::info!(
                    "[relay] browser payload is not a network URL, fallback to app: {url}"
                );
            }
            RelayContent::Office {
                office_type,
                url,
                path,
                size,
                session_id,
                ..
            } => {
                ensure!(!url.is_empty(), "relayed WPS message has no download URL");
                let file = download_office(&url, &path, office_type, size, session_id).await?;
                open_external(&file.to_string_lossy())?;
                tracing::info!("[relay] opened office file={}", file.display());
                return Ok(Some(RelayOpened::File(file)));
            }
            RelayContent::Intent { uri, .. } => {
                if is_network_url(&uri) {
                    open_external(&uri)?;
                    tracing::info!("[relay] opened intent uri={uri}");
                    return Ok(Some(RelayOpened::External(uri)));
                }
                tracing::info!(
                    "[relay] intent URI is not supported by system opener, fallback to app: {uri}"
                );
            }
        }
        Ok(None)
    }

    /// Open the last relayed payload locally. Browser URLs and Office files are
    /// launched with the system opener; ordinary apps fall back to an app screen.
    pub async fn open(&self, options: AppOptions) -> Result<RelayOpened> {
        if let Some(opened) = self.open_external_content().await? {
            return Ok(opened);
        }
        let screen = self.open_app(options).await?;
        Ok(RelayOpened::App(screen))
    }

    /// Stop the reader and release this feature's CAST lease.
    pub async fn close(&self) {
        if let Some(channel) = self.runtime.channel.lock().await.take() {
            tracing::info!("[relay] closing cast channel id={}", channel.id());
            let _ = channel.close().await;
        }
        if let Some(reader) = self.runtime.reader.lock().unwrap().take() {
            reader.abort();
        }
        let mut state = self.runtime.state.write().unwrap();
        state.app = None;
        state.content = None;
        state.channel_id = None;
        state.link_kind = None;
    }
}

impl Session {
    /// Start (or reuse) the session scoped app-relay listener.
    pub async fn relay_monitor(&self) -> Result<RelayMonitor> {
        let runtime = self.extension::<RelayRuntime>();
        let _start = runtime.start.lock().await;
        if runtime
            .channel
            .lock()
            .await
            .as_ref()
            .is_some_and(|channel| !channel.is_closed())
        {
            return Ok(RelayMonitor {
                runtime: runtime.clone(),
                session: self.clone(),
            });
        }
        let channel = self.open_cast().await?;
        let incoming = channel.subscribe();
        {
            let mut state = runtime.state.write().unwrap();
            state.channel_id = Some(channel.id());
            state.link_kind = Some(channel.link_kind());
            state.app = None;
            state.content = None;
        }
        *runtime.channel.lock().await = Some(channel.clone());
        tracing::info!(
            "[relay] listening cast channel id={} service={}",
            channel.id(),
            channel.service()
        );
        let reader = tokio::spawn(read_loop(runtime.clone(), channel, incoming));
        *runtime.reader.lock().unwrap() = Some(reader);
        Ok(RelayMonitor {
            runtime: runtime.clone(),
            session: self.clone(),
        })
    }
}

async fn read_loop(
    runtime: Arc<RelayRuntime>,
    channel: Channel,
    mut incoming: broadcast::Receiver<ChannelEvent>,
) {
    let mut decoder = FrameDecoder::default();
    let close_reason = loop {
        let bytes = match incoming.recv().await {
            Ok(ChannelEvent::Data(bytes)) => bytes,
            Ok(ChannelEvent::Closed(reason)) => {
                tracing::info!("[relay] cast channel id={} closed: {reason}", channel.id());
                break reason;
            }
            Err(broadcast::error::RecvError::Lagged(count)) => {
                tracing::warn!(
                    "[relay] cast channel id={} lagged {count} events",
                    channel.id()
                );
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => {
                tracing::info!(
                    "[relay] cast channel id={} event stream ended",
                    channel.id()
                );
                break "CAST event stream ended".into();
            }
        };
        let frames = match decoder.feed(&bytes) {
            Ok(frames) => frames,
            Err(error) => {
                tracing::warn!(
                    "[relay] cast channel id={} framing failed: {error:#}",
                    channel.id()
                );
                let reason = format!("relay packet framing failed: {error:#}");
                runtime.emit(RelayEvent::Error(reason.clone()));
                break reason;
            }
        };
        for frame in frames {
            dispatch_relay_frame(&runtime, &channel, frame.message_type, &frame.payload).await;
        }
    };
    {
        let mut guard = runtime.channel.lock().await;
        if guard
            .as_ref()
            .is_some_and(|current| current.id() == channel.id())
        {
            guard.take();
        }
    }
    let _ = channel.close().await;
    {
        let mut state = runtime.state.write().unwrap();
        state.channel_id = None;
        state.link_kind = None;
    }
    runtime.emit(RelayEvent::Closed(close_reason));
}

async fn dispatch_relay_frame(
    runtime: &Arc<RelayRuntime>,
    channel: &Channel,
    message_type: u8,
    payload: &[u8],
) {
    match message_type {
        TYPE_SIMPLE_EVENT => handle_simple_event(runtime, channel, payload).await,
        TYPE_RELAY_APP => handle_relay_app(runtime, payload),
        TYPE_RELAY_BROWSER => handle_relay_browser(runtime, channel, payload).await,
        TYPE_RELAY_OFFICE => handle_relay_office(runtime, channel, payload).await,
        TYPE_RELAY_APP_INTENT => handle_relay_intent(runtime, channel, payload).await,
        other => log_ignored_frame(other, payload),
    }
}

async fn handle_simple_event(runtime: &RelayRuntime, channel: &Channel, payload: &[u8]) {
    let event = match SimpleEventMsg::decode(payload) {
        Ok(event) => event,
        Err(error) => {
            tracing::warn!(
                "[relay] SimpleEvent parse failed bytes={} error={error:#}",
                payload.len()
            );
            return;
        }
    };
    if event.event() != 16 {
        tracing::debug!(
            "[relay] ignore SimpleEvent event={} session={} value={}",
            event.event(),
            event.session_id(),
            event.int_value()
        );
        return;
    }
    let session_id = event.session_id();
    let reason = event.int_value();
    tracing::info!(
        "[relay] prepare advanced connection session={session_id} reason={reason} channel={}",
        channel.id()
    );
    if let Err(error) = channel.send(&simple_event(session_id, 17, 1)).await {
        tracing::warn!("[relay] prepare response failed session={session_id} error={error:#}");
    } else {
        tracing::info!("[relay] prepare accepted session={session_id} reason={reason}");
    }
    if reason == 1 {
        if let Err(error) = channel.send(&open_mirror_from_send_app()).await {
            tracing::warn!(
                "[relay] send-app ScreenAction failed session={session_id} error={error:#}"
            );
        } else {
            tracing::info!("[relay] send-app ScreenAction sent session={session_id}");
        }
    }
    match reason {
        2 => runtime.emit(RelayEvent::MirrorRequested { session_id }),
        // reason=1: the phone creates the app screen after the ScreenAction; the PC attaches to it.
        1 => runtime.emit(RelayEvent::AttachRequested { session_id }),
        _ => {}
    }
}

fn handle_relay_app(runtime: &RelayRuntime, payload: &[u8]) {
    let (application, legacy_track_time) = match decode_relay_application(payload) {
        Ok(decoded) => decoded,
        Err(error) => {
            tracing::warn!(
                "[relay] RelayApplication parse failed bytes={} error={error:#}",
                payload.len()
            );
            runtime.emit(RelayEvent::Error(format!(
                "failed to decode app relay message: {error:#}"
            )));
            return;
        }
    };
    if let Some(raw) = legacy_track_time {
        tracing::debug!(
            "[relay] RelayApplication field 8 used legacy varint={raw}; ignoring track_time"
        );
    }
    tracing::debug!(
        "[relay] recv RelayApplication bytes={} package={} name={} kind={} is_relay={} hide_icon={} no_icon={} sub_screen={} handoff={} pin={} unregister={} icon_bytes={} start={} send={}",
        payload.len(),
        application.process_name(),
        application.app_name(),
        application.kind(),
        application.is_relay(),
        application.is_hide_icon(),
        application.no_icon(),
        application.support_sub_screen(),
        application.support_handoff(),
        application.support_pin(),
        application.unregister_relay(),
        application.app_icon().len(),
        application
            .track_time
            .as_ref()
            .map_or(0, |time| time.start_time()),
        application
            .track_time
            .as_ref()
            .map_or(0, |time| time.send_time()),
    );
    apply_application(runtime, application);
}

async fn handle_relay_browser(runtime: &Arc<RelayRuntime>, channel: &Channel, payload: &[u8]) {
    let browser = match RelayBrowser::decode(payload) {
        Ok(browser) => browser,
        Err(error) => {
            tracing::warn!(
                "[relay] RelayBrowser parse failed bytes={} error={error:#}",
                payload.len()
            );
            runtime.emit(RelayEvent::Error(format!(
                "failed to decode browser relay message: {error:#}"
            )));
            return;
        }
    };
    let session_id = browser.session_id();
    let url_type = browser.url_type();
    let cookie_len = browser.cookie().len();
    let url = browser.url.unwrap_or_default();
    let package = browser.package.unwrap_or_default();
    tracing::info!(
        "[relay] recv RelayBrowser bytes={} package={package} url_type={url_type} url={url} cookie_len={cookie_len} targets={:?} session={session_id}",
        payload.len(),
        browser.target_packages,
    );
    let content = RelayContent::Browser {
        url,
        url_type,
        cookie_len,
        targets: browser.target_packages,
        package,
        session_id,
    };
    apply_content(runtime, content, session_id, channel).await;
}

async fn handle_relay_office(runtime: &Arc<RelayRuntime>, channel: &Channel, payload: &[u8]) {
    let office = match RelayOffice::decode(payload) {
        Ok(office) => office,
        Err(error) => {
            tracing::warn!(
                "[relay] RelayOffice parse failed bytes={} error={error:#}",
                payload.len()
            );
            runtime.emit(RelayEvent::Error(format!(
                "failed to decode WPS relay message: {error:#}"
            )));
            return;
        }
    };
    let session_id = office.session_id();
    let office_type = office.office_type();
    let size = office.download_size();
    let progress_page = office.progress_page();
    let progress_range = office.progress_range();
    let use_adv = office.use_adv();
    let url = office.download_url.unwrap_or_default();
    let path = office.download_path.unwrap_or_default();
    let progress_string = office.progress_string.unwrap_or_default();
    let package = office.package.unwrap_or_default();
    tracing::info!(
        "[relay] recv RelayOffice bytes={} package={package} office_type={office_type} url={url} path={path} size={size} progress_page={progress_page} progress_range={progress_range} progress={progress_string} session={session_id} use_adv={use_adv}",
        payload.len(),
    );
    let content = RelayContent::Office {
        office_type,
        url,
        path,
        size,
        progress_page,
        progress_range,
        progress_string,
        package,
        session_id,
    };
    apply_content(runtime, content, session_id, channel).await;
}

async fn handle_relay_intent(runtime: &Arc<RelayRuntime>, channel: &Channel, payload: &[u8]) {
    let intent = match RelayAppIntent::decode(payload) {
        Ok(intent) => intent,
        Err(error) => {
            tracing::warn!(
                "[relay] RelayAppIntent parse failed bytes={} error={error:#}",
                payload.len()
            );
            runtime.emit(RelayEvent::Error(format!(
                "failed to decode app intent relay message: {error:#}"
            )));
            return;
        }
    };
    let session_id = intent.session_id();
    let signature_len = intent.signature().len();
    let uri = intent.uri.unwrap_or_default();
    let package = intent.package.unwrap_or_default();
    tracing::info!(
        "[relay] recv RelayAppIntent bytes={} package={package} uri={uri} targets={:?} signature_len={signature_len} session={session_id}",
        payload.len(),
        intent.target_packages,
    );
    let content = RelayContent::Intent {
        uri,
        signature_len,
        targets: intent.target_packages,
        package,
        session_id,
    };
    apply_content(runtime, content, session_id, channel).await;
}

fn log_ignored_frame(message_type: u8, payload: &[u8]) {
    if message_type == 6 && payload.is_empty() {
        return;
    }
    let preview_len = payload.len().min(64);
    let hex: String = payload[..preview_len]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    tracing::debug!(
        "[relay] ignore cast message type={message_type} bytes={} hex={hex}",
        payload.len()
    );
}

fn apply_application(runtime: &RelayRuntime, application: RelayApplication) {
    let app = RelayApp {
        kind: relay_kind_from_proto(application.kind()),
        is_relay: application.is_relay(),
        hide_icon: application.is_hide_icon(),
        support_sub_screen: application.support_sub_screen(),
        support_handoff: application.support_handoff(),
        support_pin: application.support_pin(),
        unregister: application.unregister_relay(),
        start_time: application
            .track_time
            .as_ref()
            .map_or(0, |time| time.start_time()),
        send_time: application
            .track_time
            .as_ref()
            .map_or(0, |time| time.send_time()),
        package: application.process_name.unwrap_or_default(),
        name: application.app_name.unwrap_or_default(),
        description: application.description.unwrap_or_default(),
        icon: application.app_icon.unwrap_or_default(),
    };
    let mut state = runtime.state.write().unwrap();
    let same_current = state
        .app
        .as_ref()
        .is_some_and(|current| current.package == app.package);
    if app.package == "com.miui.home" {
        tracing::info!("[relay] app cleared reason=home");
        state.app = None;
        state.content = None;
        runtime.emit(RelayEvent::AppChanged(None));
        return;
    }
    if app.unregister || app.hide_icon {
        if same_current {
            tracing::info!(
                "[relay] app cleared package={} reason={}",
                app.package,
                if app.unregister {
                    "unregister"
                } else {
                    "hide_icon"
                }
            );
            state.app = None;
            state.content = None;
            runtime.emit(RelayEvent::AppChanged(None));
        } else {
            tracing::info!(
                "[relay] ignore clear for package={} reason={} current={:?}",
                app.package,
                if app.unregister {
                    "unregister"
                } else {
                    "hide_icon"
                },
                state.app.as_ref().map(|current| current.package.as_str())
            );
        }
        return;
    }
    if app.package.is_empty() {
        tracing::warn!("[relay] ignore RelayApplication without package");
        return;
    }
    if app.name.is_empty() && app.icon.is_empty() && !app.is_relay && !app.support_sub_screen {
        tracing::info!(
            "[relay] ignore app without name/icon package={} is_relay={} sub_screen={}",
            app.package,
            app.is_relay,
            app.support_sub_screen
        );
        return;
    }
    let changed = state
        .app
        .as_ref()
        .is_none_or(|previous| previous.package != app.package || previous.name != app.name);
    if state
        .app
        .as_ref()
        .is_some_and(|previous| previous.package != app.package)
    {
        state.content = None;
    }
    state.app = Some(app.clone());
    tracing::info!(
        "[relay] current app package={} name={} kind={:?} is_relay={} sub_screen={} handoff={} changed={changed}",
        app.package,
        app.name,
        app.kind,
        app.is_relay,
        app.support_sub_screen,
        app.support_handoff,
    );
    runtime.emit(RelayEvent::AppChanged(Some(app)));
}

async fn apply_content(
    runtime: &Arc<RelayRuntime>,
    content: RelayContent,
    session_id: u64,
    channel: &Channel,
) {
    {
        let mut state = runtime.state.write().unwrap();
        if let Some(current) = state.app.as_ref()
            && !content.package().is_empty()
            && content.package() != current.package
        {
            tracing::info!(
                "[relay] ignore content package={} current={}",
                content.package(),
                current.package
            );
            return;
        }
        state.content = Some(content.clone());
    }
    tracing::info!(
        "[relay] content stored session={} type={}",
        session_id,
        match &content {
            RelayContent::Browser { .. } => "browser",
            RelayContent::Office { .. } => "office",
            RelayContent::Intent { .. } => "intent",
        }
    );
    runtime.emit(RelayEvent::Content(content));
    if session_id == 0 {
        return;
    }
    let ack = simple_event(session_id, 15, 1);
    match channel.send(&ack).await {
        Ok(()) => tracing::info!("[relay] ack session={session_id} result=1"),
        Err(error) => {
            tracing::warn!("[relay] ack session={session_id} failed: {error:#}");
            runtime.emit(RelayEvent::Error(format!(
                "failed to send app relay acknowledgment: {error:#}"
            )));
        }
    }
}

fn is_network_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

fn open_external(target: &str) -> Result<()> {
    ensure!(!target.is_empty(), "open target is empty");
    open::that_detached(target)
        .with_context(|| format!("failed to open relay target: {target}"))?;
    tracing::info!("[relay] opened target={target}");
    Ok(())
}

async fn download_office(
    url: &str,
    download_path: &str,
    office_type: u32,
    expected_size: u64,
    session_id: u64,
) -> Result<PathBuf> {
    ensure!(
        url.starts_with("http://") || url.starts_with("https://"),
        "unsupported WPS download URL: {url}"
    );
    let directory = paths::cache_dir().join("relay");
    tokio::fs::create_dir_all(&directory)
        .await
        .with_context(|| {
            format!(
                "failed to create relay cache directory: {}",
                directory.display()
            )
        })?;
    let file_name = office_file_name(download_path, office_type, session_id);
    let target = directory.join(&file_name);
    tracing::info!(
        "[relay] office download start url={url} path={} expected={} bytes",
        target.display(),
        expected_size
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .context("failed to build WPS download client")?;
    let mut response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to download WPS file: {url}"))?;
    let status = response.status();
    ensure!(status.is_success(), "WPS download returned HTTP {status}");
    if let Some(length) = response.content_length() {
        ensure!(
            length <= MAX_OFFICE_BYTES,
            "WPS file too large: {length} bytes"
        );
    }
    let tmp_path = directory.join(format!(".{file_name}.part-{}", uuid::Uuid::new_v4()));
    let mut file = tokio::fs::File::create(&tmp_path)
        .await
        .with_context(|| format!("failed to create WPS temp file: {}", tmp_path.display()))?;
    let mut downloaded: u64 = 0;
    let stream_result: Result<()> = async {
        use tokio::io::AsyncWriteExt as _;
        while let Some(chunk) = response
            .chunk()
            .await
            .with_context(|| format!("failed to read WPS file: {url}"))?
        {
            downloaded = downloaded
                .checked_add(chunk.len() as u64)
                .filter(|&total| total <= MAX_OFFICE_BYTES)
                .ok_or_else(|| {
                    anyhow::anyhow!("WPS file too large: exceeds {MAX_OFFICE_BYTES} bytes")
                })?;
            file.write_all(&chunk)
                .await
                .with_context(|| format!("failed to write WPS file: {}", tmp_path.display()))?;
        }
        file.flush()
            .await
            .with_context(|| format!("failed to flush WPS file: {}", tmp_path.display()))?;
        Ok(())
    }
    .await;
    drop(file);
    if let Err(error) = stream_result {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(error);
    }
    if let Err(error) = tokio::fs::rename(&tmp_path, &target).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(anyhow::Error::new(error)
            .context(format!("failed to save WPS file: {}", target.display())));
    }
    tracing::info!(
        "[relay] office download complete path={} bytes={downloaded} session={session_id}",
        target.display(),
    );
    Ok(target)
}

const ALLOWED_OFFICE_EXTENSIONS: &[&str] = &[
    "doc", "docx", "wps", "rtf", "odt", "xls", "xlsx", "et", "csv", "ods", "ppt", "pptx", "dps",
    "odp", "pdf", "txt", "md",
];

fn office_file_name(download_path: &str, office_type: u32, session_id: u64) -> String {
    let fallback_ext = match office_type {
        0 => "doc",
        1 => "xls",
        2 => "ppt",
        3 => "pdf",
        4 => "txt",
        _ => "bin",
    };
    let base = Path::new(download_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let sanitized: String = base
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_start_matches('.');
    if trimmed.is_empty() {
        return format!("relay-{session_id}.{fallback_ext}");
    }
    let ext_allowed = Path::new(trimmed)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ALLOWED_OFFICE_EXTENSIONS
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(ext))
        });
    if ext_allowed {
        trimmed.to_owned()
    } else {
        let stem = Path::new(trimmed)
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("relay");
        format!("{stem}.{fallback_ext}")
    }
}

impl Default for RelayRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for RelayOpened {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::App(screen) => formatter
                .debug_tuple("App")
                .field(&screen.configuration().screen_id)
                .finish(),
            Self::External(value) => formatter.debug_tuple("External").field(value).finish(),
            Self::File(path) => formatter.debug_tuple("File").field(path).finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::office_file_name;

    #[test]
    fn office_file_name_allows_safe_extensions_and_replaces_unsafe_ones() {
        assert_eq!(office_file_name("/sdcard/report.docx", 0, 1), "report.docx");
        assert_eq!(office_file_name("Deck.PPTX", 2, 1), "Deck.PPTX");
        assert_eq!(office_file_name("notes", 4, 7), "notes.txt");
        assert_eq!(office_file_name("/tmp/evil.desktop", 3, 9), "evil.pdf");
        assert_eq!(office_file_name(".hidden.sh", 0, 9), "hidden.doc");
        assert_eq!(office_file_name("..", 1, 42), "relay-42.xls");
        assert_eq!(office_file_name("", 3, 42), "relay-42.pdf");
    }
}
