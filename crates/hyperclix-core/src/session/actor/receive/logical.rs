//! Inbound Logical authentication and service dispatch.
use super::super::MediaCommand;
use super::super::logical::network_transport;
use super::super::{LogicalConnection, PhysicalActor, UpgradeState};
use crate::{
    Result,
    protocol::messages::{
        auth::AuthFrame,
        device::encode_networking_sync,
        lyra::{
            AuthExchange, LogicalBody, LogicalEnvelope, LogicalFrame, LogicalSync, ServiceResponse,
            encode_user_info, make_service_request, uid_feature,
        },
        sdk, upgrade,
    },
    session::{INCOMING, NETWORKING},
    transport::auth::Auth,
};
use anyhow::{Context, ensure};

enum InboundConnection {
    Existing,
    Quick(Vec<u8>),
    Ignore,
}

impl PhysicalActor {
    pub(super) async fn receive_logical(
        &mut self,
        envelope: LogicalEnvelope,
        physical_id: u8,
    ) -> Result<()> {
        let full = envelope.full;
        let inline_auth = match self.prepare_inbound(&envelope, physical_id).await? {
            InboundConnection::Existing => None,
            InboundConnection::Quick(cache) => Some(cache),
            InboundConnection::Ignore => return Ok(()),
        };
        let candidate = physical_id == 1
            && self
                .upgrade
                .as_ref()
                .is_some_and(|upgrade| upgrade.full == full && upgrade.introduced);
        let existing_physical = self
            .connections
            .get(&full)
            .context("Logical connection not found")?
            .physical;
        ensure!(
            existing_physical == physical_id || candidate,
            "Logical arrived on wrong Physical"
        );
        if candidate && self.upgrade.as_ref().is_some_and(|u| u.reply.is_closed()) {
            self.fail_upgrade(full, "link upgrade cancelled".into());
            return Ok(());
        }
        let mut connection = self.connections.remove(&full).unwrap();
        let outcome = self
            .process_logical(&mut connection, envelope, inline_auth, candidate)
            .await;
        match outcome {
            Ok(false) => Ok(()),
            Ok(true) => {
                self.connections.insert(full, connection);
                Ok(())
            }
            Err(error) => {
                // Always restore the existing logical connection on error so a
                // malformed/unexpected frame never drops an active connection.
                self.connections.insert(full, connection);
                Err(error)
            }
        }
    }

    async fn process_logical(
        &mut self,
        connection: &mut LogicalConnection,
        envelope: LogicalEnvelope,
        inline_auth: Option<Vec<u8>>,
        candidate: bool,
    ) -> Result<bool> {
        let full = envelope.full;
        let clear = if let Some(auth) = inline_auth {
            auth
        } else if envelope.encrypted {
            connection.auth.decrypt(&envelope.body)?
        } else {
            envelope.body
        };
        let body = LogicalBody::decode_inner(&clear)?;
        connection.remote = if connection.outgoing {
            envelope.remote
        } else {
            envelope.local
        };
        connection.peer_local = envelope.local;
        if candidate {
            self.handle_candidate_upgrade(connection, &body, envelope.encrypted, full)
                .await?;
            return Ok(true);
        }
        self.handle_logical_body(connection, body, full, envelope.encrypted)
            .await
    }

    async fn prepare_inbound(
        &mut self,
        envelope: &LogicalEnvelope,
        physical_id: u8,
    ) -> Result<InboundConnection> {
        let full = envelope.full;
        if self.connections.contains_key(&full) {
            return Ok(InboundConnection::Existing);
        }
        if envelope.encrypted {
            self.phase(&format!(
                "unknown inbound Logical: full={full} physical={physical_id} encrypted=true"
            ));
            return Ok(InboundConnection::Ignore);
        }
        let body = LogicalBody::decode_inner(&envelope.body)?;
        self.phase(&format!(
            "unknown inbound Logical: full={full} physical={physical_id} kind={}",
            body.kind()
        ));
        let LogicalBody::Sync(sync) = body else {
            return Ok(InboundConnection::Ignore);
        };
        let service = sync.service().to_owned();
        let key_index = sync.key_index();
        let trust = sync.trust();
        let timeout_ms = sync.timeout_ms();
        let sync_cache = sync.cache.unwrap_or_default();
        let cached = if key_index != 0 {
            self.phase(&format!(
                "inbound Logical requested key reuse: full={full} key_index={key_index}; no local cache, falling back to full auth",
            ));
            None
        } else if !sync_cache.is_empty() {
            let kind = LogicalBody::decode_kind(&sync_cache)?;
            self.phase(&format!(
                "inbound QuickConnect cache: full={full} kind={kind}"
            ));
            Some(kind)
        } else {
            None
        };
        if service != NETWORKING && !INCOMING.contains(&service.as_str()) {
            return Ok(InboundConnection::Ignore);
        }
        if service == crate::protocol::service::CLIPBOARD_LOCAL && !self.clipboard_active {
            return Ok(InboundConnection::Ignore);
        }
        let local = (128u8..=255)
            .find(|id| !self.connections.values().any(|c| c.local == *id))
            .context("inbound logical channel limit reached")?;
        let auth = Auth::server(
            self.session.account(),
            self.peer_type,
            self.peer_short.clone(),
        )?;
        let platform = self.session.sdk_platform();
        let user_data = if service == NETWORKING {
            Vec::new()
        } else {
            encode_user_info(platform as u32, "")
        };
        let quick_request = cached.filter(|&kind| kind == 1).map(|_| sync_cache.clone());
        let connection = LogicalConnection::new(super::super::LogicalConnectionInit {
            physical: physical_id,
            local,
            remote: envelope.local,
            full,
            service,
            trust,
            user_data,
            auth,
            outgoing: false,
            timeout_ms,
            reply: None,
            quick_request,
        });
        let response = LogicalFrame {
            local: connection.local,
            remote: connection.remote,
            full,
            encrypted: false,
            body: LogicalBody::Sync(LogicalSync {
                timeout_ms: Some(10000),
                trust: Some(crate::session::TRUST_PAIR),
                service: Some(connection.service.clone()),
                uid_feature: Some(uid_feature(&self.session.account().uid)),
                key_index: None,
                cache: None,
            }),
        };
        self.queue_on(physical_id, &response.encode())?;
        self.connections.insert(full, connection);
        if self.connections[&full].service == NETWORKING
            && (self.network_full == 0 || !self.connections.contains_key(&self.network_full))
        {
            self.network_full = full;
        }
        if cached != Some(6) {
            return Ok(InboundConnection::Ignore);
        }
        self.phase(&format!(
            "inbound QuickConnect Logical: full={full} auth_bytes={}",
            sync_cache.len()
        ));
        Ok(InboundConnection::Quick(sync_cache))
    }

    /// Single commit entry for candidate secondary physical link receiving
    /// `CLIENT_INTRODUCTION_ACK` (upgrade sub-type 4). Guarded against
    /// unauthenticated frames and duplicate commits.
    async fn handle_candidate_upgrade(
        &mut self,
        connection: &mut LogicalConnection,
        body: &LogicalBody,
        encrypted: bool,
        full: u32,
    ) -> Result<()> {
        ensure!(
            encrypted && connection.auth.complete(),
            "rejected unauthenticated link upgrade request"
        );
        let frame = body
            .upgrade_frame()
            .context("candidate Physical missing authenticated Introduction ACK")?;
        ensure!(
            upgrade::is_client_introduction_ack(frame)?,
            "candidate Physical did not return Introduction ACK"
        );
        self.upgrade_event(
            full,
            connection.local,
            connection.remote,
            connection.outgoing,
            frame,
        );
        if connection.physical != 1 {
            connection.physical = 1;
            connection.upgrade = UpgradeState::None;
            self.secondary_ready = true;
            let kind = self
                .secondary
                .as_ref()
                .map(|link| link.kind())
                .unwrap_or(crate::session::LinkKind::Direct);
            let generation = self.session.lifecycle().advance_generation();
            self.session
                .lifecycle()
                .transition(crate::session::SessionState::Active { kind });
            tracing::info!(
                target: "session",
                "[session] session={} gen={} link migrated to {}",
                self.session.log_id(),
                generation,
                kind
            );
            let (local, peer) = {
                let upgrade = self.upgrade.as_ref().unwrap();
                (upgrade.local, upgrade.peer)
            };
            self.secondary_route = Some((local, peer));
            self.session.set_link_route(local, peer);
            self.phase(&format!(
                "link Introduction authenticated full={full} local={} remote={}; new service channels will use {kind}",
                connection.local, connection.remote
            ));
            if connection.service == NETWORKING || !connection.outgoing {
                // Flush any QuickConnect SDK peer-port request deferred while
                // the inbound service channel was upgrading to the secondary link.
                if !connection.outgoing
                    && let Some(request) = connection.quick_peer_port.take()
                {
                    let (id, key) = sdk::decode_quick_peer_port(&request)?;
                    self.respond_peer_port(connection, id, &key).await?;
                }
                if let Some(upgrade) = self.upgrade.take() {
                    let _ = upgrade.reply.send(Ok(()));
                }
            } else {
                self.start_sdk(connection)?;
            }
        }
        Ok(())
    }

    async fn handle_logical_body(
        &mut self,
        connection: &mut LogicalConnection,
        body: LogicalBody,
        full: u32,
        encrypted: bool,
    ) -> Result<bool> {
        tracing::info!(
            target: "session",
            "[session] inbound logical full={full} kind={} service={} outgoing={} phase={}",
            body.kind(),
            connection.service,
            connection.outgoing,
            connection.phase
        );
        match body {
            LogicalBody::Sync(_) if connection.outgoing && connection.phase == 0 => {
                let notify = connection.auth.client_notify();
                self.send_inner(
                    connection,
                    &LogicalBody::Auth(AuthExchange {
                        kind: Some(1),
                        payload: Some(notify),
                    }),
                    false,
                )?;
                connection.phase = 1;
            }
            LogicalBody::Auth(exchange) => {
                return self.handle_auth(connection, exchange, full).await;
            }
            LogicalBody::ServiceRequest {
                request,
                upgrade_query,
            } if !connection.outgoing => {
                ensure!(encrypted, "rejected unauthenticated service request");
                return self
                    .respond_request(connection, request, upgrade_query)
                    .await;
            }
            LogicalBody::ServiceResponse { response, upgrade } if connection.outgoing => {
                return self
                    .handle_service_response(connection, &response, upgrade, encrypted, full);
            }
            LogicalBody::Ack {
                status_code,
                upgrade,
                ..
            } => {
                return self
                    .handle_ack(connection, status_code, upgrade, encrypted, full)
                    .await;
            }
            LogicalBody::Upgrade(frame) => {
                ensure!(
                    encrypted && connection.auth.complete(),
                    "rejected unauthenticated link upgrade request"
                );
                self.upgrade_event(
                    full,
                    connection.local,
                    connection.remote,
                    connection.outgoing,
                    &frame,
                );
            }
            LogicalBody::Close(_) => {
                return self.handle_close(connection, full).await;
            }
            _ => {}
        }
        Ok(true)
    }

    async fn handle_auth(
        &mut self,
        connection: &mut LogicalConnection,
        exchange: AuthExchange,
        full: u32,
    ) -> Result<bool> {
        let exchange_payload = exchange.payload();
        if !connection.outgoing
            && AuthFrame::is_certificate_envelope(exchange_payload)?
            && connection.phase == 0
        {
            let peer_key = match &self.cached_peer {
                Some(key) => key.clone(),
                None => {
                    let cached = self
                        .session
                        .account()
                        .load_peer_public_key(&self.peer_short, self.peer_type)?;
                    let key = cached.context(
                        "inbound certificate auth missing verified phone certificate cache; initiate an outbound connection first to complete same-account auth",
                    )?;
                    self.phase(&format!(
                        "inbound certificate auth: loaded and verified cached phone public key full={full} service={}",
                        connection.service
                    ));
                    self.cached_peer = Some(key.clone());
                    key
                }
            };
            connection.auth = Auth::certificate_server(
                self.session.account(),
                self.peer_type,
                self.peer_short.clone(),
                peer_key,
            )?;
        }
        if let Some(reply) = connection.auth.handle(exchange_payload)? {
            self.send_inner(
                connection,
                &LogicalBody::Auth(AuthExchange {
                    kind: exchange.kind,
                    payload: Some(reply),
                }),
                false,
            )?;
        }
        connection.phase = 1;
        if !connection.auth.complete() {
            return Ok(true);
        }
        if let Some(key) = &connection.auth.peer_key {
            self.cached_peer = Some(key.clone());
        }
        if connection.outgoing {
            let upgrade_query = connection.upgrade.query().map(<[u8]>::to_vec);
            let requested_medium = upgrade_query.as_deref().and_then(upgrade::query_medium);
            let request = make_service_request(
                connection.service.clone(),
                connection.user_data.clone(),
                connection.trust,
                connection.timeout_ms,
                requested_medium,
            );
            self.send_inner(
                connection,
                &LogicalBody::ServiceRequest {
                    request,
                    upgrade_query,
                },
                true,
            )?;
        } else if let Some(request) = connection
            .auth
            .take_private_data()
            .or_else(|| connection.quick_request.take())
        {
            let body = LogicalBody::decode_inner(&request)
                .context("parse authenticated embedded Logical")?;
            self.phase(&format!(
                "inbound auth carried Logical: full={full} kind={} bytes={}",
                body.kind(),
                request.len()
            ));
            if let LogicalBody::ServiceRequest {
                request,
                upgrade_query,
            } = body
                && !self
                    .respond_request(connection, request, upgrade_query)
                    .await?
            {
                return Ok(false);
            }
            self.phase(&format!(
                "inbound QuickConnect authenticated: full={full} service={}",
                connection.service
            ));
        }
        if connection.phase < 2 {
            connection.phase = 2;
        }
        if full == self.network_full
            && self.session.state() == crate::session::SessionState::PhysicalSynced
        {
            self.session
                .lifecycle()
                .transition(crate::session::SessionState::Authenticated);
        }
        Ok(true)
    }

    fn handle_service_response(
        &mut self,
        connection: &mut LogicalConnection,
        response: &ServiceResponse,
        upgrade: Option<Vec<u8>>,
        encrypted: bool,
        full: u32,
    ) -> Result<bool> {
        ensure!(
            encrypted && connection.auth.complete(),
            "rejected unauthenticated ServiceResponse full={full}"
        );
        let status = response.status();
        tracing::info!(
            target: "session",
            "[session] ServiceResponse full={full} service={} status={status} phase={} upgrade={}",
            connection.service,
            connection.phase,
            upgrade.is_some()
        );
        if status != 0 {
            if let Some(reply) = connection.reply.take() {
                let _ = reply.send(Err(anyhow::anyhow!(
                    "phone rejected service {}: {status}",
                    connection.service,
                )));
            }
            if connection.upgrade.is_client() {
                connection.upgrade = UpgradeState::None;
                self.fail_upgrade(full, format!("phone rejected upgrade service: {status}"));
                if full != self.network_full {
                    let close = super::super::command::close_frame(
                        connection.local,
                        connection.remote,
                        full,
                    );
                    let _ = self.queue_on(connection.physical, &close);
                }
                return Ok(false);
            }
            if connection.service == NETWORKING {
                anyhow::bail!("phone rejected Networking: {status}");
            }
            return Ok(false);
        }
        if connection.upgrade.is_client() {
            connection.phase = 3;
            if let Some(frame) = upgrade {
                self.upgrade_event(
                    full,
                    connection.local,
                    connection.remote,
                    connection.outgoing,
                    &frame,
                );
            }
            self.phase(&format!(
                "upgrade Logical service accepted, awaiting secondary link attachment full={full}"
            ));
            return Ok(true);
        }
        self.send_inner(connection, &LogicalBody::ack_ok(), true)?;
        if connection.service == NETWORKING {
            self.phase("Networking device and service sync");
            let sync = encode_networking_sync(1, &self.own_device);
            self.queue_on(
                connection.physical,
                &network_transport(connection, 0, &sync)?,
            )?;
        } else {
            self.start_sdk(connection)?;
            self.schedule_sdk_retry(connection.full);
        }
        connection.phase = 3;
        Ok(true)
    }

    /// The phone may confirm a logical channel several seconds after the service
    /// response; retry `PeerPortRequest` while the caller waits in case the first
    /// packet arrived before the remote channel was ready.
    fn schedule_sdk_retry(&self, full: u32) {
        let session = self.session.clone();
        tokio::spawn(async move {
            for delay in [4u64, 8] {
                tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                session.retry_sdk(full).await;
            }
        });
    }

    async fn handle_ack(
        &mut self,
        connection: &mut LogicalConnection,
        status_code: Option<u32>,
        upgrade: Option<Vec<u8>>,
        encrypted: bool,
        full: u32,
    ) -> Result<bool> {
        ensure!(
            encrypted && connection.auth.complete(),
            "rejected unauthenticated logical ACK full={full}"
        );
        // A zero or omitted `status_code` in the logical ACK means accepted;
        // any non-zero value means rejected by the peer.
        let status = status_code.unwrap_or(0);
        if connection.upgrade.is_client() {
            if status != 0 {
                tracing::warn!(
                    target: "session",
                    "[session] upgrade client received rejected RESPONSE_ACK full={full} status={status}"
                );
                connection.upgrade = UpgradeState::None;
                self.fail_upgrade(full, format!("phone rejected link upgrade: {status}"));
                if full != self.network_full {
                    let close = super::super::command::close_frame(
                        connection.local,
                        connection.remote,
                        full,
                    );
                    let _ = self.queue_on(connection.physical, &close);
                }
                return Ok(false);
            }
            if let Some(frame) = upgrade {
                self.upgrade_event(
                    full,
                    connection.local,
                    connection.remote,
                    connection.outgoing,
                    &frame,
                );
            }
            connection.phase = 3;
            return Ok(true);
        }
        let accepted_outgoing =
            connection.outgoing && connection.phase == 2 && connection.channel.is_none();
        connection.phase = 3;
        if connection.service == NETWORKING && !connection.outgoing {
            self.phase("inbound Networking device and service sync");
            let sync = encode_networking_sync(1, &self.own_device);
            self.queue_on(
                connection.physical,
                &network_transport(connection, 0, &sync)?,
            )?;
        } else if !connection.outgoing
            && let Some(request) = connection.quick_peer_port.take()
        {
            let (id, key) = sdk::decode_quick_peer_port(&request)?;
            self.respond_peer_port(connection, id, &key).await?;
        } else if accepted_outgoing && connection.service != NETWORKING {
            // Some peers confirm a service channel with a logical Ack instead of a
            // separate ServiceResponse; start the SDK port exchange here as well so
            // channel setup completes cleanly.
            self.phase(&format!(
                "phone confirmed service {}, starting SDK",
                connection.service
            ));
            self.start_sdk(connection)?;
        }
        Ok(true)
    }

    async fn handle_close(
        &mut self,
        connection: &mut LogicalConnection,
        full: u32,
    ) -> Result<bool> {
        if self.network_full == full {
            self.reelect_network_full();
        }
        if connection.upgrade != UpgradeState::None {
            self.fail_upgrade(full, "phone closed upgrade Logical".into());
        }
        if let Some(reply) = connection.reply.take() {
            let _ = reply.send(Err(anyhow::anyhow!("phone closed service channel")));
        }
        if let Some(channel) = &connection.channel {
            channel.notify_closed("phone closed service channel".into());
            let _ = channel.inner.commands.send(MediaCommand::Stop).await;
        }
        Ok(false)
    }
}
