//! Physical link lifecycle, link upgrade and close negotiation.
use super::super::{MediaCommand, SessionEvent};
use super::PhysicalActor;
use crate::Result;
use crate::transport::link::ClosedLink;
use anyhow::Context;
use std::{io, sync::atomic::Ordering};

impl PhysicalActor {
    pub(super) async fn flush(&mut self) -> Result<()> {
        if let Err(error) = self.transport.flush().await {
            if self.secondary_ready && self.physical_active(1) {
                tracing::warn!(
                    target: "session",
                    "[session] session={} primary {} flush failed while secondary is active ({error:#}); retiring primary",
                    self.session.log_id(),
                    self.transport.kind()
                );
                self.retire_primary().await?;
            } else {
                return Err(error);
            }
        }
        if let Some(secondary) = &mut self.secondary
            && let Err(error) = secondary.flush().await
        {
            if let Some(upgrade) = &self.upgrade {
                let full = upgrade.full;
                self.fail_upgrade(full, format!("P2P Physical send failed: {error}"));
            } else if self.transport.is_active() {
                tracing::warn!(
                    target: "session",
                    "[session] session={} secondary flush failed while primary {} is active ({error:#}); retiring secondary",
                    self.session.log_id(),
                    self.transport.kind()
                );
                let reason = format!("secondary flush failed: {error:#}");
                self.retire_secondary(&reason).await?;
            } else {
                return Err(error);
            }
        }
        Ok(())
    }
    pub(super) fn queue_on(&mut self, physical: u8, message: &[u8]) -> Result<()> {
        if physical == 0 {
            self.transport.queue(message)
        } else {
            self.secondary
                .as_mut()
                .context("P2P Physical is not connected")?
                .queue(message)
        }
    }
    pub(super) fn physical_active(&self, physical: u8) -> bool {
        if physical == 0 {
            self.transport.is_active()
        } else {
            self.secondary.as_ref().is_some_and(|link| link.is_active())
        }
    }
    pub(super) async fn retire_primary(&mut self) -> Result<()> {
        if let Err(error) = self.transport.flush().await {
            tracing::debug!(
                target: "session",
                "[session] session={} primary flush failed during retire (ignoring): {error:#}",
                self.session.log_id()
            );
        }
        let old = std::mem::replace(&mut self.transport, Box::new(ClosedLink));
        let old_kind = old.kind();
        if let Err(error) = old.close().await {
            tracing::debug!(
                target: "session",
                "[session] session={} primary {old_kind} close failed during retire (ignoring): {error:#}",
                self.session.log_id()
            );
        }
        self.physical_ready = false;
        let kind = self
            .secondary
            .as_ref()
            .map(|link| link.kind())
            .unwrap_or(crate::session::LinkKind::Direct);
        self.session
            .lifecycle()
            .transition(crate::session::SessionState::Active { kind });
        let moving = self.upgrade.as_ref().map(|upgrade| upgrade.full);
        let reason = format!("previous {old_kind} Physical closed cleanly");
        let retired_count = self.retire_logicals(0, moving, &reason).await;
        self.phase(&format!(
            "retired old {old_kind} Physical cleanly: logicals={retired_count} pending_upgrade={}; continuing on {kind} Physical",
            moving.is_some()
        ));
        Ok(())
    }

    async fn retire_logicals(&mut self, physical: u8, skip: Option<u32>, reason: &str) -> usize {
        let retired = self
            .connections
            .iter()
            .filter_map(|(full, c)| {
                (c.physical == physical && Some(*full) != skip).then_some(*full)
            })
            .collect::<Vec<_>>();
        for full in &retired {
            let mut connection = self.connections.remove(full).unwrap();
            if self.network_full == *full {
                self.reelect_network_full();
            }
            if let Some(reply) = connection.reply.take() {
                let _ = reply.send(Err(anyhow::anyhow!(reason.to_owned())));
            }
            if let Some(channel) = &connection.channel {
                channel.notify_closed(reason.to_owned());
                let _ = channel.inner.commands.send(MediaCommand::Stop).await;
            }
        }
        for channels in self.accepted.values_mut() {
            channels.retain(|channel| !channel.inner.closed.load(Ordering::Acquire));
        }
        retired.len()
    }

    pub(super) fn reelect_network_full(&mut self) {
        self.network_full = self
            .connections
            .iter()
            .find_map(|(id, c)| {
                (c.service == crate::session::NETWORKING && c.phase == 3).then_some(*id)
            })
            .or_else(|| {
                self.connections
                    .iter()
                    .find_map(|(id, c)| (c.service == crate::session::NETWORKING).then_some(*id))
            })
            .unwrap_or(0);
    }

    /// Gracefully retire the secondary physical link (e.g. P2P finished) while
    /// preserving the active primary physical link (e.g. LAN Networking/CAST).
    pub(super) async fn retire_secondary(&mut self, reason: &str) -> Result<()> {
        let old_kind = self
            .secondary
            .as_ref()
            .map(|link| link.kind())
            .unwrap_or(crate::session::LinkKind::Direct);
        self.secondary_ready = false;
        self.secondary_route = None;
        if let Some(secondary) = self.secondary.take() {
            let _ = secondary.flush().await;
            let _ = secondary.close().await;
        }
        self.session.release_p2p_link();
        let retired_count = self.retire_logicals(1, None, reason).await;
        if self.transport.is_active() {
            let primary_kind = self.transport.kind();
            self.session
                .set_link_route(self.primary_route.0, self.primary_route.1);
            self.session
                .lifecycle()
                .transition(crate::session::SessionState::Active { kind: primary_kind });
            self.phase(&format!(
                "retired secondary {old_kind} Physical ({reason}): logicals={retired_count}; primary {primary_kind} link remains active"
            ));
        }
        Ok(())
    }
    pub(super) fn upgrade_event(
        &self,
        full: u32,
        local: u8,
        remote: u8,
        outgoing: bool,
        frame: &[u8],
    ) {
        let event = SessionEvent::LinkUpgrade {
            full,
            local,
            remote,
            outgoing,
            frame: frame.to_vec(),
        };
        let _ = self.session.inner.events.send(event);
    }
    pub(super) fn fail_upgrade(&mut self, full: u32, reason: String) {
        self.session.report_failure("link-upgrade", reason.clone());
        let _ = self
            .session
            .inner
            .events
            .send(SessionEvent::LinkUpgradeFailed {
                full,
                reason: reason.clone(),
            });
        if self
            .upgrade
            .as_ref()
            .is_some_and(|upgrade| upgrade.full == full)
        {
            let upgrade = self.upgrade.take().unwrap();
            self.session
                .set_link_route(upgrade.previous_route.0, upgrade.previous_route.1);
            let _ = upgrade.reply.send(Err(anyhow::anyhow!(reason.clone())));
            self.secondary_ready = false;
            self.secondary_route = None;
            if self.transport.is_active() {
                self.session
                    .lifecycle()
                    .transition(crate::session::SessionState::Active {
                        kind: self.transport.kind(),
                    });
            }
            if let Some(connection) = self.connections.get_mut(&full) {
                connection.upgrade = super::UpgradeState::None;
            }
            let primary_networking = full == self.network_full;
            if !primary_networking && let Some(connection) = self.connections.remove(&full) {
                if let Some(channel) = connection.channel {
                    channel.notify_closed(reason);
                    tokio::spawn(async move {
                        let _ = channel.inner.commands.send(MediaCommand::Stop).await;
                    });
                }
                let close = super::command::close_frame(connection.local, connection.remote, full);
                let _ = self.queue_on(connection.physical, &close);
            }
            self.session.release_p2p_link();
            if let Some(secondary) = self.secondary.take() {
                tokio::spawn(async move {
                    let _ = secondary.flush().await;
                    let _ = secondary.close().await;
                });
            }
        }
    }
    pub(super) fn physical_close_eof(&self, error: &anyhow::Error) -> bool {
        self.closing.as_ref().is_some_and(|(_, _, sent)| *sent)
            && error.chain().any(|cause| {
                cause
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::UnexpectedEof)
            })
    }
}
