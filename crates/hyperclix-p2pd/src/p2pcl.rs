//! Pure-Rust Generic Netlink (`nl80211`) helpers for concurrent `__p2pcl` connections.
//!
//! Enables zero-disconnect concurrent Wi-Fi Direct on single-managed / multi-channel drivers
//! such as Intel `iwlwifi` (`#{ managed } <= 1, #{ P2P-client, P2P-GO } <= 1, #channels <= 2`),
//! bypassing `wpa_supplicant`'s forced switch of `__p2pcl` back to `managed` (`-EBUSY`).
use crate::net::parse_mac;
use anyhow::{Context, Result, bail};
use netlink_packet_core::{
    DecodeError, DefaultNla, Emitable, NLM_F_ACK, NLM_F_DUMP, NLM_F_REQUEST, NLMSG_ALIGNTO,
    NetlinkDeserializable, NetlinkHeader, NetlinkMessage, NetlinkPayload, NetlinkSerializable,
    NlasIterator, parse_u16, parse_u32,
};
use netlink_sys::{Socket, SocketAddr, protocols::NETLINK_GENERIC};
use std::{
    collections::BTreeMap,
    io,
    os::fd::AsRawFd,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

const GENL_ID_CTRL: u16 = 16;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
const CTRL_ATTR_MCAST_GROUPS: u16 = 7;
const CTRL_ATTR_MCAST_GRP_NAME: u16 = 1;
const CTRL_ATTR_MCAST_GRP_ID: u16 = 2;
const NLA_F_NESTED: u16 = 1 << 15;

// Verified against <linux/nl80211.h>.
const NL80211_CMD_GET_WIPHY: u8 = 1;
const NL80211_CMD_SET_KEY: u8 = 10;
const NL80211_CMD_NEW_KEY: u8 = 11;
const NL80211_CMD_SET_STATION: u8 = 20;
const NL80211_CMD_CONNECT: u8 = 46;
const NL80211_CMD_DISCONNECT: u8 = 48;

const NL80211_ATTR_WIPHY: u16 = 1;
const NL80211_ATTR_IFINDEX: u16 = 3;
const NL80211_ATTR_MAC: u16 = 6;
const NL80211_ATTR_KEY_DATA: u16 = 7;
const NL80211_ATTR_KEY_IDX: u16 = 8;
const NL80211_ATTR_KEY_CIPHER: u16 = 9;
const NL80211_ATTR_KEY_SEQ: u16 = 10;
const NL80211_ATTR_KEY_DEFAULT: u16 = 11;
const NL80211_ATTR_WIPHY_FREQ: u16 = 38;
const NL80211_ATTR_IE: u16 = 42;
const NL80211_ATTR_SSID: u16 = 52;
const NL80211_ATTR_AUTH_TYPE: u16 = 53;
const NL80211_ATTR_KEY_TYPE: u16 = 55;
const NL80211_ATTR_STA_FLAGS2: u16 = 67;
const NL80211_ATTR_PRIVACY: u16 = 70;
const NL80211_ATTR_STATUS_CODE: u16 = 72;
const NL80211_ATTR_CIPHER_SUITES_PAIRWISE: u16 = 73;
const NL80211_ATTR_CIPHER_SUITE_GROUP: u16 = 74;
const NL80211_ATTR_WPA_VERSIONS: u16 = 75;
const NL80211_ATTR_AKM_SUITES: u16 = 76;
const NL80211_ATTR_CONTROL_PORT_ETHERTYPE: u16 = 102;
const NL80211_ATTR_CONTROL_PORT_NO_ENCRYPT: u16 = 103;
const NL80211_ATTR_KEY_DEFAULT_TYPES: u16 = 110;
const NL80211_ATTR_INTERFACE_COMBINATIONS: u16 = 120;
const NL80211_ATTR_SPLIT_WIPHY_DUMP: u16 = 174;

const NL80211_IFTYPE_STATION: u16 = 2;
const NL80211_IFTYPE_P2P_CLIENT: u16 = 8;
const NL80211_IFACE_LIMIT_MAX: u16 = 1;
const NL80211_IFACE_LIMIT_TYPES: u16 = 2;
const NL80211_IFACE_COMB_LIMITS: u16 = 1;
const NL80211_IFACE_COMB_MAXNUM: u16 = 2;

const NL80211_KEYTYPE_GROUP: u32 = 0;
const NL80211_KEYTYPE_PAIRWISE: u32 = 1;
const NL80211_KEY_DEFAULT_TYPE_MULTICAST: u16 = 2;
const NL80211_AUTHTYPE_OPEN_SYSTEM: u32 = 0;
const NL80211_WPA_VERSION_2: u32 = 2;
const WLAN_CIPHER_SUITE_CCMP: u32 = 0x000f_ac04;
const WLAN_AKM_SUITE_PSK: u32 = 0x000f_ac02;
const ETH_P_PAE: u16 = 0x888e;

/// Standard WPA2-PSK (RSN CCMP/CCMP) Information Element (22 bytes).
pub(crate) const RSN_IE_WPA2_CCMP: [u8; 22] = [
    0x30, 20, 0x01, 0x00, 0x00, 0x0f, 0xac, 0x04, 0x01, 0x00, 0x00, 0x0f, 0xac, 0x04, 0x01, 0x00,
    0x00, 0x0f, 0xac, 0x02, 0x00, 0x00,
];

#[derive(Debug)]
struct GenlMsg {
    family: u16,
    cmd: u8,
    attrs: Vec<u8>,
}

impl NetlinkSerializable for GenlMsg {
    fn message_type(&self) -> u16 {
        self.family
    }
    fn buffer_len(&self) -> usize {
        4 + self.attrs.len()
    }
    fn serialize(&self, buf: &mut [u8]) {
        buf[..4].copy_from_slice(&[self.cmd, 0, 0, 0]);
        buf[4..].copy_from_slice(&self.attrs);
    }
}

impl NetlinkDeserializable for GenlMsg {
    type Error = DecodeError;
    fn deserialize(h: &NetlinkHeader, p: &[u8]) -> std::result::Result<Self, DecodeError> {
        if p.len() < 4 {
            return Err(DecodeError::from("truncated genl header"));
        }
        Ok(Self {
            family: h.message_type,
            cmd: p[0],
            attrs: p[4..].to_vec(),
        })
    }
}

fn emit_nlas(nlas: &[DefaultNla]) -> Vec<u8> {
    let mut buf = vec![0u8; nlas.buffer_len()];
    nlas.emit(&mut buf);
    buf
}

fn nla_u8(kind: u16, v: u8) -> DefaultNla {
    DefaultNla::new(kind, vec![v])
}
fn nla_u16(kind: u16, v: u16) -> DefaultNla {
    DefaultNla::new(kind, v.to_ne_bytes().to_vec())
}
fn nla_u32(kind: u16, v: u32) -> DefaultNla {
    DefaultNla::new(kind, v.to_ne_bytes().to_vec())
}
fn nla_flag(kind: u16) -> DefaultNla {
    DefaultNla::new(kind, Vec::new())
}

pub(crate) struct Nl80211 {
    sock: Socket,
    family_id: u16,
    mlme_mcast: Option<u32>,
    seq: u32,
}

impl Nl80211 {
    pub(crate) fn open() -> Result<Self> {
        let mut sock = Socket::new(NETLINK_GENERIC).context("open NETLINK_GENERIC")?;
        sock.bind_auto().context("bind NETLINK_GENERIC")?;
        sock.connect(&SocketAddr::new(0, 0))
            .context("connect NETLINK_GENERIC")?;
        let tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 500_000,
        };
        let rc = unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&tv as *const libc::timeval).cast(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            bail!("SO_RCVTIMEO failed: {}", io::Error::last_os_error());
        }
        let mut nl = Self {
            sock,
            family_id: 0,
            mlme_mcast: None,
            seq: 1,
        };
        nl.resolve_family()?;
        Ok(nl)
    }

    fn send(&mut self, flags: u16, family: u16, cmd: u8, attrs: &[DefaultNla]) -> Result<u32> {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1).max(1);
        let mut hdr = NetlinkHeader::default();
        hdr.flags = flags;
        hdr.sequence_number = seq;
        let mut req = NetlinkMessage::new(
            hdr,
            NetlinkPayload::InnerMessage(GenlMsg {
                family,
                cmd,
                attrs: emit_nlas(attrs),
            }),
        );
        req.finalize();
        let mut tx = vec![0u8; req.buffer_len()];
        req.serialize(&mut tx);
        self.sock.send(&tx, 0).context("netlink send")?;
        Ok(seq)
    }

    fn recv_until(
        &self,
        deadline: Instant,
        mut on_msg: impl FnMut(NetlinkMessage<GenlMsg>) -> Result<bool>,
    ) -> Result<bool> {
        while Instant::now() < deadline {
            let rx = match self.sock.recv_from_full() {
                Ok((rx, _)) => rx,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let mut off = 0;
            while off < rx.len() {
                let msg = NetlinkMessage::<GenlMsg>::deserialize(&rx[off..])
                    .map_err(|e| anyhow::anyhow!("netlink decode: {e}"))?;
                let step = (msg.header.length as usize).next_multiple_of(NLMSG_ALIGNTO as usize);
                if step == 0 {
                    break;
                }
                off += step;
                if on_msg(msg)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn send_and_ack(&mut self, cmd: u8, attrs: &[DefaultNla]) -> Result<()> {
        let seq = self.send(NLM_F_REQUEST | NLM_F_ACK, self.family_id, cmd, attrs)?;
        let done = self.recv_until(Instant::now() + Duration::from_secs(4), |msg| {
            if msg.header.sequence_number == seq
                && let NetlinkPayload::Error(err) = msg.payload
            {
                return match err.code {
                    None => Ok(true),
                    Some(c) => bail!(
                        "nl80211 error {}: {}",
                        c.get(),
                        io::Error::from_raw_os_error(-c.get())
                    ),
                };
            }
            Ok(false)
        })?;
        if !done {
            bail!("timed out waiting for nl80211 ACK");
        }
        Ok(())
    }

    fn resolve_family(&mut self) -> Result<()> {
        let seq = self.send(
            NLM_F_REQUEST,
            GENL_ID_CTRL,
            CTRL_CMD_GETFAMILY,
            &[DefaultNla::new(
                CTRL_ATTR_FAMILY_NAME,
                b"nl80211\0".to_vec(),
            )],
        )?;
        let (mut fam, mut mlme) = (0u16, None);
        self.recv_until(Instant::now() + Duration::from_secs(2), |msg| {
            if msg.header.sequence_number != seq {
                return Ok(false);
            }
            if let NetlinkPayload::InnerMessage(g) = msg.payload
                && g.family == GENL_ID_CTRL
            {
                for nla in NlasIterator::new(&g.attrs).flatten() {
                    if nla.kind() == CTRL_ATTR_FAMILY_ID {
                        fam = parse_u16(nla.value()).unwrap_or(fam);
                    } else if nla.kind() == CTRL_ATTR_MCAST_GROUPS {
                        for grp in NlasIterator::new(nla.value()).flatten() {
                            let (mut name, mut gid) = (None, None);
                            for f in NlasIterator::new(grp.value()).flatten() {
                                if f.kind() == CTRL_ATTR_MCAST_GRP_NAME {
                                    name = Some(
                                        String::from_utf8_lossy(f.value())
                                            .trim_end_matches('\0')
                                            .to_owned(),
                                    );
                                } else if f.kind() == CTRL_ATTR_MCAST_GRP_ID {
                                    gid = parse_u32(f.value()).ok();
                                }
                            }
                            if name.as_deref() == Some("mlme") {
                                mlme = gid;
                            }
                        }
                    }
                }
                return Ok(fam != 0);
            }
            Ok(false)
        })?;
        if fam == 0 {
            bail!("failed resolving nl80211 generic netlink family ID");
        }
        self.family_id = fam;
        self.mlme_mcast = mlme;
        Ok(())
    }

    fn query_wiphy_concurrency(&mut self) -> Result<BTreeMap<u32, (u32, bool)>> {
        let seq = self.send(
            NLM_F_REQUEST | NLM_F_DUMP,
            self.family_id,
            NL80211_CMD_GET_WIPHY,
            &[nla_flag(NL80211_ATTR_SPLIT_WIPHY_DUMP)],
        )?;
        let mut results: BTreeMap<u32, (u32, bool)> = BTreeMap::new();
        self.recv_until(Instant::now() + Duration::from_secs(3), |msg| {
            if msg.header.sequence_number != seq {
                return Ok(false);
            }
            match msg.payload {
                NetlinkPayload::Done(_) => return Ok(true),
                NetlinkPayload::Error(e) => {
                    if let Some(c) = e.code {
                        bail!("GET_WIPHY error {}", c.get());
                    }
                    return Ok(true);
                }
                NetlinkPayload::InnerMessage(g) if g.family == self.family_id => {
                    let (mut idx, mut comb) = (None, None);
                    for n in NlasIterator::new(&g.attrs).flatten() {
                        if n.kind() == NL80211_ATTR_WIPHY {
                            idx = parse_u32(n.value()).ok();
                        } else if n.kind() == NL80211_ATTR_INTERFACE_COMBINATIONS {
                            comb = Some(n);
                        }
                    }
                    if let Some(idx) = idx {
                        let entry = results.entry(idx).or_insert((1, false));
                        if let Some(c) = comb {
                            let (mm, p2pcl) = parse_wiphy_combinations(c.value());
                            entry.0 = entry.0.max(mm);
                            entry.1 |= p2pcl;
                        }
                    }
                }
                _ => {}
            }
            Ok(false)
        })?;
        Ok(results)
    }

    /// Trigger `NL80211_CMD_CONNECT` with WPA2-PSK CCMP and return the connected BSSID.
    pub(crate) fn connect_wpa2_psk(
        &mut self,
        ifindex: u32,
        ssid: &str,
        bssid: [u8; 6],
        freq_mhz: u32,
        timeout: Duration,
    ) -> Result<[u8; 6]> {
        if let Some(grp) = self.mlme_mcast {
            let _ = self.sock.add_membership(grp);
        }
        self.send_and_ack(
            NL80211_CMD_CONNECT,
            &[
                nla_u32(NL80211_ATTR_IFINDEX, ifindex),
                DefaultNla::new(NL80211_ATTR_SSID, ssid.as_bytes().to_vec()),
                DefaultNla::new(NL80211_ATTR_MAC, bssid.to_vec()),
                nla_u32(NL80211_ATTR_WIPHY_FREQ, freq_mhz),
                nla_u32(NL80211_ATTR_AUTH_TYPE, NL80211_AUTHTYPE_OPEN_SYSTEM),
                nla_u32(NL80211_ATTR_WPA_VERSIONS, NL80211_WPA_VERSION_2),
                nla_u32(NL80211_ATTR_CIPHER_SUITES_PAIRWISE, WLAN_CIPHER_SUITE_CCMP),
                nla_u32(NL80211_ATTR_CIPHER_SUITE_GROUP, WLAN_CIPHER_SUITE_CCMP),
                nla_u32(NL80211_ATTR_AKM_SUITES, WLAN_AKM_SUITE_PSK),
                DefaultNla::new(NL80211_ATTR_IE, RSN_IE_WPA2_CCMP.to_vec()),
                nla_flag(NL80211_ATTR_PRIVACY),
                nla_u16(NL80211_ATTR_CONTROL_PORT_ETHERTYPE, ETH_P_PAE),
                nla_flag(NL80211_ATTR_CONTROL_PORT_NO_ENCRYPT),
            ],
        )
        .context("NL80211_CMD_CONNECT rejected")?;

        let mut connected = None;
        self.recv_until(
            Instant::now() + timeout.min(Duration::from_secs(6)),
            |msg| {
                if let NetlinkPayload::InnerMessage(g) = msg.payload
                    && g.family == self.family_id
                    && g.cmd == NL80211_CMD_CONNECT
                {
                    let (mut status, mut evt_if, mut evt_mac) = (None, None, None);
                    for n in NlasIterator::new(&g.attrs).flatten() {
                        match n.kind() {
                            NL80211_ATTR_STATUS_CODE => status = parse_u16(n.value()).ok(),
                            NL80211_ATTR_IFINDEX => evt_if = parse_u32(n.value()).ok(),
                            NL80211_ATTR_MAC => evt_mac = n.value().try_into().ok(),
                            _ => {}
                        }
                    }
                    if evt_if == Some(ifindex) {
                        match status {
                            Some(0) => {
                                connected = Some(evt_mac.unwrap_or(bssid));
                                return Ok(true);
                            }
                            Some(code) => {
                                bail!("NL80211_CMD_CONNECT failed with 802.11 status_code={code}")
                            }
                            None => {}
                        }
                    }
                }
                Ok(false)
            },
        )?;
        connected.context("timed out waiting for NL80211_CMD_CONNECT result event")
    }

    /// Install pairwise TK (`pairwise=true`) or group GTK (`pairwise=false`) into `mac80211`.
    pub(crate) fn install_ccmp_key(
        &mut self,
        ifindex: u32,
        bssid: [u8; 6],
        key_idx: u8,
        pairwise: bool,
        key_data: &[u8; 16],
        rsc: &[u8; 6],
    ) -> Result<()> {
        let mut attrs = vec![
            nla_u32(NL80211_ATTR_IFINDEX, ifindex),
            nla_u8(NL80211_ATTR_KEY_IDX, key_idx),
            nla_u32(NL80211_ATTR_KEY_CIPHER, WLAN_CIPHER_SUITE_CCMP),
            nla_u32(
                NL80211_ATTR_KEY_TYPE,
                if pairwise {
                    NL80211_KEYTYPE_PAIRWISE
                } else {
                    NL80211_KEYTYPE_GROUP
                },
            ),
            DefaultNla::new(NL80211_ATTR_KEY_DATA, key_data.to_vec()),
            DefaultNla::new(NL80211_ATTR_KEY_SEQ, rsc.to_vec()),
        ];
        if pairwise {
            attrs.push(DefaultNla::new(NL80211_ATTR_MAC, bssid.to_vec()));
        }
        self.send_and_ack(NL80211_CMD_NEW_KEY, &attrs)
            .context("NL80211_CMD_NEW_KEY failed")?;

        if !pairwise {
            let _ = self.send_and_ack(
                NL80211_CMD_SET_KEY,
                &[
                    nla_u32(NL80211_ATTR_IFINDEX, ifindex),
                    nla_u8(NL80211_ATTR_KEY_IDX, key_idx),
                    nla_flag(NL80211_ATTR_KEY_DEFAULT),
                    DefaultNla::new(
                        NL80211_ATTR_KEY_DEFAULT_TYPES | NLA_F_NESTED,
                        emit_nlas(&[nla_flag(NL80211_KEY_DEFAULT_TYPE_MULTICAST)]),
                    ),
                ],
            );
        }
        Ok(())
    }

    /// Best-effort `NL80211_CMD_SET_STATION(AUTHORIZED)`.
    pub(crate) fn authorize_station(&mut self, ifindex: u32, bssid: [u8; 6]) {
        let auth_bit = (1u32 << 1).to_ne_bytes(); // BIT(NL80211_STA_FLAG_AUTHORIZED)
        let mut flags2 = [0u8; 8];
        flags2[..4].copy_from_slice(&auth_bit);
        flags2[4..].copy_from_slice(&auth_bit);
        let _ = self.send_and_ack(
            NL80211_CMD_SET_STATION,
            &[
                nla_u32(NL80211_ATTR_IFINDEX, ifindex),
                DefaultNla::new(NL80211_ATTR_MAC, bssid.to_vec()),
                DefaultNla::new(NL80211_ATTR_STA_FLAGS2, flags2.to_vec()),
            ],
        );
    }

    pub(crate) fn disconnect(&mut self, ifindex: u32) {
        let _ = self.send_and_ack(
            NL80211_CMD_DISCONNECT,
            &[nla_u32(NL80211_ATTR_IFINDEX, ifindex)],
        );
    }
}

fn parse_wiphy_combinations(bytes: &[u8]) -> (u32, bool) {
    let (mut best_managed, mut supports_p2pcl) = (1u32, false);
    for comb in NlasIterator::new(bytes).flatten() {
        let (mut max_total, mut managed, mut p2pcl_sep, mut shared) = (0u32, 0u32, 0u32, 0u32);
        for f in NlasIterator::new(comb.value()).flatten() {
            if f.kind() == NL80211_IFACE_COMB_MAXNUM {
                max_total = parse_u32(f.value()).unwrap_or(max_total);
            } else if f.kind() == NL80211_IFACE_COMB_LIMITS {
                for lim in NlasIterator::new(f.value()).flatten() {
                    let (mut lmax, mut sta, mut p2p) = (0u32, false, false);
                    for lf in NlasIterator::new(lim.value()).flatten() {
                        if lf.kind() == NL80211_IFACE_LIMIT_MAX {
                            lmax = parse_u32(lf.value()).unwrap_or(0);
                        } else if lf.kind() == NL80211_IFACE_LIMIT_TYPES {
                            for t in NlasIterator::new(lf.value()).flatten() {
                                sta |= t.kind() == NL80211_IFTYPE_STATION;
                                p2p |= t.kind() == NL80211_IFTYPE_P2P_CLIENT;
                            }
                        }
                    }
                    if sta && p2p {
                        managed = managed.saturating_add(lmax);
                        shared = shared.saturating_add(lmax);
                    } else if sta {
                        managed = managed.saturating_add(lmax);
                    } else if p2p {
                        p2pcl_sep = p2pcl_sep.saturating_add(lmax);
                    }
                }
            }
        }
        best_managed = best_managed.max(if max_total > 0 {
            managed.min(max_total)
        } else {
            managed
        });
        let eff_total = if max_total == 0 { u32::MAX } else { max_total };
        supports_p2pcl |= eff_total >= 2 && ((managed >= 1 && p2pcl_sep >= 1) || shared >= 2);
    }
    (best_managed, supports_p2pcl)
}

/// Return `true` when `station`'s wiphy cannot run 2 concurrent `managed` interfaces
/// but *can* run 1 `managed` + 1 `P2P-client` (`__p2pcl`) concurrently (e.g., Intel `iwlwifi`).
pub(crate) fn station_needs_p2pcl(station: &str) -> bool {
    let Ok(phy_idx) = std::fs::read_to_string(format!("/sys/class/net/{station}/phy80211/index"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .ok_or(())
    else {
        return false;
    };
    let mut nl = match Nl80211::open() {
        Ok(nl) => nl,
        Err(err) => {
            eprintln!("[hyperclix-p2pd] nl80211 open failed for {station}: {err:#}");
            return false;
        }
    };
    match nl.query_wiphy_concurrency() {
        Ok(map) => map
            .get(&phy_idx)
            .is_some_and(|&(mm, p2pcl)| mm < 2 && p2pcl),
        Err(err) => {
            eprintln!("[hyperclix-p2pd] GET_WIPHY failed for {station}: {err:#}");
            false
        }
    }
}

pub(crate) fn parse_iw_scan_for_ssid(output: &str, target_ssid: &str) -> Option<([u8; 6], u32)> {
    let (mut cur_bssid, mut cur_freq) = (None, 0u32);
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = line.strip_prefix("BSS ") {
            cur_bssid = parse_mac(rest.split('(').next().unwrap_or("").trim());
            cur_freq = 0;
        } else if let Some(rest) = trimmed.strip_prefix("freq:") {
            cur_freq = rest
                .trim()
                .split('.')
                .next()
                .unwrap_or("")
                .parse()
                .unwrap_or(0);
        } else if let Some(rest) = trimmed.strip_prefix("SSID:") {
            let ssid = rest.strip_prefix(' ').unwrap_or(rest);
            if ssid == target_ssid
                && let Some(mac) = cur_bssid
                && cur_freq > 0
            {
                return Some((mac, cur_freq));
            }
        }
    }
    None
}

fn read_station_freq_mhz(iw: &Path, station: &str) -> Option<u32> {
    let out = Command::new(iw)
        .args(["dev", station, "link"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("freq:")?
                .trim()
                .split('.')
                .next()?
                .parse::<u32>()
                .ok()
                .filter(|&f| f > 0)
        })
}

pub(crate) fn iw_scan_find_bssid(
    iw: &Path,
    station: &str,
    iface: &str,
    ssid: &str,
    deadline: Instant,
) -> Result<([u8; 6], u32)> {
    let station_freq = read_station_freq_mhz(iw, station).map(|f| f.to_string());
    let mut fast_freqs: Vec<String> = station_freq.iter().cloned().collect();
    for f in [
        "2412", "2437", "2462", "5180", "5745", "5200", "5220", "5240", "5765", "5785", "5805",
    ] {
        if !fast_freqs.iter().any(|e| e == f) {
            fast_freqs.push(f.to_owned());
        }
    }

    let scan_start = Instant::now();
    let scan_deadline = deadline.min(scan_start + Duration::from_secs(10));
    let (mut attempt, mut did_5g_probe, mut last_err) = (0u32, false, String::new());
    while Instant::now() < scan_deadline {
        attempt += 1;
        let elapsed = scan_start.elapsed();
        let mut cmd = Command::new(iw);
        cmd.args(["dev", iface, "scan"]);
        // Prefer fast wildcard scans on 2412 MHz (~55ms each) — phone P2P GOs answer
        // wildcard probes far more reliably than directed SSID probes during cold startup.
        let (mode, directed) = if elapsed < Duration::from_secs(6) {
            if attempt.is_multiple_of(6) {
                cmd.args(["freq", "2412", "2437", "2462"]);
                ("2.4g+wild", false)
            } else if attempt.is_multiple_of(3) {
                cmd.args(["freq", "2412"]);
                ("2412+ssid", true)
            } else if !did_5g_probe && elapsed >= Duration::from_secs(3) {
                did_5g_probe = true;
                match &station_freq {
                    Some(f) => cmd.args(["freq", f, "5180"]),
                    None => cmd.args(["freq", "5180", "5745"]),
                };
                ("5g+wild", false)
            } else {
                cmd.args(["freq", "2412"]);
                ("2412+wild", false)
            }
        } else if attempt.is_multiple_of(2) {
            cmd.args(["freq", "2412", "2437", "2462"]);
            ("2.4g+wild", false)
        } else {
            cmd.arg("freq").args(&fast_freqs);
            ("common+wild", false)
        };
        if directed {
            cmd.args(["ssid", ssid]);
        }

        let mut backoff = Duration::from_millis(30);
        match cmd.output() {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                if let Some(hit) = parse_iw_scan_for_ssid(&text, ssid) {
                    return Ok(hit);
                }
                let bss = text.lines().filter(|l| l.starts_with("BSS ")).count();
                last_err = format!("iw({mode}) ok but SSID absent (bss={bss})");
            }
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr).trim().to_owned();
                if stderr.contains("(-16)") {
                    backoff = Duration::from_millis(250);
                }
                last_err = format!("iw({mode}) exit {}: {stderr}", o.status);
            }
            Err(e) => last_err = format!("spawn iw failed: {e}"),
        }
        std::thread::sleep(backoff);
    }
    bail!("iw scan failed to find '{ssid}' after {attempt} attempts ({last_err})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iw_scan_output_for_target_ssid() {
        let sample = "\
BSS aa:bb:cc:dd:ee:01(on hcp2p0)
\tfreq: 5745.0
\tSSID: HomeWiFi
BSS ce:cd:61:62:77:cc(on hcp2p0)
\tfreq: 5180.0
\tSSID: DIRECT-ab-Phone
";
        assert_eq!(
            parse_iw_scan_for_ssid(sample, "DIRECT-ab-Phone"),
            Some(([0xce, 0xcd, 0x61, 0x62, 0x77, 0xcc], 5180))
        );
        assert_eq!(parse_iw_scan_for_ssid(sample, "Missing"), None);
    }

    #[test]
    fn parses_iwlwifi_single_managed_plus_p2pcl() {
        let sta_lim = emit_nlas(&[
            nla_u32(NL80211_IFACE_LIMIT_MAX, 1),
            DefaultNla::new(
                NL80211_IFACE_LIMIT_TYPES,
                emit_nlas(&[nla_flag(NL80211_IFTYPE_STATION)]),
            ),
        ]);
        let p2p_lim = emit_nlas(&[
            nla_u32(NL80211_IFACE_LIMIT_MAX, 1),
            DefaultNla::new(
                NL80211_IFACE_LIMIT_TYPES,
                emit_nlas(&[nla_flag(NL80211_IFTYPE_P2P_CLIENT)]),
            ),
        ]);
        let comb = emit_nlas(&[
            nla_u32(NL80211_IFACE_COMB_MAXNUM, 3),
            DefaultNla::new(
                NL80211_IFACE_COMB_LIMITS,
                emit_nlas(&[DefaultNla::new(1, sta_lim), DefaultNla::new(2, p2p_lim)]),
            ),
        ]);
        assert_eq!(
            parse_wiphy_combinations(&emit_nlas(&[DefaultNla::new(1, comb)])),
            (1, true)
        );
    }
}
