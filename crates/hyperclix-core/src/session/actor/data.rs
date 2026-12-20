//! Networking and SDK data-plane dispatch.
use super::super::{NETWORKING, SessionEvent};
use super::logical::network_transport;
use super::{LogicalConnection, PhysicalActor};
use crate::{
    Result,
    protocol::messages::{
        camera::CameraEnvelope,
        data::{DataFrame, DataKind, NetworkingPayload},
        device::{NetworkingMessage, encode_networking_reply, encode_networking_sync},
        sdk::{ChannelBody, ChannelControl},
    },
};
use anyhow::ensure;
use prost::Message as _;
use std::net::SocketAddr;

impl PhysicalActor {
    pub(super) async fn receive_data(&mut self, frame: DataFrame, physical_id: u8) -> Result<()> {
        tracing::info!(
            target: "session",
            "[session] data frame slot={} kind={:?} len={} candidates={:?}",
            frame.slot,
            frame.kind,
            frame.payload.len(),
            self.connections
                .values()
                .filter(|c| c.local == frame.slot || c.remote == frame.slot)
                .map(|c| (c.local, c.remote, c.service.as_str(), c.outgoing))
                .collect::<Vec<_>>()
        );
        let local_match = self
            .connections
            .iter()
            .find_map(|(full, c)| (c.local == frame.slot).then_some(*full));
        let inbound_camera = if frame.kind == DataKind::Sdk {
            self.connections.iter().find_map(|(full, c)| {
                (!c.outgoing
                    && c.service == crate::protocol::service::CAMERA_METADATA
                    && c.remote == frame.slot)
                    .then_some(*full)
            })
        } else {
            None
        };
        let mut candidates = Vec::new();
        if let Some(full) = local_match {
            candidates.push(full);
        }
        if let Some(full) = inbound_camera
            && !candidates.contains(&full)
        {
            candidates.push(full);
        }
        // SDK data from an inbound logical may carry the phone's own slot,
        // while control frames carry ours. Large metadata frames therefore try
        // the inbound CAMERA_METADATA connection first; the AEAD tag decides.
        if frame.kind == DataKind::Sdk && frame.payload.len() > 256 {
            candidates.reverse();
        }
        let mut chosen = None;
        for full in candidates {
            let Some(candidate) = self.connections.get(&full) else {
                continue;
            };
            if candidate.physical != physical_id {
                continue;
            }
            let clear = if frame.kind == DataKind::Networking || frame.encrypted {
                match candidate.auth.decrypt(&frame.payload) {
                    Ok(clear) => clear,
                    Err(error) => {
                        tracing::debug!(
                            target: "session",
                            "[session] data frame slot {} candidate full={} service={} decrypt failed: {error:#}",
                            frame.slot,
                            full,
                            candidate.service
                        );
                        continue;
                    }
                }
            } else {
                frame.payload.clone()
            };
            chosen = Some((full, clear));
            break;
        }
        let Some((full, clear)) = chosen else {
            tracing::warn!(
                target: "session",
                "[session] data frame slot {} could not be routed; known={:?}",
                frame.slot,
                self.connections
                    .values()
                    .map(|c| (c.local, c.remote, c.service.as_str()))
                    .collect::<Vec<_>>()
            );
            return Ok(());
        };
        let mut c = self.connections.remove(&full).unwrap();
        let result = self.dispatch_data(&mut c, full, physical_id, &clear).await;
        self.connections.insert(full, c);
        result
    }

    async fn dispatch_data(
        &mut self,
        c: &mut LogicalConnection,
        full: u32,
        physical_id: u8,
        clear: &[u8],
    ) -> Result<()> {
        if c.physical != physical_id {
            tracing::warn!(
                target: "session",
                "[session] ignoring data frame on mismatched physical={physical_id} expected={} full={full} service={}",
                c.physical,
                c.service
            );
            return Ok(());
        }
        if c.service == NETWORKING {
            let payload = match NetworkingPayload::decode(clear) {
                Ok(payload) => payload,
                Err(error) => {
                    tracing::warn!(
                        target: "session",
                        "[session] ignoring malformed NetworkingPayload full={full}: {error:#}"
                    );
                    return Ok(());
                }
            };
            if payload.module == 0 {
                let message = match NetworkingMessage::decode(&payload.body) {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::warn!(
                            target: "session",
                            "[session] ignoring malformed NetworkingMessage full={full}: {error:#}"
                        );
                        return Ok(());
                    }
                };
                match message {
                    NetworkingMessage::Sync { device, .. } => {
                        if let Err(error) = self.remember_networking_peer(&device) {
                            tracing::warn!(
                                target: "session",
                                "[session] ignoring invalid Networking Sync peer full={full}: {error:#}"
                            );
                            return Ok(());
                        }
                        let reply = encode_networking_reply(0, 1, &self.own_device);
                        self.queue_on(c.physical, &network_transport(c, 0, &reply)?)?;
                        if !c.outgoing {
                            c.phase = 3;
                            self.phase(&format!(
                                "inbound Networking sync request authenticated, reply queued full={full}"
                            ));
                            if let Some(ready) = self.ready.take() {
                                self.phase("Connected");
                                self.session
                                    .lifecycle()
                                    .transition(crate::session::SessionState::NetworkingReady);
                                if let Some(kind) = self.session.link_kind() {
                                    self.session
                                        .lifecycle()
                                        .transition(crate::session::SessionState::Active { kind });
                                }
                                let _ = ready.send(Ok(()));
                            }
                        }
                    }
                    NetworkingMessage::Reply { status, device, .. } => {
                        ensure!(status == 0, "Networking sync rejected: {status}");
                        let region_changed = match self.remember_networking_peer(&device) {
                            Ok(changed) => changed,
                            Err(error) => {
                                tracing::warn!(
                                    target: "session",
                                    "[session] ignoring invalid Networking Reply peer full={full}: {error:#}"
                                );
                                return Ok(());
                            }
                        };
                        if region_changed {
                            let sync = encode_networking_sync(1, &self.own_device);
                            self.queue_on(c.physical, &network_transport(c, 0, &sync)?)?;
                        }
                        if let Some(ready) = self.ready.take() {
                            self.phase("Connected");
                            self.session
                                .lifecycle()
                                .transition(crate::session::SessionState::NetworkingReady);
                            if let Some(kind) = self.session.link_kind() {
                                self.session
                                    .lifecycle()
                                    .transition(crate::session::SessionState::Active { kind });
                            }
                            let _ = ready.send(Ok(()));
                        }
                    }
                    _ => {}
                }
            }
            let _ = self.session.inner.events.send(SessionEvent::Networking {
                module: payload.module,
                data: payload.body,
            });
        } else if c.service == crate::protocol::service::CAMERA_METADATA {
            self.receive_hardware_service(c, clear).await;
        } else {
            let control = match ChannelControl::decode(clear) {
                Ok(control) => control,
                Err(error) => {
                    tracing::warn!(
                        target: "session",
                        "[session] ignoring malformed SDK control frame full={full} service={}: {error:#}",
                        c.service
                    );
                    return Ok(());
                }
            };
            match control.body {
                ChannelBody::PeerPortResponse {
                    request_id,
                    sdk_id,
                    port,
                    ..
                } if c.outgoing => {
                    if request_id != c.sdk_id as u64 {
                        tracing::warn!(
                            target: "session",
                            "[session] ignoring mismatched PeerPortResponse full={full} service={} expected={} got={request_id}",
                            c.service,
                            c.sdk_id
                        );
                        return Ok(());
                    }
                    if c.channel.is_some() {
                        tracing::debug!(
                            target: "session",
                            "[session] duplicate PeerPortResponse ignored full={full} service={}",
                            c.service
                        );
                    } else {
                        let (local_ip, peer_ip) = self.route_for(c.physical);
                        let iface = self.bind_iface_for(c.physical);
                        match hyperclix_media::net::bind_udp(local_ip, 0, iface.as_deref())
                            .await
                            .map_err(anyhow::Error::from)
                            .and_then(|socket| {
                                self.spawn_media(
                                    c,
                                    socket,
                                    Some(SocketAddr::from((peer_ip, port))),
                                    sdk_id,
                                    false,
                                )
                            }) {
                            Ok(channel) => c.channel = Some(channel),
                            Err(error) => {
                                tracing::warn!(
                                    target: "session",
                                    "[session] failed to open media channel full={full} service={}: {error:#}",
                                    c.service
                                );
                                if let Some(reply) = c.reply.take() {
                                    let _ = reply.send(Err(error));
                                }
                            }
                        }
                    }
                }
                ChannelBody::PeerPortRequest { id, key, .. } if !c.outgoing => {
                    if let Err(error) = self.respond_peer_port(c, id, &key).await {
                        tracing::warn!(
                            target: "session",
                            "[session] respond_peer_port failed full={full} service={}: {error:#}",
                            c.service
                        );
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    /// Minimal PC-side hardware metadata responder so the phone keeps this peer
    /// online. The PC exposes no distributable hardware, so the response carries
    /// an empty list.
    async fn receive_hardware_service(&mut self, c: &mut LogicalConnection, data: &[u8]) {
        tracing::debug!(
            target: "session",
            "[session] hardware-service bytes={}",
            data.len(),
        );
        if let Ok(control) = ChannelControl::decode(data) {
            match control.body {
                ChannelBody::PeerPortRequest { id, key, .. } if !c.outgoing => {
                    if let Err(error) = self.respond_peer_port(c, id, &key).await {
                        tracing::warn!(
                            target: "session",
                            "[session] hardware-service respond_peer_port failed: {error:#}"
                        );
                    }
                    return;
                }
                ChannelBody::PeerPortResponse {
                    request_id,
                    sdk_id,
                    port,
                    ..
                } if c.outgoing => {
                    if request_id != c.sdk_id as u64 {
                        tracing::warn!(
                            target: "session",
                            "[session] hardware-service ignoring mismatched PeerPortResponse expected={} got={request_id}",
                            c.sdk_id
                        );
                        return;
                    }
                    if c.channel.is_some() {
                        return;
                    }
                    let (local_ip, peer_ip) = self.route_for(c.physical);
                    let iface = self.bind_iface_for(c.physical);
                    match hyperclix_media::net::bind_udp(local_ip, 0, iface.as_deref())
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|socket| {
                            self.spawn_media(
                                c,
                                socket,
                                Some(SocketAddr::from((peer_ip, port))),
                                sdk_id,
                                false,
                            )
                        }) {
                        Ok(channel) => {
                            c.channel = Some(channel);
                            tracing::info!(
                                target: "session",
                                "[session] hardware-service PeerPortResponse port={} sdk_id={}",
                                port,
                                sdk_id
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                target: "session",
                                "[session] hardware-service failed to open media channel: {error:#}"
                            );
                            if let Some(reply) = c.reply.take() {
                                let _ = reply.send(Err(error));
                            }
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
        let response = match CameraEnvelope::decode(data) {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(target: "session", "[session] hardware-service decode failed: {error:#}");
                return;
            }
        };
        let req_action = response.body.as_ref().map_or(0, |b| b.action());
        tracing::info!(
            target: "session",
            "[session] hardware-service recv action={req_action} seq={} type={}",
            response.seq_id(),
            response.packet_type()
        );
        let Some(packet) = crate::session::device::hardware_metadata_reply(
            self.session.account(),
            self.session.device_name(),
            self.session.calling_enabled(),
            &response,
        ) else {
            return;
        };
        if let Some(channel) = &c.channel
            && let Err(error) = channel.send(&packet).await
        {
            tracing::warn!(
                target: "session",
                "[session] hardware-service response send failed (receiver dropped/closed): {error:#}"
            );
        }
    }
}
