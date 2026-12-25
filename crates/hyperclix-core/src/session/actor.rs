//! Physical actor state shared across physical, logical and SDK handling.
mod command;
mod data;
mod logical;
mod physical;
mod receive;
mod sdk;

use super::{
    Channel, Command, MediaCommand, MediaEvent, Session, SessionEvent,
    device::{network_device, physical_sync},
    random_id, random_key,
};
use crate::{
    Result,
    common::epoch_ms,
    protocol::messages::lyra::PhysicalFrame,
    transport::{auth::Auth, link::Link},
};
use anyhow::ensure;
use openssl::pkey::{PKey, Public};
use std::{
    collections::{BTreeMap, VecDeque},
    net::Ipv4Addr,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

/// Unified per-logical-channel medium upgrade state (GC-only).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum UpgradeState {
    #[default]
    None,
    /// GC / client role (outbound `ServiceRequest+SERVER_QUERY` or inbound
    /// `ServiceResponse+SERVER_QUERY`), awaiting peer's `SERVER_AVAILABLE` and
    /// secondary-link migration.
    Client { query: Vec<u8> },
}

impl UpgradeState {
    pub(super) fn is_client(&self) -> bool {
        matches!(self, Self::Client { .. })
    }

    pub(super) fn query(&self) -> Option<&[u8]> {
        match self {
            Self::Client { query } => Some(query),
            Self::None => None,
        }
    }

    pub(super) fn response_attachment(&self) -> Option<Vec<u8>> {
        match self {
            Self::Client { query } => Some(query.clone()),
            Self::None => None,
        }
    }
}

struct LogicalConnection {
    physical: u8,
    upgrade: UpgradeState,
    quick_request: Option<Vec<u8>>,
    quick_peer_port: Option<Vec<u8>>,
    service_responded: bool,
    sdk_port: Option<u16>,
    timeout_ms: u64,
    local: u8,
    remote: u8,
    /// Peer's local logical id, used as the first byte of SDK wrappers.
    peer_local: u8,
    full: u32,
    service: String,
    trust: u32,
    user_data: Vec<u8>,
    auth: Auth,
    outgoing: bool,
    phase: u8,
    sdk_id: u32,
    trans_key: Vec<u8>,
    reply: Option<oneshot::Sender<Result<Channel>>>,
    channel: Option<Channel>,
    closing: bool,
}

pub(super) struct LogicalConnectionInit {
    pub(super) physical: u8,
    pub(super) local: u8,
    pub(super) remote: u8,
    pub(super) full: u32,
    pub(super) service: String,
    pub(super) trust: u32,
    pub(super) user_data: Vec<u8>,
    pub(super) auth: Auth,
    pub(super) outgoing: bool,
    pub(super) timeout_ms: u64,
    pub(super) reply: Option<oneshot::Sender<Result<Channel>>>,
    pub(super) quick_request: Option<Vec<u8>>,
}

impl LogicalConnection {
    fn new(init: LogicalConnectionInit) -> Self {
        Self {
            physical: init.physical,
            upgrade: UpgradeState::None,
            quick_request: init.quick_request,
            quick_peer_port: None,
            service_responded: false,
            sdk_port: None,
            timeout_ms: init.timeout_ms,
            local: init.local,
            remote: init.remote,
            peer_local: 0,
            full: init.full,
            service: init.service,
            trust: init.trust,
            user_data: init.user_data,
            auth: init.auth,
            outgoing: init.outgoing,
            phase: 0,
            sdk_id: random_id() & 0x7fff_ffff,
            trans_key: if init.outgoing {
                random_key()
            } else {
                Vec::new()
            },
            reply: init.reply,
            channel: None,
            closing: false,
        }
    }
}

struct PendingPhysical {
    full: u32,
    introduction: Vec<u8>,
    tunnel_port: Option<u16>,
    local: Ipv4Addr,
    peer: Ipv4Addr,
    previous_route: (Ipv4Addr, Ipv4Addr),
    deadline: Instant,
    introduced: bool,
    reply: oneshot::Sender<Result<()>>,
}

pub(super) struct PhysicalActor {
    session: Session,
    transport: Box<dyn Link>,
    primary_route: (Ipv4Addr, Ipv4Addr),
    secondary: Option<Box<dyn Link>>,
    secondary_route: Option<(Ipv4Addr, Ipv4Addr)>,
    secondary_ready: bool,
    upgrade: Option<PendingPhysical>,
    commands: mpsc::Receiver<Command>,
    connections: BTreeMap<u32, LogicalConnection>,
    physical_ready: bool,
    ready: Option<oneshot::Sender<Result<()>>>,
    own_device: crate::protocol::messages::device::NetworkDevice,
    service_version: u64,
    clipboard_active: bool,
    network_full: u32,
    media_events: mpsc::Receiver<MediaEvent>,
    media_sender: mpsc::Sender<MediaEvent>,
    accepted: BTreeMap<String, VecDeque<Channel>>,
    waiters: BTreeMap<String, VecDeque<oneshot::Sender<Result<Channel>>>>,
    cached_peer: Option<PKey<Public>>,
    next_local: u8,
    peer_type: u32,
    peer_short: String,
    started: Instant,
    closing: Option<(Instant, oneshot::Sender<Result<()>>, bool)>,
}

impl PhysicalActor {
    pub(super) fn new(
        session: Session,
        transport: Box<dyn Link>,
        commands: mpsc::Receiver<Command>,
        ready: oneshot::Sender<Result<()>>,
    ) -> Result<Self> {
        let mut own_device = network_device(session.account(), &session.inner.options)?;
        let service_version = next_service_version();
        own_device.service_version = Some(service_version);
        let (network_events, media_events) = mpsc::channel(32);
        let peer_type = session.inner.endpoint.device_type;
        let primary_route = (session.inner.endpoint.local_ip, session.inner.endpoint.ip);
        Ok(Self {
            session,
            transport,
            primary_route,
            secondary: None,
            secondary_route: None,
            secondary_ready: false,
            upgrade: None,
            commands,
            connections: BTreeMap::new(),
            physical_ready: false,
            ready: Some(ready),
            own_device,
            service_version,
            clipboard_active: false,
            network_full: 0,
            media_events,
            media_sender: network_events,
            accepted: BTreeMap::new(),
            waiters: BTreeMap::new(),
            cached_peer: None,
            next_local: 1,
            peer_type,
            peer_short: String::new(),
            started: Instant::now(),
            closing: None,
        })
    }
    pub(super) fn route_for(&self, physical: u8) -> (Ipv4Addr, Ipv4Addr) {
        if physical == 1
            && let Some(route) = self.secondary_route
        {
            return route;
        }
        self.primary_route
    }

    pub(super) fn link_kind_for(&self, physical: u8) -> crate::session::LinkKind {
        if physical == 1
            && let Some(secondary) = &self.secondary
        {
            return secondary.kind();
        }
        self.transport.kind()
    }

    pub(super) fn bind_iface_for(&self, physical: u8) -> Option<String> {
        (self.link_kind_for(physical) == crate::session::LinkKind::Direct)
            .then(|| self.session.p2p_iface())
            .flatten()
    }

    fn phase(&self, value: &str) {
        // The UI log pane consumes tracing directly; also keep the structured
        // event for the headless service and feature code.
        tracing::info!(
            target: "session",
            "[session] session={} link={} {value}",
            self.session.log_id(),
            self.transport.kind()
        );
        let _ = self
            .session
            .inner
            .events
            .send(SessionEvent::Phase(value.into()));
    }
}

impl PhysicalActor {
    pub(super) async fn run(mut self) -> Result<()> {
        self.phase("Physical device handshake");
        self.transport.queue(
            &physical_sync(
                self.session.account(),
                &self.session.inner.options.device_name,
                self.session.account().device_type,
                self.transport.medium(),
                self.session.inner.options.wifi_capabilities.as_ref(),
            )
            .encode(),
        )?;
        self.flush().await?;
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        let mut last_heartbeat = Instant::now();
        let outcome: Result<()> = async {
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        if let Some(last) = self.transport.last_received()
                            && last.elapsed() >= self.session.inner.options.idle_timeout
                        {
                            if self.secondary_ready && self.physical_active(1) {
                                tracing::warn!(
                                    target: "session",
                                    "[session] session={} primary {} link timed out while secondary is active; retiring primary",
                                    self.session.log_id(),
                                    self.transport.kind()
                                );
                                self.retire_primary().await?;
                                continue;
                            }
                            anyhow::bail!("Physical link timed out: peer offline");
                        }
                        if let Some(upgrade) = &self.upgrade
                            && (Instant::now() >= upgrade.deadline || upgrade.reply.is_closed())
                        {
                            let full = upgrade.full;
                            self.fail_upgrade(full, "P2P Physical attachment timed out or cancelled".into());
                        }
                        if self.secondary_ready
                            && let Some(secondary) = &self.secondary
                            && let Some(last) = secondary.last_received()
                            && last.elapsed() >= self.session.inner.options.idle_timeout
                        {
                            if self.transport.is_active()
                                && self.transport.kind() == crate::session::LinkKind::Lan
                            {
                                self.retire_secondary("P2P Physical link timed out").await?;
                            } else {
                                anyhow::bail!("P2P Physical link timed out");
                            }
                        }
                        if self.closing.is_none() && last_heartbeat.elapsed() >= Duration::from_secs(10) {
                            let uptime = self.started.elapsed().as_millis() as u64;
                            if self.physical_ready && self.transport.is_active() {
                                self.transport.queue(&PhysicalFrame::heartbeat(uptime, 1).encode())?;
                            }
                            if self.secondary_ready
                                && let Some(secondary) = &mut self.secondary
                            {
                                secondary.queue(&PhysicalFrame::heartbeat(uptime, 1).encode())?;
                            }
                            last_heartbeat = Instant::now();
                        }
                        if let Some((deadline, _, sent)) = &self.closing
                            && Instant::now() >= *deadline
                        {
                            if *sent {
                                break;
                            }
                            if self.transport.is_active() {
                                self.transport.queue(&PhysicalFrame::close(epoch_ms()).encode())?;
                            }
                            if let Some(secondary) = &mut self.secondary {
                                secondary.queue(&PhysicalFrame::close(epoch_ms()).encode())?;
                            }
                            if let Some((deadline, _, sent)) = &mut self.closing {
                                *deadline = Instant::now() + Duration::from_millis(800);
                                *sent = true;
                            }
                        }
                    },
                    message = self.transport.recv() => match message {
                        Ok(message) => self.receive(&message, 0).await?,
                        Err(error) if self.physical_close_eof(&error) => {
                            self.phase("Physical close negotiated, transport ended");
                            break;
                        }
                        Err(error) if self.secondary_ready && self.physical_active(1) => {
                            tracing::warn!(
                                target: "session",
                                "[session] session={} primary {} link ended while secondary is active ({error:#}); retiring primary",
                                self.session.log_id(),
                                self.transport.kind()
                            );
                            self.retire_primary().await?;
                            continue;
                        }
                        Err(error) => return Err(error),
                    },
                    message = recv_secondary(&mut self.secondary) => {
                        let result = match message {
                            Ok(message) => self.receive(&message, 1).await,
                            Err(error) => Err(error),
                        };
                        if let Err(error) = result {
                            if self.physical_close_eof(&error) {
                                self.phase("Physical close negotiated, transport ended");
                                break;
                            }
                            if let Some(upgrade) = &self.upgrade {
                                let full = upgrade.full;
                                self.fail_upgrade(full, error.to_string());
                            } else if self.transport.is_active() {
                                self.retire_secondary(&format!("secondary Physical ended: {error}")).await?;
                            } else {
                                return Err(error);
                            }
                        }
                    },
                    event = self.media_events.recv() => {
                        if let Some(event) = event {
                            self.media_event(event);
                        }
                    },
                    command = self.commands.recv() => match command {
                        Some(command) => self.command(command).await?,
                        None => break,
                    },
                }
                ensure!(
                    self.transport.is_active()
                        || self.secondary.as_ref().is_some_and(|link| link.is_active()),
                    "no available Physical link"
                );
                self.flush().await?;
            }
            Ok(())
        }
        .await;
        for connection in self.connections.values_mut() {
            if let Some(channel) = &connection.channel {
                channel.notify_closed("connection closed".into());
                let _ = channel.inner.commands.send(MediaCommand::Stop).await;
            }
            if let Some(reply) = connection.reply.take() {
                let _ = reply.send(Err(anyhow::anyhow!(
                    outcome
                        .as_ref()
                        .err()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| "connection closed".into())
                )));
            }
        }
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(Err(anyhow::anyhow!(
                outcome
                    .as_ref()
                    .err()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "connection closed".into())
            )));
        }
        if let Some(upgrade) = self.upgrade.take() {
            let _ = upgrade.reply.send(Err(anyhow::anyhow!(
                "session closed, link upgrade terminated"
            )));
        }
        let closed = self.transport.close().await;
        let secondary_closed = if let Some(secondary) = self.secondary.take() {
            secondary.close().await
        } else {
            Ok(())
        };
        let outcome = outcome.and(closed).and(secondary_closed);
        if let Some((_, reply, _)) = self.closing.take() {
            let _ = reply.send(
                outcome
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| anyhow::anyhow!(error.to_string())),
            );
        }
        self.session
            .lifecycle()
            .transition(crate::session::SessionState::Closed);
        let _ = self.session.inner.events.send(SessionEvent::Disconnected(
            outcome
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_else(|| "disconnected".into()),
        ));
        outcome
    }
}

async fn recv_secondary(secondary: &mut Option<Box<dyn Link>>) -> Result<Vec<u8>> {
    match secondary {
        Some(transport) => transport.recv().await,
        None => std::future::pending().await,
    }
}

/// Produce a strictly increasing 32-bit-safe `NetworkDevice.service_version` that also advances
/// across daemon restarts, so peers with cached device records never discard fresh service syncs
/// as stale.
pub(super) fn next_service_version() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    const EPOCH_BASE_MS: u64 = 1_700_000_000_000;
    let clock_seed = (epoch_ms().saturating_sub(EPOCH_BASE_MS) / 100).min(u32::MAX as u64);
    let mut cur = NEXT.load(Ordering::Relaxed);
    loop {
        let next = cur.saturating_add(1).max(clock_seed).max(1);
        match NEXT.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => cur = actual,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_version_is_monotonic_and_fits_u32() {
        let a = next_service_version();
        let b = next_service_version();
        assert!(a >= 1);
        assert!(b > a);
        assert!(b <= u32::MAX as u64);
    }
}
