//! Mirror desktop and independent application screens.

use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail};
use prost::Message as _;
use tokio::sync::{Notify, broadcast, watch};

use super::audio;
pub use super::input::MouseAction;
use super::{AppOptions, ScreenConfiguration, ScreenEvent};
use crate::{
    Result,
    protocol::messages::mirror::{
        FrameDecoder, ScreenCommand, ScreenUpdate, TYPE_SCREEN, screen_ack,
    },
    session::{Channel, ChannelEvent, Session},
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ScreenKey {
    Desktop,
    App(String),
    Attach(u64),
}

#[derive(Default)]
pub(crate) struct ScreenRegistry {
    pub(super) creating: tokio::sync::Mutex<()>,
    pub(super) active: Mutex<BTreeSet<ScreenKey>>,
    pub(super) next_attach: AtomicU64,
}

pub(super) struct ScreenRegistration {
    pub(super) registry: Arc<ScreenRegistry>,
    pub(super) key: ScreenKey,
    released: AtomicBool,
}

impl ScreenRegistration {
    fn acquire(registry: Arc<ScreenRegistry>, key: ScreenKey) -> Result<Self> {
        if !registry.active.lock().unwrap().insert(key.clone()) {
            bail!("this app or desktop mirror is already open; close the existing window first");
        }
        Ok(Self {
            registry,
            key,
            released: AtomicBool::new(false),
        })
    }

    fn release(&self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            self.registry.active.lock().unwrap().remove(&self.key);
        }
    }
}

impl Drop for ScreenRegistration {
    fn drop(&mut self) {
        self.release();
    }
}

pub(super) struct ScreenInner {
    session: Session,
    pub(super) channel: Channel,
    pub(super) package: Option<String>,
    configuration: watch::Receiver<ScreenConfiguration>,
    pub(super) events: broadcast::Sender<ScreenEvent>,
    stopped: AtomicBool,
    stop: Arc<Notify>,
    pub(super) registration: ScreenRegistration,
    pub(super) audio_focus: Arc<Mutex<Option<audio::AudioFocus>>>,
}

impl Drop for ScreenInner {
    fn drop(&mut self) {
        self.stop.notify_one();
    }
}

#[derive(Clone)]
pub struct Screen {
    pub(super) inner: Arc<ScreenInner>,
}

impl Screen {
    pub async fn open_desktop(session: &Session) -> Result<Self> {
        Self::open(session, None, AppOptions::default(), false).await
    }

    /// Attach to a screen initiated by the phone (event 16, reason=1):
    /// replies with event 17 and an open-mirror-screen action,
    /// then consumes the phone's type-5 screen configuration instead of creating a screen.
    pub async fn attach(session: &Session) -> Result<Self> {
        Self::open(session, None, AppOptions::default(), true).await
    }

    pub async fn open_app(session: &Session, package: &str, options: AppOptions) -> Result<Self> {
        if package.is_empty() {
            bail!("app package name cannot be empty");
        }
        if options.width.is_some() != options.height.is_some() {
            bail!(
                "specify both width and height for a custom resolution, or leave both empty to follow phone resolution"
            );
        }
        if options.width == Some(0) || options.height == Some(0) || options.density == Some(0) {
            bail!(
                "custom app dimensions and density must be greater than 0 (leave empty to use phone defaults)"
            );
        }
        Self::open(session, Some(package.to_owned()), options, false).await
    }

    async fn open(
        session: &Session,
        package: Option<String>,
        options: AppOptions,
        attach: bool,
    ) -> Result<Self> {
        let registry = session.extension::<ScreenRegistry>();
        let _creating = registry.creating.lock().await;
        let key = if attach {
            ScreenKey::Attach(registry.next_attach.fetch_add(1, Ordering::Relaxed))
        } else if let Some(pkg) = &package {
            ScreenKey::App(pkg.clone())
        } else {
            ScreenKey::Desktop
        };
        let registration = ScreenRegistration::acquire(registry.clone(), key)?;
        let channel = session.open_cast().await?;
        let incoming = channel.subscribe();
        let requested_package = package.clone();
        let initial = ScreenConfiguration {
            phone_ip: channel.peer_ip(),
            screen_id: 0,
            session_id: 0,
            port: 0,
            width: 0,
            height: 0,
            real_width: 0,
            real_height: 0,
            landscape: false,
            app_name: String::new(),
            configuration: 0,
            support_max: 0,
            supports_volume: false,
            volume_value: 0,
        };
        let (config_tx, config_rx) = watch::channel(initial);
        let (events, _) = broadcast::channel(128);
        let audio_registry = registry.clone();
        let audio_focus = Arc::new(Mutex::new(None));
        let screen = Self {
            inner: Arc::new(ScreenInner {
                session: session.clone(),
                channel: channel.clone(),
                package,
                configuration: config_rx.clone(),
                events: events.clone(),
                stopped: AtomicBool::new(false),
                stop: Arc::new(Notify::new()),
                registration,
                audio_focus: audio_focus.clone(),
            }),
        };
        let stop = screen.inner.stop.clone();
        tokio::spawn(run_screen_reader(ScreenReaderCtx {
            channel,
            incoming,
            stop,
            attach,
            requested_package,
            audio_registry,
            audio_focus,
            config_tx,
            events,
        }));
        if attach {
            tracing::info!(
                "[screen=pending cast={}] attach: waiting for the phone to create the screen",
                screen.inner.channel.id()
            );
        }
        let request = if let Some(package) = &screen.inner.package {
            let width = options.width.unwrap_or(0);
            let height = options.height.unwrap_or(0);
            let density = options.density.unwrap_or(0);
            tracing::info!(
                "[screen=pending cast={}] create requested: type=app package={:?} size={}x{} density={}",
                screen.inner.channel.id(),
                package,
                width,
                height,
                density,
            );
            ScreenCommand::App {
                package: package.clone(),
                width,
                height,
                density,
                screen_id: 0,
                resize: false,
                prefer_phone_ime: options.prefer_phone_ime,
            }
            .encode()
        } else {
            tracing::info!(
                "[screen=pending cast={}] create requested: type=desktop attach={attach}",
                screen.inner.channel.id(),
            );
            ScreenCommand::Desktop.encode()
        };
        if !attach && let Err(error) = screen.inner.channel.send(&request).await {
            tracing::info!(
                "[screen=pending cast={}] create send failed: {error:#}",
                screen.inner.channel.id()
            );
            let _ = screen.close().await;
            return Err(error);
        }
        let mut ready = config_rx;
        let is_app = screen.inner.package.is_some();
        let result = tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                {
                    let config = ready.borrow();
                    match config.configuration {
                        3 => bail!("phone ended screen"),
                        7 if config.support_max != 0 => {
                            bail!("phone screen mirror limit reached (max {})", config.support_max)
                        }
                        7 => bail!("phone screen mirror limit reached"),
                        _ if config.port != 0 => return Ok(()),
                        _ => {}
                    }
                }
                ready.changed().await.context("screen configuration channel closed")?;
            }
        })
        .await
        .with_context(|| {
            if is_app {
                "timed out waiting for phone to create app screen (verify the app is installed on the phone)"
            } else {
                "timed out waiting for phone to create screen"
            }
        })
        .and_then(|r| r);
        if let Err(error) = result {
            tracing::info!(
                "[screen={} cast={}] create failed: {error:#}",
                screen.configuration().screen_id,
                screen.inner.channel.id()
            );
            let _ = screen.close().await;
            return Err(error);
        }
        tracing::info!(
            "[screen={} cast={}] create ready",
            screen.configuration().screen_id,
            screen.inner.channel.id()
        );
        Ok(screen)
    }

    /// Local IPv4 bound to this screen's underlying CAST link (`LAN` or `Direct`).
    pub fn local_ip(&self) -> std::net::Ipv4Addr {
        self.inner.channel.local_ip()
    }

    /// Linux interface bound to this screen's underlying CAST link (`LAN` or `Direct`).
    pub fn bind_iface(&self) -> Option<String> {
        self.inner.channel.bind_iface().map(str::to_owned)
    }

    pub fn link_kind(&self) -> Option<crate::session::LinkKind> {
        Some(self.inner.channel.link_kind())
    }

    /// Latest configuration from the phone. Its port opens the separate RTSP
    /// media connection; no port or screen/session ID is supplied by the UI.
    pub fn configuration(&self) -> ScreenConfiguration {
        self.inner.configuration.borrow().clone()
    }
    pub fn subscribe(&self) -> broadcast::Receiver<ScreenEvent> {
        self.inner.events.subscribe()
    }
    pub(crate) fn session(&self) -> &Session {
        &self.inner.session
    }

    /// Close this screen and release its CAST channel.
    pub async fn close(&self) -> Result<()> {
        if self.inner.stopped.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let mut configuration = self.inner.configuration.clone();
        let cfg = configuration.borrow().clone();
        let assigned = cfg.port != 0 && (self.inner.package.is_none() || cfg.screen_id != 0);
        let send = if !assigned {
            tracing::info!(
                "[screen=pending cast={}] close: no assigned screen; skipping CLOSE_SCREEN",
                self.inner.channel.id()
            );
            Ok(())
        } else if cfg.configuration == 3 {
            tracing::info!(
                "[screen={} cast={}] close: ON_HIDE already received",
                cfg.screen_id,
                self.inner.channel.id()
            );
            Ok(())
        } else {
            let cmd = if cfg.screen_id != 0 {
                tracing::info!(
                    "[screen={} cast={}] DESTROY_SCREEN sending: session={}",
                    cfg.screen_id,
                    self.inner.channel.id(),
                    cfg.session_id
                );
                ScreenCommand::Destroy {
                    session_id: cfg.session_id,
                    screen_id: cfg.screen_id,
                }
            } else {
                tracing::info!(
                    "[screen={} cast={}] CLOSE_SCREEN sending: session={}",
                    cfg.screen_id,
                    self.inner.channel.id(),
                    cfg.session_id
                );
                ScreenCommand::Close {
                    session_id: cfg.session_id,
                    screen_id: cfg.screen_id,
                }
            };
            self.inner.channel.send(&cmd.encode()).await
        };
        if let Err(error) = &send {
            tracing::info!(
                "[screen={} cast={}] close/destroy command failed: {error:#}",
                cfg.screen_id,
                self.inner.channel.id()
            );
        }
        // CLOSE_SCREEN completes asynchronously on the phone. Keep the CAST
        // lease and reader alive for its matching ON_HIDE before releasing the
        // last SDK owner or allowing the same App to be opened again.
        let hidden = if send.is_ok() && assigned {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if configuration.borrow().configuration == 3 {
                        return Ok(());
                    }
                    configuration.changed().await.context(
                        "configuration channel closed while waiting for phone to close screen",
                    )?;
                }
            })
            .await
            .context("timed out waiting for phone to close screen")
            .and_then(|result| result)
        } else {
            Ok(())
        };
        if send.is_ok() && assigned {
            match &hidden {
                Ok(()) => tracing::info!(
                    "[screen={} cast={}] close confirmed: ON_HIDE",
                    cfg.screen_id,
                    self.inner.channel.id()
                ),
                Err(error) => tracing::info!(
                    "[screen={} cast={}] close confirmation failed: {error:#}",
                    cfg.screen_id,
                    self.inner.channel.id()
                ),
            }
        }
        self.inner.stop.notify_one();
        tracing::info!(
            "[screen={} cast={}] releasing CAST lease",
            cfg.screen_id,
            self.inner.channel.id()
        );
        let close = self.inner.channel.close().await;
        self.inner.registration.release();
        match &close {
            Ok(()) => tracing::info!(
                "[screen={} cast={}] CAST lease released",
                cfg.screen_id,
                self.inner.channel.id()
            ),
            Err(error) => tracing::info!(
                "[screen={} cast={}] CAST lease release failed: {error:#}",
                cfg.screen_id,
                self.inner.channel.id()
            ),
        }
        // Closing a PC main-screen mirror (`screen_id == 0`) leaves peer-side mirror
        // call-relay suppression active until the CAST channel itself closes; recycle
        // CAST once no mirror screens remain so incoming calls ring on the PC again.
        if self.inner.package.is_none()
            && cfg.screen_id == 0
            && self.inner.session.calling_enabled()
        {
            let _creating = self.inner.registration.registry.creating.lock().await;
            if self
                .inner
                .registration
                .registry
                .active
                .lock()
                .unwrap()
                .is_empty()
            {
                self.inner.session.reset_cast_for_idle_mirror().await;
            }
        }
        let _ = self
            .inner
            .events
            .send(ScreenEvent::Closed("screen closed".into()));
        send.and(hidden).and(close)
    }
}

impl Session {
    pub async fn open_desktop(&self) -> Result<Screen> {
        Screen::open_desktop(self).await
    }
    pub async fn attach_screen(&self) -> Result<Screen> {
        Screen::attach(self).await
    }
    pub async fn open_app(&self, package: &str, options: AppOptions) -> Result<Screen> {
        Screen::open_app(self, package, options).await
    }
}

struct ScreenReaderCtx {
    channel: Channel,
    incoming: broadcast::Receiver<ChannelEvent>,
    stop: Arc<Notify>,
    attach: bool,
    requested_package: Option<String>,
    audio_registry: Arc<ScreenRegistry>,
    audio_focus: Arc<Mutex<Option<audio::AudioFocus>>>,
    config_tx: watch::Sender<ScreenConfiguration>,
    events: broadcast::Sender<ScreenEvent>,
}

async fn run_screen_reader(mut ctx: ScreenReaderCtx) {
    let mut decoder = FrameDecoder::default();
    let mut assigned = (!ctx.attach && ctx.requested_package.is_none()).then_some(0);
    loop {
        let bytes = tokio::select! {
            _ = ctx.stop.notified() => break,
            message = ctx.incoming.recv() => match message {
                Ok(ChannelEvent::Data(bytes)) => bytes,
                Ok(ChannelEvent::Closed(reason)) => {
                    tracing::info!("[screen={assigned:?} cast={}] CAST channel closed", ctx.channel.id());
                    let _ = ctx.events.send(ScreenEvent::Closed(reason));
                    break;
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        "[screen={assigned:?} cast={}] CAST channel lagged by {skipped} events; continuing",
                        ctx.channel.id()
                    );
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    let _ = ctx.events.send(ScreenEvent::Error("channel closed".into()));
                    break;
                }
            },
        };
        let frames = match decoder.feed(&bytes) {
            Ok(frames) => frames,
            Err(error) => {
                let _ = ctx
                    .events
                    .send(ScreenEvent::Error(format!("screen frame error: {error:#}")));
                break;
            }
        };
        for frame in frames {
            if frame.message_type != TYPE_SCREEN {
                handle_non_screen_frame(&ctx, assigned, frame.message_type, frame.payload);
                continue;
            }
            handle_screen_update(&ctx, &mut assigned, &frame.payload).await;
        }
    }
}

fn handle_non_screen_frame(
    ctx: &ScreenReaderCtx,
    assigned: Option<u32>,
    message_type: u8,
    payload: Vec<u8>,
) {
    match audio::receive(
        message_type,
        &payload,
        assigned,
        ctx.requested_package.as_deref(),
        &ctx.audio_registry,
        &ctx.audio_focus,
    ) {
        Ok(Some(event)) => {
            let _ = ctx.events.send(event);
            return;
        }
        Ok(None) => {}
        Err(error) => {
            let _ = ctx.events.send(ScreenEvent::Error(format!(
                "audio/focus frame error: {error:#}"
            )));
            return;
        }
    }
    if message_type != 6 || !payload.is_empty() {
        let preview_len = payload.len().min(64);
        tracing::debug!(
            "[screen={assigned:?} cast={}] unhandled CAST frame type={message_type} bytes={} hex={}",
            ctx.channel.id(),
            payload.len(),
            hex::encode(&payload[..preview_len])
        );
    }
}

async fn handle_screen_update(ctx: &ScreenReaderCtx, assigned: &mut Option<u32>, payload: &[u8]) {
    let update = match ScreenUpdate::decode(payload) {
        Ok(update) => update,
        Err(error) => {
            let _ = ctx.events.send(ScreenEvent::Error(format!(
                "screen configuration error: {error:#}"
            )));
            return;
        }
    };
    if update.update_flag() != 0 {
        return;
    }
    let screen_id = update.screen_id();
    let kind = update.configuration();
    let update_port = update.port() as u16;
    let update_package = update.package();
    if let Some(id) = *assigned {
        if id != screen_id {
            return;
        }
    } else if ctx.attach {
        if kind == 0 && screen_id != 0 && update_port != 0 {
            *assigned = Some(screen_id);
            tracing::info!(
                "[screen={screen_id} cast={}] attached to phone-created screen package={:?}",
                ctx.channel.id(),
                update_package
            );
        } else {
            return;
        }
    } else {
        let package_matches = ctx.requested_package.as_deref() == Some(update_package);
        if kind == 0 && screen_id != 0 && update_port != 0 && package_matches {
            *assigned = Some(screen_id);
            tracing::info!(
                "[screen={screen_id} cast={}] phone assigned App screen",
                ctx.channel.id()
            );
        } else if !(kind == 7 && (update_package.is_empty() || package_matches)
            || kind == 3 && package_matches)
        {
            tracing::info!(
                "[screen=pending cast={}] ignoring ScreenUpdate while waiting for {:?}: screen_id={} configuration={} port={} package={:?}",
                ctx.channel.id(),
                ctx.requested_package,
                screen_id,
                kind,
                update_port,
                update_package,
            );
            return;
        }
    }

    let mut config = ctx.config_tx.borrow().clone();
    if let Some(id) = *assigned {
        config.screen_id = id;
    }
    config.configuration = kind;
    config.support_max = update.support_max();
    if kind == 0 || update.supports_volume.is_some() {
        config.supports_volume = update.supports_volume();
    }
    let has_volume = update.volume.is_some();
    if has_volume {
        config.volume_value = update.volume();
    }
    if update.session_id() != 0 {
        config.session_id = update.session_id();
    }
    if update_port != 0 {
        config.port = update_port;
    }
    if update.width() != 0 {
        config.width = update.width();
    }
    if update.height() != 0 {
        config.height = update.height();
    }
    if update.real_width() != 0 {
        config.real_width = update.real_width();
    }
    if update.real_height() != 0 {
        config.real_height = update.real_height();
    }
    config.landscape = update.landscape();
    if let Some(name) = update.app_name.filter(|s| !s.is_empty()) {
        config.app_name = name;
    }
    tracing::info!(
        "[screen={screen_id} cast={}] configuration={}{} session={} port={} size={}x{} real={}x{} support_max={} supports_volume={} has_volume={} volume={}",
        ctx.channel.id(),
        config.configuration,
        if config.configuration == 3 {
            " ON_HIDE"
        } else {
            ""
        },
        config.session_id,
        config.port,
        config.width,
        config.height,
        config.real_width,
        config.real_height,
        config.support_max,
        config.supports_volume,
        has_volume,
        config.volume_value
    );
    if config.configuration == 1 {
        let ack = screen_ack(config.session_id, screen_id);
        if let Err(error) = ctx.channel.send(&ack).await {
            let _ = ctx.events.send(ScreenEvent::Error(format!(
                "screen size ACK failed: {error:#}"
            )));
        }
    }
    ctx.config_tx.send_replace(config.clone());
    if config.configuration == 3 {
        let _ = ctx
            .events
            .send(ScreenEvent::Closed("phone ended screen".into()));
    } else {
        let _ = ctx.events.send(ScreenEvent::ConfigurationChanged(config));
    }
}

#[cfg(test)]
mod tests {
    use super::{ScreenKey, ScreenRegistration, ScreenRegistry};
    use std::sync::{Arc, atomic::Ordering};

    #[test]
    fn screen_registry_allows_desktop_plus_attach_but_rejects_duplicate_desktop_and_app() {
        let registry = Arc::new(ScreenRegistry::default());

        let desktop = ScreenRegistration::acquire(registry.clone(), ScreenKey::Desktop)
            .expect("initial desktop registration must succeed");
        assert!(
            ScreenRegistration::acquire(registry.clone(), ScreenKey::Desktop).is_err(),
            "duplicate desktop registration must collide"
        );

        let attach_a = ScreenRegistration::acquire(
            registry.clone(),
            ScreenKey::Attach(registry.next_attach.fetch_add(1, Ordering::Relaxed)),
        )
        .expect("attach must coexist with active desktop");
        let attach_b = ScreenRegistration::acquire(
            registry.clone(),
            ScreenKey::Attach(registry.next_attach.fetch_add(1, Ordering::Relaxed)),
        )
        .expect("multiple attach screens must coexist");

        let app = ScreenRegistration::acquire(registry.clone(), ScreenKey::App("pkg".into()))
            .expect("app registration must succeed");
        assert!(
            ScreenRegistration::acquire(registry.clone(), ScreenKey::App("pkg".into())).is_err(),
            "duplicate app registration for the same package must collide"
        );

        drop(desktop);
        let desktop_again = ScreenRegistration::acquire(registry.clone(), ScreenKey::Desktop)
            .expect("desktop registration must succeed after release");

        drop((attach_a, attach_b, app, desktop_again));
        assert!(registry.active.lock().unwrap().is_empty());
    }
}
