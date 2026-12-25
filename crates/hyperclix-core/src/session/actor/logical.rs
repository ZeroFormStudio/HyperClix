//! Logical service handshake and Networking device helpers.
use super::super::{Channel, NETWORKING, SdkPlatform, random_id};
use super::{LogicalConnection, PhysicalActor, UpgradeState};
use crate::{
    Result,
    protocol::messages::{
        camera::CameraEnvelope,
        data::DataFrame,
        device::{NetworkDevice, NetworkDeviceExt},
        lyra::{
            LogicalBody, LogicalEnvelope, LogicalFrame, LogicalSync, ServiceRequest,
            decode_quick_peer_port, encode_user_info, make_service_response, uid_feature,
        },
        sdk::ChannelControl,
        upgrade,
    },
    session::ChannelEvent,
    transport::auth::Auth,
};
use anyhow::{Context, ensure};
use std::time::Duration;
use tokio::sync::oneshot;

impl PhysicalActor {
    pub(super) fn start_logical(
        &mut self,
        service: &str,
        trust: u32,
        platform: SdkPlatform,
        user_data: &str,
        timeout: Duration,
        reply: &mut Option<oneshot::Sender<Result<Channel>>>,
    ) -> Result<u32> {
        let local = self
            .allocate_local()
            .context("concurrent logical channel limit reached")?;
        let full = random_id();
        let auth = Auth::client(self.session.account(), self.peer_type)?;
        let timeout_ms = timeout.as_millis() as u64;
        let physical = if self.secondary_ready { 1 } else { 0 };
        let frame = LogicalFrame {
            local,
            remote: 0,
            full,
            encrypted: false,
            body: LogicalBody::Sync(LogicalSync {
                timeout_ms: Some(timeout_ms),
                trust: Some(trust),
                service: Some(service.to_owned()),
                uid_feature: Some(uid_feature(&self.session.account().uid)),
                key_index: None,
                cache: None,
            }),
        };
        self.queue_on(physical, &frame.encode())?;
        self.connections.insert(
            full,
            LogicalConnection::new(super::LogicalConnectionInit {
                physical,
                local,
                remote: 0,
                full,
                service: service.to_owned(),
                trust,
                user_data: if service == NETWORKING {
                    Vec::new()
                } else {
                    encode_user_info(platform as u32, user_data)
                },
                auth,
                outgoing: true,
                timeout_ms,
                reply: reply.take(),
                quick_request: None,
            }),
        );
        Ok(full)
    }
    fn allocate_local(&mut self) -> Option<u8> {
        for _ in 0..127 {
            let id = self.next_local;
            self.next_local = if id >= 127 { 1 } else { id + 1 };
            if !self.connections.values().any(|c| c.local == id) {
                return Some(id);
            }
        }
        None
    }
    pub(super) fn send_inner(
        &mut self,
        c: &LogicalConnection,
        body: &LogicalBody,
        encrypted: bool,
    ) -> Result<()> {
        let body = body.encode_inner();
        let body = if encrypted {
            c.auth.encrypt(&body)?
        } else {
            body
        };
        let envelope = LogicalEnvelope {
            local: c.local,
            remote: c.remote,
            full: c.full,
            encrypted,
            body,
        };
        self.queue_on(c.physical, &envelope.encode())
    }
    pub(super) async fn respond_request(
        &mut self,
        c: &mut LogicalConnection,
        request: ServiceRequest,
        upgrade_query: Option<Vec<u8>>,
    ) -> Result<bool> {
        ensure!(
            c.auth.complete(),
            "rejected service request before authentication completed"
        );
        ensure!(
            request.service() == c.service,
            "logical service name changed"
        );
        if c.service_responded {
            // The phone retransmits the same ServiceRequest when its ACK was
            // delayed. Re-send the cached acceptance (including any pending
            // upgrade payload) without creating a duplicate SDK port.
            self.send_inner(
                c,
                &LogicalBody::ServiceResponse {
                    response: make_service_response(0, c.user_data.clone(), Some(1)),
                    upgrade: c.upgrade.response_attachment(),
                },
                true,
            )?;
            return Ok(true);
        }
        let req_user_data = request.user_data();
        if !req_user_data.is_empty() {
            tracing::debug!(
                target: "session",
                "[session] inbound service user_data bytes={}",
                req_user_data.len(),
            );
        }
        if let Some(query) = &upgrade_query {
            self.upgrade_event(c.full, c.local, c.remote, c.outgoing, query);
        }
        if c.service != NETWORKING
            && !req_user_data.is_empty()
            && let Some(quick) = decode_quick_peer_port(req_user_data)?
        {
            c.quick_peer_port = Some(quick);
            self.phase(&format!(
                "inbound QuickConnect included SDK port request: full={} service={}",
                c.full, c.service
            ));
        }
        c.service_responded = true;
        self.phase(&format!(
            "inbound Logical accepted: full={} service={} medium={:?} upgrade_query={}, awaiting ACK",
            c.full,
            c.service,
            request.medium,
            upgrade_query.is_some()
        ));
        let current_link = self.link_kind_for(c.physical);
        let can_upgrade = current_link != crate::session::LinkKind::Direct
            && !self.secondary_ready
            && self.secondary.is_none()
            && self.upgrade.is_none()
            && !self
                .connections
                .values()
                .any(|other| other.upgrade.is_client());
        let wants_p2p = can_upgrade
            && (request.medium == Some(crate::session::MEDIUM_P2P)
                || (c.service == crate::protocol::service::PC_MISHARE_TRANSFER
                    && request.medium.is_none()
                    && current_link == crate::session::LinkKind::Ble));
        let response = make_service_response(0, c.user_data.clone(), Some(1));
        if wants_p2p {
            if self
                .session
                .inner
                .options
                .wifi_capabilities
                .is_some_and(crate::WifiCapabilities::supports_gc)
            {
                // Reply with an accepted `ServiceResponse` carrying a GC-only `ServerQuery`
                // so the phone starts its own P2P GO while Linux joins as GC.
                let address = self
                    .session
                    .inner
                    .options
                    .p2p_device_address
                    .as_deref()
                    .unwrap_or("02:00:00:00:00:00");
                let query = upgrade::query(address, upgrade::UpgradeMedium::P2p);
                self.send_inner(
                    c,
                    &LogicalBody::ServiceResponse {
                        response,
                        upgrade: Some(query.clone()),
                    },
                    true,
                )?;
                c.upgrade = UpgradeState::Client { query };
                c.phase = 3;
                self.phase(&format!(
                    "replied SERVER_QUERY(GC-only) to inbound P2P request full={} service={}, awaiting SERVER_AVAILABLE from phone GO",
                    c.full, c.service
                ));
                return Ok(true);
            } else if self.transport.medium() == crate::session::MEDIUM_BLE {
                tracing::warn!(
                    target: "session",
                    "[session] session={} rejecting inbound P2P upgrade channel full={} service={} on BLE: P2P GC capability unavailable",
                    self.session.log_id(),
                    c.full,
                    c.service
                );
                let reject = make_service_response(1, Vec::new(), Some(1));
                self.send_inner(
                    c,
                    &LogicalBody::ServiceResponse {
                        response: reject,
                        upgrade: None,
                    },
                    true,
                )?;
                c.quick_peer_port = None;
                if self.network_full == c.full {
                    self.reelect_network_full();
                }
                self.phase(
                    "inbound BLE service requested P2P upgrade, but P2P GC capability is disabled; rejected upgrade channel",
                );
                return Ok(false);
            } else {
                self.send_inner(
                    c,
                    &LogicalBody::ServiceResponse {
                        response,
                        upgrade: None,
                    },
                    true,
                )?;
                self.phase(
                    "inbound service requested P2P link upgrade, but P2P capability is disabled",
                );
            }
        } else {
            self.send_inner(
                c,
                &LogicalBody::ServiceResponse {
                    response,
                    upgrade: None,
                },
                true,
            )?;
        }
        // This phone does not send a separate logical Ack for the inbound
        // MiShare channel; it closes the channel if the advertised SDK port
        // is not answered. Reply right after the acceptance when not upgrading.
        if c.upgrade == UpgradeState::None
            && let Some(request) = c.quick_peer_port.take()
        {
            let (id, key) = crate::protocol::messages::sdk::decode_quick_peer_port(&request)?;
            self.respond_peer_port(c, id, &key).await?;
        }
        Ok(true)
    }
    pub(super) async fn respond_peer_port(
        &mut self,
        c: &mut LogicalConnection,
        request_id: u64,
        key: &[u8],
    ) -> Result<()> {
        if let Some(port) = c.sdk_port {
            let reply = ChannelControl::peer_port_response(request_id, c.sdk_id, port);
            self.queue_on(
                c.physical,
                &DataFrame::encode_sdk(c.peer_local, true, &c.auth.encrypt(&reply.encode())?),
            )?;
            self.phase(&format!(
                "duplicate inbound SDK port request, reusing full={} service={} port={port}",
                c.full, c.service
            ));
            return Ok(());
        }
        c.trans_key = key.to_vec();
        ensure!(c.trans_key.len() == 32, "invalid PeerPort key length");
        let (local_ip, _) = self.route_for(c.physical);
        let iface = self.bind_iface_for(c.physical);
        let socket = hyperclix_media::net::bind_udp(local_ip, 0, iface.as_deref()).await?;
        let port = socket.local_addr()?.port();
        let channel = self.spawn_media(c, socket, None, c.sdk_id, true)?;
        if c.service == crate::protocol::service::CAMERA_METADATA {
            let channel = channel.clone();
            let session = self.session.clone();
            tokio::spawn(async move {
                let mut events = channel.subscribe();
                loop {
                    let data = match events.recv().await {
                        Ok(ChannelEvent::Data(data)) => data,
                        Ok(ChannelEvent::Closed(_))
                        | Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(
                                target: "session",
                                "[session] reverse hardware channel lagged by {skipped} events; continuing"
                            );
                            continue;
                        }
                    };
                    let request = match <CameraEnvelope as prost::Message>::decode(data.as_slice())
                    {
                        Ok(request) => request,
                        Err(error) => {
                            tracing::warn!(
                                target: "session",
                                "[session] reverse hardware decode failed: {error:#} bytes={} head={}",
                                data.len(),
                                hex::encode(&data[..data.len().min(48)])
                            );
                            continue;
                        }
                    };
                    let req_action = request.body.as_ref().map_or(0, |b| b.action());
                    let Some(response) = crate::session::device::hardware_metadata_reply(
                        session.account(),
                        session.device_name(),
                        session.calling_enabled(),
                        &request,
                    ) else {
                        tracing::debug!(
                            target: "session",
                            "[session] reverse hardware ignored action={req_action} seq={}",
                            request.seq_id()
                        );
                        continue;
                    };
                    if let Err(error) = channel.send(&response).await {
                        tracing::warn!(
                            target: "session",
                            "[session] reverse hardware response failed: {error:#}"
                        );
                        break;
                    }
                    tracing::info!(
                        target: "session",
                        "[session] reverse hardware RESPONSE action={req_action} seq={} bytes={}",
                        request.seq_id(),
                        response.len()
                    );
                }
            });
        }
        c.channel = Some(channel);
        c.sdk_port = Some(port);
        let reply = ChannelControl::peer_port_response(request_id, c.sdk_id, port);
        self.queue_on(
            c.physical,
            &DataFrame::encode_sdk(c.peer_local, true, &c.auth.encrypt(&reply.encode())?),
        )?;
        self.phase(&format!(
            "responded to inbound SDK port request: full={} service={} port={port}, awaiting association",
            c.full, c.service
        ));
        Ok(())
    }
    pub(super) fn start_sdk(&mut self, c: &LogicalConnection) -> Result<()> {
        tracing::info!(
            target: "session",
            "[session] start_sdk full={} service={} physical={} sdk_id={} key_len={} remote={}",
            c.full,
            c.service,
            c.physical,
            c.sdk_id,
            c.trans_key.len(),
            c.peer_local
        );
        let request =
            ChannelControl::peer_port_request(c.sdk_id as u64, c.full, c.trans_key.clone());
        let clear = request.encode();
        tracing::debug!(
            target: "session",
            "[session] start_sdk clear bytes={} hex={}",
            clear.len(),
            hex::encode(&clear)
        );
        let encrypted = c.auth.encrypt(&clear)?;
        let wrapped = DataFrame::encode_sdk(
            if c.peer_local != 0 {
                c.peer_local
            } else {
                c.remote
            },
            true,
            &encrypted,
        );
        tracing::debug!(
            target: "session",
            "[session] start_sdk wrapped bytes={} slot={} head={}",
            wrapped.len(),
            c.peer_local,
            hex::encode(&wrapped[..wrapped.len().min(32)])
        );
        self.queue_on(c.physical, &wrapped)
    }

    pub(super) fn remember_networking_peer(&mut self, device: &NetworkDevice) -> Result<bool> {
        let id = String::from_utf8(device.full_id().to_vec())?;
        if !id.is_empty() {
            ensure!(
                id.len() >= 8 && id.is_ascii(),
                "phone Networking DeviceInfo.f3 is not a valid public device ID"
            );
            *self.session.inner.peer_short.lock().unwrap() = id[..8].to_owned();
        }
        let learned_name = device
            .name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                device
                    .market_name
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            });
        let learned_type = device.device_type.map(|t| t as u32).filter(|&t| t != 0);
        self.session
            .update_peer_identity(learned_name, learned_type);
        let region = device.region().to_owned();
        *self.session.inner.peer_services.lock().unwrap() =
            device.services_map().into_iter().collect();
        let lan_ip = device.lan_ip_addr();
        let lan_port = device.lan_port_u16();
        let wifi_ssid = device.wifi_ssid_str();
        if let Some(port) = lan_port {
            *self.session.inner.peer_lan_port.lock().unwrap() = Some(port);
        }
        if let (Some(ip), Some(port)) = (lan_ip, lan_port) {
            *self.session.inner.peer_lan.lock().unwrap() = Some(crate::session::PeerLanInfo {
                ip,
                port,
                ssid: wifi_ssid.clone(),
            });
            tracing::info!(
                target: "session",
                "[session] session={} peer LAN info from Networking: ip={ip} port={port} ssid={wifi_ssid:?}",
                self.session.log_id(),
            );
        } else if self.transport.kind() == crate::session::LinkKind::Ble {
            tracing::info!(
                target: "session",
                "[session] session={} BLE Networking peer had incomplete LAN info: ip={lan_ip:?} port={lan_port:?} ssid={wifi_ssid:?}",
                self.session.log_id(),
            );
        }
        let learn_region = self.session.inner.options.build_region.is_none()
            && !region.is_empty()
            && *self.session.inner.region.lock().unwrap() != region;
        if learn_region {
            let mut own = self.own_device.clone();
            own.region = Some(region.clone());
            self.replace_own_device(own);
            *self.session.inner.region.lock().unwrap() = region.clone();
            self.phase(&format!(
                "Networking: adopting protocol region {region} from authenticated phone"
            ));
        }
        Ok(learn_region)
    }

    pub(super) fn replace_own_device(&mut self, mut device: NetworkDevice) {
        self.service_version = self.service_version.wrapping_add(1);
        device.service_version = Some(self.service_version);
        self.own_device = device;
    }
}

pub(super) fn network_transport(c: &LogicalConnection, module: u8, data: &[u8]) -> Result<Vec<u8>> {
    let payload = crate::protocol::messages::data::NetworkingPayload {
        module,
        body: data.to_vec(),
    }
    .encode();
    let payload = c.auth.encrypt(&payload)?;
    Ok(crate::protocol::messages::data::DataFrame {
        kind: crate::protocol::messages::data::DataKind::Networking,
        slot: c.remote,
        encrypted: true,
        payload,
    }
    .encode())
}
