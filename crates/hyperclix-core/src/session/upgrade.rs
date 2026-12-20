//! Session-side medium upgrade (both PC-initiated and phone-initiated GC flows):
//! join the phone GO (or resolve LAN), authenticate the secondary physical link,
//! and retain the temporary P2P handle for the session lifetime.
use crate::{
    Result,
    protocol::messages::upgrade::UpgradeFrame,
    session::{Session, SessionEvent, wait_cancelled},
    transport::upgrade::{UpgradeClient, UpgradeTarget, WifiGroup},
};
use anyhow::{Context, bail, ensure};
use std::{sync::Arc, time::Duration};
use tokio::sync::{broadcast, watch};

impl UpgradeClient {
    /// Upgrade an authenticated session (over BLE or LAN) to the requested target medium.
    pub async fn upgrade(&self, session: &Session, timeout: Duration) -> Result<()> {
        self.upgrade_to(session, UpgradeTarget::P2p, timeout).await
    }

    /// Upgrade an authenticated session (over BLE or LAN) to the requested target medium.
    pub async fn upgrade_to(
        &self,
        session: &Session,
        target: UpgradeTarget,
        timeout: Duration,
    ) -> Result<()> {
        let (_cancel, cancelled) = watch::channel(false);
        self.upgrade_to_cancellable(session, target, timeout, cancelled)
            .await
    }

    /// Cancellable variant of [`Self::upgrade_to`]. Cancels link negotiation and tears
    /// down any in-progress P2P group immediately when `cancelled` becomes `true`.
    pub async fn upgrade_to_cancellable(
        &self,
        session: &Session,
        target: UpgradeTarget,
        timeout: Duration,
        mut cancelled: watch::Receiver<bool>,
    ) -> Result<()> {
        ensure!(!*cancelled.borrow(), "connection cancelled");
        if target == UpgradeTarget::Lan {
            bail!(
                "phone does not support SERVER_QUERY(medium=LAN) upgrade; use Session::connect_ble_to_lan for BLE to LAN"
            );
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let mut events = session.events();
        let query = self.query(target);
        let logical_id = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => {
                let _ = session.cancel_active_link_upgrade().await;
                bail!("connection cancelled");
            }
            result = session.begin_link_upgrade(
                &query,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            ) => match result {
                Ok(id) => id,
                Err(error) => {
                    session.report_failure("link-upgrade", format!("{error:#}"));
                    return Err(error);
                }
            }
        };
        if *cancelled.borrow() {
            let _ = session.cancel_link_upgrade(logical_id).await;
            bail!("connection cancelled");
        }
        tracing::info!(
            "[nearby] session={} upgrade server query sent: target={target:?} full={logical_id}",
            session.log_id()
        );
        let offer = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => Err(anyhow::anyhow!("connection cancelled")),
            result = tokio::time::timeout_at(deadline, async {
                loop {
                    match events.recv().await {
                        Ok(SessionEvent::LinkUpgrade { full, frame, .. }) if full == logical_id => {
                            if let Some(group) = Self::server_available(&frame)? {
                                return Ok(group);
                            }
                            let parsed = UpgradeFrame::decode(&frame)?;
                            tracing::info!(
                                "[nearby] P2P negotiation frame received: type={} ({:?})",
                                parsed.kind,
                                parsed.kind_enum()
                            );
                        }
                        Ok(SessionEvent::LinkUpgradeFailed { full, reason })
                            if full == logical_id =>
                        {
                            bail!("P2P negotiation failed: {reason}");
                        }
                        Ok(SessionEvent::Disconnected(reason)) => {
                            bail!("connection disconnected: {reason}");
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(
                                "[nearby] session={} upgrade event stream lagged by {skipped}; continuing",
                                session.log_id()
                            );
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            bail!("session event stream closed");
                        }
                        Ok(_) => {}
                    }
                }
            }) => result
                .context("timed out waiting for phone P2P service config")
                .and_then(|result| result),
        };

        let group = match offer {
            Ok(group) => group,
            Err(error) => {
                let _ = session.cancel_link_upgrade(logical_id).await;
                session.report_failure("link-upgrade", format!("{error:#}"));
                return Err(error);
            }
        };
        self.attach_offer(session, logical_id, group, events, deadline, cancelled)
            .await
    }

    /// Spawn a background watcher that consumes phone-initiated `SERVER_AVAILABLE`
    /// offers (`!outgoing`) on this session and drives the GC join + physical upgrade.
    pub fn spawn_inbound_handler(
        self: Arc<Self>,
        session: Session,
        timeout: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let events = session.events();
        self.spawn_inbound_handler_with(session, events, timeout)
    }

    pub(crate) fn spawn_inbound_handler_with(
        self: Arc<Self>,
        session: Session,
        mut events: broadcast::Receiver<SessionEvent>,
        timeout: Duration,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(SessionEvent::LinkUpgrade {
                        full,
                        outgoing: false,
                        frame,
                        ..
                    }) => match Self::server_available(&frame) {
                        Ok(Some(group)) => {
                            let deadline = tokio::time::Instant::now() + timeout;
                            let watch_events = session.events();
                            let (_cancel, cancelled) = watch::channel(false);
                            if let Err(error) = self
                                .attach_offer(
                                    &session,
                                    full,
                                    group,
                                    watch_events,
                                    deadline,
                                    cancelled,
                                )
                                .await
                            {
                                tracing::warn!(
                                    "[nearby] session={} inbound P2P upgrade failed full={full}: {error:#}",
                                    session.log_id()
                                );
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::warn!(
                                "[nearby] session={} inbound upgrade offer decode failed full={full}: {error:#}",
                                session.log_id()
                            );
                            let _ = session.cancel_link_upgrade(full).await;
                        }
                    },
                    Ok(SessionEvent::Disconnected(_))
                    | Err(broadcast::error::RecvError::Closed) => {
                        break;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    _ => {}
                }
            }
        })
    }

    /// Shared GC join + secondary physical attachment used by both outbound and inbound flows.
    async fn attach_offer(
        &self,
        session: &Session,
        logical_id: u32,
        group: WifiGroup,
        mut events: broadcast::Receiver<SessionEvent>,
        deadline: tokio::time::Instant,
        mut cancelled: watch::Receiver<bool>,
    ) -> Result<()> {
        if *cancelled.borrow() {
            let _ = session.cancel_link_upgrade(logical_id).await;
            bail!("connection cancelled");
        }
        let introduction = self.introduction(session.account().short_id().as_bytes(), &group);
        let endpoint = group.endpoint;
        let medium = group.medium.value();
        let is_p2p = group.medium.is_p2p();
        let joined = tokio::time::timeout_at(deadline, async {
            let joining = self.join_group(
                &group,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            );
            tokio::pin!(joining);
            loop {
                tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancelled) => bail!("connection cancelled"),
                    result = &mut joining => return result,
                    event = events.recv() => match event {
                        Ok(SessionEvent::LinkUpgradeFailed { full, reason }) if full == logical_id => {
                            bail!("phone terminated upgrade while joining P2P group: {reason}");
                        }
                        Ok(SessionEvent::Disconnected(reason)) => {
                            bail!("connection ended while joining P2P group: {reason}");
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(
                                "[nearby] session={} P2P join event stream lagged by {skipped}; continuing",
                                session.log_id()
                            );
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            bail!("session event stream closed while joining P2P group");
                        }
                        Ok(_) => {}
                    },
                }
            }
        })
        .await
        .context("timed out waiting to join P2P group")
        .and_then(|result| result);

        let (direct_group, local_ip) = match joined {
            Ok(pair) => pair,
            Err(error) => {
                let _ = session.cancel_link_upgrade(logical_id).await;
                session.report_failure("link-upgrade", format!("{error:#}"));
                return Err(error);
            }
        };

        if *cancelled.borrow() {
            let _ = session.cancel_link_upgrade(logical_id).await;
            if let Some(group) = direct_group {
                let _ = group.close().await;
            }
            bail!("connection cancelled");
        }

        let socket = match hyperclix_media::net::bind_udp(local_ip, 0)
            .await
            .context("bind secondary KCP local port")
        {
            Ok(socket) => Arc::new(socket),
            Err(error) => {
                let _ = session.cancel_link_upgrade(logical_id).await;
                if let Some(group) = direct_group {
                    let _ = group.close().await;
                }
                session.report_failure("link-attach", format!("{error:#}"));
                return Err(error);
            }
        };
        let tunnel_port = match is_p2p
            .then(|| socket.local_addr().map(|a| a.port()))
            .transpose()
        {
            Ok(port) => port,
            Err(error) => {
                let _ = session.cancel_link_upgrade(logical_id).await;
                if let Some(group) = direct_group {
                    let _ = group.close().await;
                }
                let err = anyhow::Error::new(error).context("read secondary KCP local port");
                session.report_failure("link-attach", format!("{err:#}"));
                return Err(err);
            }
        };

        if *cancelled.borrow() {
            let _ = session.cancel_link_upgrade(logical_id).await;
            if let Some(group) = direct_group {
                let _ = group.close().await;
            }
            bail!("connection cancelled");
        }

        let result = tokio::select! {
            biased;
            res = tokio::time::timeout_at(
                deadline,
                session.upgrade_physical(crate::session::UpgradePhysicalParams {
                    io: crate::transport::lan::PhysicalIo {
                        socket,
                        peer: std::net::SocketAddr::from(endpoint),
                        incoming: None,
                    },
                    medium,
                    full: logical_id,
                    introduction,
                    tunnel_port,
                    local: local_ip,
                    peer: *endpoint.ip(),
                    timeout: deadline.saturating_duration_since(tokio::time::Instant::now()),
                }),
            ) => res
                .context("timed out waiting for secondary link authentication and readiness")
                .and_then(|result| result),
            _ = wait_cancelled(&mut cancelled) => Err(anyhow::anyhow!("connection cancelled")),
        };

        match result {
            Ok(()) => {
                // PhysicalActor has already committed the secondary link; retain the
                // P2P group unconditionally even if `cancelled` raced concurrently.
                if let Some(group) = direct_group {
                    session.retain_p2p_link(group);
                }
            }
            Err(error) => {
                session.report_failure("link-attach", format!("{error:#}"));
                let _ = session.cancel_link_upgrade(logical_id).await;
                if let Some(group) = direct_group {
                    let _ = group.close().await;
                }
                return Err(error);
            }
        }
        tracing::info!(
            "[nearby] session={} medium upgrade complete: full={logical_id} local={local_ip} peer={endpoint}",
            session.log_id()
        );
        if let Err(error) = session.publish_camera_services().await {
            tracing::debug!(
                "[nearby] session={} publish camera services after upgrade: {error:#}",
                session.log_id()
            );
        }
        Ok(())
    }
}
