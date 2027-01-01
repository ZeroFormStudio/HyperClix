//! Short-lived DNS-SD browse on the selected IPv4 interface.
use super::{LanAdapter, LanEndpoint, ParsedAppData, parse_app_data};
use crate::net;
use anyhow::Result;
use hickory_proto::{
    op::{Message, MessageType, OpCode, Query},
    rr::{Name, RData, RecordType},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    time::Duration,
};

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;
const APP_DATA_PREFIX: &[u8] = b"AppData=";
const SERVICE: &str = "_lyra-mdns._udp.local.";
const MICONNECT_SERVICE: &str = "_mi-connect._udp.local.";
const LAN_AUDIO_SERVICE: &str = "_miplay_lan._tcp.local.";

pub(super) async fn browse(
    adapter: &LanAdapter,
    duration: Duration,
    account_filter: Option<[u8; 2]>,
) -> Result<Vec<LanEndpoint>> {
    let socket = net::bind_multicast(adapter, GROUP, PORT)?;
    let service = Name::from_ascii(SERVICE)?;
    let mut records = Records::default();
    let mut packet = vec![0; u16::MAX as usize];
    let mut retry = tokio::time::interval(Duration::from_secs(1));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let deadline = tokio::time::sleep(duration);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            _ = retry.tick() => {
                socket.send_to(&records.query(&service).to_vec()?, (GROUP, PORT)).await?;
            }
            received = socket.recv_from(&mut packet) => {
                let (len, from) = received?;
                if from.port() == PORT && let Ok(msg) = Message::from_vec(&packet[..len]) {
                    records.apply(&service, msg, adapter.address, account_filter);
                }
            }
        }
    }
    Ok(records.endpoints())
}

pub(super) async fn publish_audio(
    adapter: &LanAdapter,
    identity: &hyperclix_proto::messages::audio_handoff::AudioDiscoveryIdentity,
    lyra_port: u16,
    control_port: u16,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use hickory_proto::rr::{
        Record,
        rdata::{A, PTR, SRV, TXT},
    };
    use hyperclix_proto::messages::audio_handoff::{
        LAN_DISCOVERY_PORT, MICONNECT_PORT, encode_debug_ip,
    };

    let mdns_sock = net::bind_multicast(adapter, GROUP, PORT)?;
    let lan_sock = net::bind_multicast(adapter, GROUP, LAN_DISCOVERY_PORT)
        .inspect_err(|err| tracing::warn!("UDP 5355 audio LAN discovery bind skipped: {err}"))
        .ok();

    let lyra_svc = Name::from_ascii(SERVICE)?;
    let lyra_inst = Name::from_ascii(format!("{}.{SERVICE}", identity.device_id))?;
    let micon_svc = Name::from_ascii(MICONNECT_SERVICE)?;
    let micon_inst =
        Name::from_labels([identity.instance_name.as_bytes()])?.append_domain(&micon_svc)?;
    let lan_svc = Name::from_ascii(LAN_AUDIO_SERVICE)?;
    let lan_inst =
        Name::from_labels([identity.instance_name.as_bytes()])?.append_domain(&lan_svc)?;
    let host = Name::from_ascii(format!("{}.local.", identity.device_id))?;

    let app_data_b64 = STANDARD.encode(identity.lyra_app_data(lyra_port));
    let masked_ip = encode_debug_ip(adapter.address);
    let micon_txt_raw = identity.miconnect_txt();
    let lan_txt_raw = identity.lan_discovery_txt();

    let build_lyra = |txid: u16, ttl: u32, tag: &str| -> Result<Vec<u8>> {
        let mut parts: Vec<Vec<u8>> = app_data_b64
            .as_bytes()
            .chunks(240)
            .map(|chunk| {
                let mut part = APP_DATA_PREFIX.to_vec();
                part.extend_from_slice(chunk);
                part
            })
            .collect();
        parts.push(b"MediumType=8192".to_vec());
        parts.push(b"CH=0".to_vec());
        parts.push(format!("DebugInfo={{msg:{tag}, ifname:STA, v4:{masked_ip}}}").into_bytes());
        parts.push(format!("TS={}", hyperclix_proto::epoch_ms()).into_bytes());
        let txt = TXT::try_new(parts.into_iter())?;

        let mut msg = Message::response(txid, OpCode::Query);
        msg.metadata.authoritative = true;
        msg.add_answer(Record::from_rdata(
            lyra_svc.clone(),
            ttl,
            RData::PTR(PTR(lyra_inst.clone())),
        ));
        msg.add_additional(Record::from_rdata(
            lyra_inst.clone(),
            ttl,
            RData::SRV(SRV::new(0, 0, PORT, host.clone())),
        ));
        msg.add_additional(Record::from_rdata(lyra_inst.clone(), ttl, RData::TXT(txt)));
        msg.add_additional(Record::from_rdata(
            host.clone(),
            ttl,
            RData::A(A(adapter.address)),
        ));
        Ok(msg.to_vec()?)
    };

    let build_micon = |txid: u16, ttl: u32| -> Result<Vec<u8>> {
        let txt = TXT::try_new(micon_txt_raw.iter().cloned())?;
        let mut msg = Message::response(txid, OpCode::Query);
        msg.metadata.authoritative = true;
        msg.add_answer(Record::from_rdata(
            micon_svc.clone(),
            ttl,
            RData::PTR(PTR(micon_inst.clone())),
        ));
        msg.add_additional(Record::from_rdata(
            micon_inst.clone(),
            ttl,
            RData::SRV(SRV::new(0, 0, MICONNECT_PORT, host.clone())),
        ));
        msg.add_additional(Record::from_rdata(micon_inst.clone(), ttl, RData::TXT(txt)));
        msg.add_additional(Record::from_rdata(
            host.clone(),
            ttl,
            RData::A(A(adapter.address)),
        ));
        Ok(msg.to_vec()?)
    };

    let build_lan = |txid: u16, ttl: u32| -> Vec<u8> {
        encode_lan_dns_sd_response(
            txid,
            ttl,
            &identity.instance_name,
            &identity.device_id,
            adapter.address,
            control_port,
            lan_txt_raw.as_bytes(),
        )
    };

    let send_log =
        async |sock: &tokio::net::UdpSocket, pkt: &[u8], dst: std::net::SocketAddr, label: &str| {
            if let Err(err) = sock.send_to(pkt, dst).await {
                tracing::debug!(%dst, label, "audio discovery send failed: {err}");
            }
        };
    let mdns_dst = std::net::SocketAddr::from((GROUP, PORT));
    let lan_dst = std::net::SocketAddr::from((GROUP, LAN_DISCOVERY_PORT));

    // Initial 3-round burst across all discovery channels so phones with cold caches see us immediately.
    for round in 0..3 {
        if *stop.borrow() {
            return Ok(());
        }
        send_log(
            &mdns_sock,
            &build_lyra(0, 120, "announcement")?,
            mdns_dst,
            "lyra-announce",
        )
        .await;
        send_log(
            &mdns_sock,
            &build_micon(0, 120)?,
            mdns_dst,
            "micon-announce",
        )
        .await;
        if let Some(sock) = &lan_sock {
            send_log(sock, &build_lan(0, 60), lan_dst, "lan5355-announce").await;
        }
        if round < 2 {
            tokio::select! {
                _ = stop.changed() => if *stop.borrow() { break; },
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    }

    let mut refresh = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(30),
        Duration::from_secs(30),
    );
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut mdns_buf = vec![0u8; 4096];
    let mut lan_buf = vec![0u8; 4096];

    while !*stop.borrow() {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            _ = refresh.tick() => {
                send_log(&mdns_sock, &build_lyra(0, 120, "refresh")?, mdns_dst, "lyra-refresh").await;
                send_log(&mdns_sock, &build_micon(0, 120)?, mdns_dst, "micon-refresh").await;
                if let Some(sock) = &lan_sock {
                    send_log(sock, &build_lan(0, 60), lan_dst, "lan5355-refresh").await;
                }
            }
            received = mdns_sock.recv_from(&mut mdns_buf) => {
                let (len, sender) = received?;
                let Ok(query) = Message::from_vec(&mdns_buf[..len]) else {
                    continue;
                };
                if query.metadata.message_type != MessageType::Query {
                    continue;
                }
                let wants_lyra = query
                    .queries
                    .iter()
                    .any(|q| [&lyra_svc, &lyra_inst, &host].contains(&q.name()));
                let wants_micon = query
                    .queries
                    .iter()
                    .any(|q| [&micon_svc, &micon_inst, &host].contains(&q.name()));
                let txid = query.id;
                if wants_lyra {
                    // Always multicast so HyperOS's multicast browse socket receives the reply.
                    let mcast_pkt = build_lyra(txid, 120, "reply")?;
                    send_log(&mdns_sock, &mcast_pkt, mdns_dst, "lyra-mcast-reply").await;
                    if sender.port() != PORT {
                        send_log(&mdns_sock, &mcast_pkt, sender, "lyra-ucast-reply").await;
                    }
                    tracing::debug!(%sender, "answered _lyra-mdns audio discovery query");
                }
                if wants_micon {
                    let mcast_pkt = build_micon(txid, 120)?;
                    send_log(&mdns_sock, &mcast_pkt, mdns_dst, "micon-mcast-reply").await;
                    if sender.port() != PORT {
                        send_log(&mdns_sock, &mcast_pkt, sender, "micon-ucast-reply").await;
                    }
                    tracing::debug!(%sender, "answered _mi-connect audio discovery query");
                }
            }
            received = async { lan_sock.as_ref().unwrap().recv_from(&mut lan_buf).await }, if lan_sock.is_some() => {
                let (len, sender) = received?;
                let Ok(query) = Message::from_vec(&lan_buf[..len]) else {
                    continue;
                };
                if query.metadata.message_type != MessageType::Query {
                    continue;
                }
                if query
                    .queries
                    .iter()
                    .any(|q| [&lan_svc, &lan_inst, &host].contains(&q.name()))
                {
                    let pkt = build_lan(query.id, 10);
                    send_log(lan_sock.as_ref().unwrap(), &pkt, sender, "lan5355-reply").await;
                    tracing::debug!(%sender, "answered UDP 5355 _miplay_lan discovery query");
                }
            }
        }
    }

    send_log(
        &mdns_sock,
        &build_lyra(0, 0, "goodbye")?,
        mdns_dst,
        "lyra-goodbye",
    )
    .await;
    send_log(&mdns_sock, &build_micon(0, 0)?, mdns_dst, "micon-goodbye").await;
    if let Some(sock) = &lan_sock {
        send_log(sock, &build_lan(0, 0), lan_dst, "lan5355-goodbye").await;
    }
    Ok(())
}

/// Encode a compact RFC 1035 / legacy DNS-SD response for `_miplay_lan._tcp.local.`
/// with deterministic single-hop compression pointers matching peer legacy parsers.
fn encode_lan_dns_sd_response(
    txid: u16,
    ttl: u32,
    instance_label: &str,
    host_label: &str,
    ip: Ipv4Addr,
    control_port: u16,
    txt: &[u8],
) -> Vec<u8> {
    const CACHE_FLUSH_IN: u16 = 0x8001;
    let push_label = |out: &mut Vec<u8>, label: &[u8]| {
        let len = label.len().min(63);
        out.push(len as u8);
        out.extend_from_slice(&label[..len]);
    };
    let push_ptr = |out: &mut Vec<u8>, off: u16| {
        out.extend_from_slice(&(0xC000u16 | (off & 0x3FFF)).to_be_bytes());
    };

    let mut out = Vec::with_capacity(384);
    out.extend_from_slice(&txid.to_be_bytes());
    out.extend_from_slice(&0x8400u16.to_be_bytes()); // authoritative response
    out.extend_from_slice(&0u16.to_be_bytes()); // QDCOUNT = 0
    out.extend_from_slice(&1u16.to_be_bytes()); // ANCOUNT = 1 (PTR)
    out.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT = 0
    out.extend_from_slice(&3u16.to_be_bytes()); // ARCOUNT = 3 (SRV, TXT, A)

    // Answer: PTR _miplay_lan._tcp.local. -> <instance_label>._miplay_lan._tcp.local.
    let svc_off = out.len() as u16;
    push_label(&mut out, b"_miplay_lan");
    push_label(&mut out, b"_tcp");
    push_label(&mut out, b"local");
    out.push(0);
    out.extend_from_slice(&12u16.to_be_bytes()); // PTR
    out.extend_from_slice(&1u16.to_be_bytes()); // IN (shared)
    out.extend_from_slice(&ttl.to_be_bytes());
    let inst_bytes = &instance_label.as_bytes()[..instance_label.len().min(63)];
    out.extend_from_slice(&((1 + inst_bytes.len() + 2) as u16).to_be_bytes());
    let inst_off = out.len() as u16;
    push_label(&mut out, inst_bytes);
    push_ptr(&mut out, svc_off);

    // Additional 1: SRV -> <host_label>.local. : control_port
    push_ptr(&mut out, inst_off);
    out.extend_from_slice(&33u16.to_be_bytes()); // SRV
    out.extend_from_slice(&CACHE_FLUSH_IN.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    let srv_len_pos = out.len();
    out.extend_from_slice(&0u16.to_be_bytes());
    let srv_rdata_start = out.len();
    out.extend_from_slice(&0u16.to_be_bytes()); // priority
    out.extend_from_slice(&0u16.to_be_bytes()); // weight
    out.extend_from_slice(&control_port.to_be_bytes());
    let host_off = out.len() as u16;
    push_label(&mut out, host_label.as_bytes());
    push_label(&mut out, b"local");
    out.push(0);
    let srv_len = (out.len() - srv_rdata_start) as u16;
    out[srv_len_pos..srv_len_pos + 2].copy_from_slice(&srv_len.to_be_bytes());

    // Additional 2: TXT appdata=...
    push_ptr(&mut out, inst_off);
    out.extend_from_slice(&16u16.to_be_bytes()); // TXT
    out.extend_from_slice(&CACHE_FLUSH_IN.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    let txt_slice = &txt[..txt.len().min(255)];
    out.extend_from_slice(&((1 + txt_slice.len()) as u16).to_be_bytes());
    out.push(txt_slice.len() as u8);
    out.extend_from_slice(txt_slice);

    // Additional 3: A <host_label>.local. -> ip
    push_ptr(&mut out, host_off);
    out.extend_from_slice(&1u16.to_be_bytes()); // A
    out.extend_from_slice(&CACHE_FLUSH_IN.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&4u16.to_be_bytes());
    out.extend_from_slice(&ip.octets());

    out
}

// PTR, SRV, TXT and A records can arrive in separate responses and in any order.
#[derive(Default)]
struct Records {
    instances: BTreeSet<Name>,
    targets: BTreeMap<Name, Name>,
    app_data: BTreeMap<Name, ParsedAppData>,
    addresses: BTreeMap<Name, BTreeSet<Ipv4Addr>>,
}

impl Records {
    fn query(&self, service: &Name) -> Message {
        let mut msg = Message::new(0, MessageType::Query, OpCode::Query);
        msg.add_query(Query::query(service.clone(), RecordType::PTR));
        for instance in &self.instances {
            if !self.app_data.contains_key(instance) {
                msg.add_query(Query::query(instance.clone(), RecordType::TXT));
            }
            match self.targets.get(instance) {
                None => {
                    msg.add_query(Query::query(instance.clone(), RecordType::SRV));
                }
                Some(host) if self.addresses.get(host).is_none_or(BTreeSet::is_empty) => {
                    msg.add_query(Query::query(host.clone(), RecordType::A));
                }
                _ => {}
            }
        }
        msg
    }

    fn apply(
        &mut self,
        service: &Name,
        msg: Message,
        local: Ipv4Addr,
        account_filter: Option<[u8; 2]>,
    ) {
        if msg.metadata.message_type != MessageType::Response {
            return;
        }
        for record in msg.answers.into_iter().chain(msg.additionals) {
            let name = record.name;
            let goodbye = record.ttl == 0;
            match record.data {
                RData::PTR(ptr) if name == *service && ptr.0.base_name() == *service => {
                    if goodbye {
                        self.instances.remove(&ptr.0);
                    } else {
                        self.instances.insert(ptr.0);
                    }
                }
                RData::SRV(srv) if name.base_name() == *service => {
                    if goodbye {
                        self.targets.remove(&name);
                    } else {
                        self.targets.insert(name, srv.target);
                    }
                }
                RData::TXT(txt) if name.base_name() == *service => {
                    let mut raw = Vec::new();
                    for part in &txt.txt_data {
                        if let Some((key, data)) = part.split_at_checked(APP_DATA_PREFIX.len())
                            && key.eq_ignore_ascii_case(APP_DATA_PREFIX)
                        {
                            raw.extend_from_slice(data);
                        }
                    }
                    if !goodbye && let Some(data) = parse_app_data(&raw, account_filter) {
                        self.app_data.insert(name, data);
                    } else {
                        self.app_data.remove(&name);
                    }
                }
                RData::A(a) => {
                    let ip = a.0;
                    if ip == local
                        || ip.is_loopback()
                        || ip.is_unspecified()
                        || ip.is_multicast()
                        || ip.is_broadcast()
                    {
                        continue;
                    }
                    let ips = self.addresses.entry(name).or_default();
                    if goodbye {
                        ips.remove(&ip);
                    } else {
                        ips.insert(ip);
                    }
                }
                _ => {}
            }
        }
    }

    fn endpoints(&self) -> Vec<LanEndpoint> {
        let mut by_addr: BTreeMap<(Ipv4Addr, u16), LanEndpoint> = BTreeMap::new();
        for instance in &self.instances {
            let Some(data) = self.app_data.get(instance) else {
                continue;
            };
            let Some(ip) = self
                .targets
                .get(instance)
                .and_then(|host| self.addresses.get(host))
                .and_then(BTreeSet::first)
            else {
                continue;
            };
            let candidate = LanEndpoint {
                ip: *ip,
                port: data.port,
                name: data.name.clone(),
                device_type: data.device_type,
                instance: instance.to_lowercase().to_utf8(),
                advertising_id: data.advertising_id.clone(),
                same_account: data.same_account,
            };
            by_addr
                .entry((*ip, data.port))
                .and_modify(|existing| {
                    if candidate.name.len() > existing.name.len()
                        || (existing.advertising_id.is_none() && candidate.advertising_id.is_some())
                    {
                        *existing = candidate.clone();
                    }
                })
                .or_insert(candidate);
        }
        let mut by_adv: BTreeMap<String, LanEndpoint> = BTreeMap::new();
        let mut out = Vec::new();
        for ep in by_addr.into_values() {
            if let Some(adv) = &ep.advertising_id {
                by_adv
                    .entry(adv.clone())
                    .and_modify(|existing| {
                        if ep.name.len() > existing.name.len() {
                            *existing = ep.clone();
                        }
                    })
                    .or_insert(ep);
            } else {
                out.push(ep);
            }
        }
        out.extend(by_adv.into_values());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{sys::net::loopback_adapter, transport::discovery::discover_lan};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use hickory_proto::rr::{
        Record,
        rdata::{A, PTR, SRV, TXT},
    };

    fn responses() -> Result<(Message, Message)> {
        let service = Name::from_ascii(SERVICE)?;
        let instance = Name::from_ascii(format!("Phone.{SERVICE}"))?;
        let host = Name::from_ascii("phone.local.")?;
        let mut ptr = Message::response(0, OpCode::Query);
        ptr.add_answer(Record::from_rdata(
            service,
            120,
            RData::PTR(PTR(instance.clone())),
        ));
        let mut info = Message::response(0, OpCode::Query);
        let wire = STANDARD.encode([0, 0, 3, 0, 0, 0, 0, 2, 1, b'P', 10, 3, 1, 0x88, 0x46]);
        let txt = TXT::try_new(
            [
                format!("appDATA={}", &wire[..8]).into_bytes(),
                format!("AppData={}", &wire[8..]).into_bytes(),
            ]
            .into_iter(),
        )?;
        info.add_answer(Record::from_rdata(instance.clone(), 120, RData::TXT(txt)));
        info.add_additional(Record::from_rdata(
            instance,
            120,
            RData::SRV(SRV::new(0, 0, 1, host.clone())),
        ));
        info.add_additional(Record::from_rdata(
            host.clone(),
            120,
            RData::A(A(Ipv4Addr::LOCALHOST)),
        ));
        info.add_additional(Record::from_rdata(
            host,
            120,
            RData::A(A(Ipv4Addr::new(192, 0, 2, 2))),
        ));
        Ok((ptr, info))
    }

    #[test]
    fn split_records_resolve_in_both_orders_and_goodbye_removes_service() -> Result<()> {
        let service = Name::from_ascii(SERVICE)?;
        let (mut ptr, info) = responses()?;
        let mut records = Records::default();
        records.apply(&service, ptr.clone(), Ipv4Addr::LOCALHOST, None);
        assert!(records.endpoints().is_empty());
        assert_eq!(records.query(&service).queries.len(), 3);
        records.apply(&service, info.clone(), Ipv4Addr::LOCALHOST, None);
        let endpoints = records.endpoints();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].port, 34886);
        assert_eq!(endpoints[0].ip, Ipv4Addr::new(192, 0, 2, 2));
        assert_eq!(records.query(&service).queries.len(), 1);
        let mut early = Records::default();
        early.apply(&service, info, Ipv4Addr::LOCALHOST, None);
        early.apply(&service, ptr.clone(), Ipv4Addr::LOCALHOST, None);
        assert_eq!(early.endpoints(), endpoints);
        ptr.answers[0].ttl = 0;
        early.apply(&service, ptr, Ipv4Addr::LOCALHOST, None);
        assert!(early.endpoints().is_empty());
        Ok(())
    }

    #[test]
    fn duplicate_instances_for_same_endpoint_collapse_into_one() -> Result<()> {
        let service = Name::from_ascii(SERVICE)?;
        let (ptr1, info1) = responses()?;
        let mut records = Records::default();
        records.apply(&service, ptr1, Ipv4Addr::LOCALHOST, None);
        records.apply(&service, info1, Ipv4Addr::LOCALHOST, None);

        let instance2 = Name::from_ascii(format!("Phone2.{SERVICE}"))?;
        let host = Name::from_ascii("phone.local.")?;
        let mut dup = Message::response(0, OpCode::Query);
        dup.add_answer(Record::from_rdata(
            service.clone(),
            120,
            RData::PTR(PTR(instance2.clone())),
        ));
        let wire = STANDARD.encode([
            0, 0, 3, 0, 0, 0, 0, 2, 5, b'P', b'h', b'o', b'n', b'e', 10, 3, 1, 0x88, 0x46,
        ]);
        let txt = TXT::try_new([format!("AppData={wire}").into_bytes()].into_iter())?;
        dup.add_answer(Record::from_rdata(instance2.clone(), 120, RData::TXT(txt)));
        dup.add_additional(Record::from_rdata(
            instance2,
            120,
            RData::SRV(SRV::new(0, 0, 1, host)),
        ));
        records.apply(&service, dup, Ipv4Addr::LOCALHOST, None);

        let endpoints = records.endpoints();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].name, "Phone");
        Ok(())
    }

    #[tokio::test]
    async fn browse_pins_queries_and_receives_multicast_replies() -> Result<()> {
        for invalid in ["", "hc-no-such-if"] {
            assert!(discover_lan(invalid, Duration::ZERO, None).await.is_err());
        }
        let loopback = loopback_adapter();
        let adapter = LanAdapter::resolve(&loopback).await?;
        let peer = net::bind_multicast(&adapter, GROUP, PORT)?;
        let answer = async {
            let mut buf = [0; 1024];
            let (len, from) = peer.recv_from(&mut buf).await?;
            assert_eq!(from.ip(), adapter.address);
            let query = Message::from_vec(&buf[..len])?;
            assert_eq!(query.queries[0].query_type(), RecordType::PTR);
            let (ptr, info) = responses()?;
            for msg in [ptr, info] {
                peer.send_to(&msg.to_vec()?, (GROUP, PORT)).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (endpoints, _) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::try_join!(
                discover_lan(&loopback, Duration::from_millis(250), None),
                answer
            )
        })
        .await??;
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].name, "P");
        Ok(())
    }

    #[test]
    fn lan_dns_sd_response_encodes_valid_ptr_srv_txt_and_a_records() -> Result<()> {
        let pkt = encode_lan_dns_sd_response(
            0x1234,
            60,
            "ZeroFormPC(4FOiooX0oA)",
            "3304620C",
            Ipv4Addr::new(10, 10, 0, 217),
            8899,
            br#"appdata={"supportLyra":true,"type":3,"idhash":"NEZP"}"#,
        );
        let msg = Message::from_vec(&pkt)?;
        assert_eq!(msg.id, 0x1234);
        assert!(msg.metadata.authoritative);
        assert_eq!(msg.answers.len(), 1);
        assert_eq!(msg.additionals.len(), 3);
        assert!(matches!(
            &msg.additionals[0].data,
            RData::SRV(srv) if srv.port == 8899
        ));
        assert!(matches!(
            &msg.additionals[2].data,
            RData::A(a) if a.0 == Ipv4Addr::new(10, 10, 0, 217)
        ));
        Ok(())
    }
}
