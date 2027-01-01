//! Pure-Rust Generic Netlink (`nl80211`) helpers for concurrent `__p2pcl` connections.
//!
//! Enables zero-disconnect concurrent Wi-Fi Direct on single-managed / multi-channel drivers
//! such as Intel `iwlwifi` (`#{ managed } <= 1, #{ P2P-client, P2P-GO } <= 1, #channels <= 2`),
//! bypassing `wpa_supplicant`'s forced switch of `__p2pcl` back to `managed` (`-EBUSY`).
use crate::net::parse_mac;
use anyhow::{Context, Result, bail};
use std::{
    collections::BTreeMap,
    io,
    mem::size_of,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

const GENL_ID_CTRL: u16 = 0x10;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
const CTRL_ATTR_MCAST_GROUPS: u16 = 7;
const CTRL_ATTR_MCAST_GRP_NAME: u16 = 1;
const CTRL_ATTR_MCAST_GRP_ID: u16 = 2;

const NLM_F_REQUEST: u16 = 0x01;
const NLM_F_ACK: u16 = 0x04;
const NLM_F_DUMP: u16 = 0x300;
const NLMSG_ERROR: u16 = 0x02;
const NLMSG_DONE: u16 = 0x03;
const NLA_F_NESTED: u16 = 1 << 15;

const SOL_NETLINK: libc::c_int = 270;
const NETLINK_ADD_MEMBERSHIP: libc::c_int = 1;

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
    0x30, 20, // EID=RSN, len=20
    0x01, 0x00, // version=1
    0x00, 0x0f, 0xac, 0x04, // group cipher: CCMP-128
    0x01, 0x00, // pairwise count=1
    0x00, 0x0f, 0xac, 0x04, // pairwise cipher: CCMP-128
    0x01, 0x00, // AKM count=1
    0x00, 0x0f, 0xac, 0x02, // AKM: PSK
    0x00, 0x00, // RSN capabilities
];

#[derive(Default)]
struct NlBuf(Vec<u8>);

impl NlBuf {
    fn new_genl(msg_type: u16, flags: u16, seq: u32, cmd: u8) -> Self {
        let mut b = Self(Vec::with_capacity(256));
        b.0.extend_from_slice(&0u32.to_ne_bytes()); // nlmsg_len placeholder
        b.0.extend_from_slice(&msg_type.to_ne_bytes());
        b.0.extend_from_slice(&flags.to_ne_bytes());
        b.0.extend_from_slice(&seq.to_ne_bytes());
        b.0.extend_from_slice(&0u32.to_ne_bytes()); // pid
        b.0.push(cmd);
        b.0.push(0); // version
        b.0.extend_from_slice(&0u16.to_ne_bytes()); // reserved
        b
    }

    fn finish(&mut self) -> &[u8] {
        let len = self.0.len() as u32;
        self.0[0..4].copy_from_slice(&len.to_ne_bytes());
        &self.0
    }

    fn align4(&mut self) {
        while !self.0.len().is_multiple_of(4) {
            self.0.push(0);
        }
    }

    fn put_attr(&mut self, attr_type: u16, data: &[u8]) {
        let len = (4 + data.len()) as u16;
        self.0.extend_from_slice(&len.to_ne_bytes());
        self.0.extend_from_slice(&attr_type.to_ne_bytes());
        self.0.extend_from_slice(data);
        self.align4();
    }

    fn put_flag(&mut self, attr_type: u16) {
        self.put_attr(attr_type, &[]);
    }

    fn put_u8(&mut self, attr_type: u16, v: u8) {
        self.put_attr(attr_type, &[v]);
    }

    fn put_u16(&mut self, attr_type: u16, v: u16) {
        self.put_attr(attr_type, &v.to_ne_bytes());
    }

    fn put_u32(&mut self, attr_type: u16, v: u32) {
        self.put_attr(attr_type, &v.to_ne_bytes());
    }

    fn start_nest(&mut self, attr_type: u16) -> usize {
        let pos = self.0.len();
        self.0.extend_from_slice(&0u16.to_ne_bytes());
        self.0
            .extend_from_slice(&(attr_type | NLA_F_NESTED).to_ne_bytes());
        pos
    }

    fn end_nest(&mut self, pos: usize) {
        let len = (self.0.len() - pos) as u16;
        self.0[pos..pos + 2].copy_from_slice(&len.to_ne_bytes());
    }
}

fn iter_attrs(buf: &[u8]) -> Vec<(u16, &[u8])> {
    let mut out = Vec::new();
    let mut off = 0;
    while off + 4 <= buf.len() {
        let len = u16::from_ne_bytes([buf[off], buf[off + 1]]) as usize;
        let typ = u16::from_ne_bytes([buf[off + 2], buf[off + 3]]) & 0x3fff;
        if len < 4 || off + len > buf.len() {
            break;
        }
        out.push((typ, &buf[off + 4..off + len]));
        off += (len + 3) & !3;
    }
    out
}

pub(crate) struct Nl80211 {
    fd: OwnedFd,
    family_id: u16,
    mlme_mcast: Option<u32>,
    seq: u32,
}

impl Nl80211 {
    pub(crate) fn open() -> Result<Self> {
        let raw_fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                libc::NETLINK_GENERIC,
            )
        };
        if raw_fd < 0 {
            bail!("socket(AF_NETLINK) failed: {}", io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as u16;
        let rc = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_nl).cast(),
                size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            bail!("bind(AF_NETLINK) failed: {}", io::Error::last_os_error());
        }
        let mut nl = Self {
            fd,
            family_id: 0,
            mlme_mcast: None,
            seq: 1,
        };
        nl.set_recv_timeout(Duration::from_millis(500))?;
        nl.resolve_family()?;
        Ok(nl)
    }

    fn set_recv_timeout(&self, timeout: Duration) -> Result<()> {
        let tv = libc::timeval {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_usec: timeout.subsec_micros() as libc::suseconds_t,
        };
        let rc = unsafe {
            libc::setsockopt(
                self.fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&tv as *const libc::timeval).cast(),
                size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            bail!("SO_RCVTIMEO failed: {}", io::Error::last_os_error());
        }
        Ok(())
    }

    fn add_membership(&self, group_id: u32) -> Result<()> {
        let rc = unsafe {
            libc::setsockopt(
                self.fd.as_raw_fd(),
                SOL_NETLINK,
                NETLINK_ADD_MEMBERSHIP,
                (&group_id as *const u32).cast(),
                size_of::<u32>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            bail!(
                "NETLINK_ADD_MEMBERSHIP({group_id}) failed: {}",
                io::Error::last_os_error()
            );
        }
        Ok(())
    }

    fn next_seq(&mut self) -> u32 {
        let s = self.seq;
        self.seq = self.seq.wrapping_add(1).max(1);
        s
    }

    fn send_raw(&self, msg: &[u8]) -> Result<()> {
        let n = unsafe { libc::send(self.fd.as_raw_fd(), msg.as_ptr().cast(), msg.len(), 0) };
        if n < 0 || n as usize != msg.len() {
            bail!("netlink send failed: {}", io::Error::last_os_error());
        }
        Ok(())
    }

    fn recv_one(&self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let n = unsafe { libc::recv(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Ok(None);
            }
            return Err(err);
        }
        Ok(Some(n as usize))
    }

    fn send_and_ack(&mut self, msg: &mut NlBuf, expected_seq: u32) -> Result<()> {
        self.send_raw(msg.finish())?;
        let mut buf = vec![0u8; 8192];
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            let Some(n) = self.recv_one(&mut buf)? else {
                continue;
            };
            let mut off = 0;
            while off + 16 <= n {
                let len = u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
                let typ = u16::from_ne_bytes(buf[off + 4..off + 6].try_into().unwrap());
                let seq = u32::from_ne_bytes(buf[off + 8..off + 12].try_into().unwrap());
                if len < 16 || off + len > n {
                    break;
                }
                if typ == NLMSG_ERROR && seq == expected_seq && len >= 20 {
                    let err_code = i32::from_ne_bytes(buf[off + 16..off + 20].try_into().unwrap());
                    if err_code == 0 {
                        return Ok(());
                    }
                    bail!(
                        "nl80211 error {}: {}",
                        err_code,
                        io::Error::from_raw_os_error(-err_code)
                    );
                }
                off += (len + 3) & !3;
            }
        }
        bail!("timed out waiting for nl80211 ACK")
    }

    fn resolve_family(&mut self) -> Result<()> {
        let seq = self.next_seq();
        let mut m = NlBuf::new_genl(GENL_ID_CTRL, NLM_F_REQUEST, seq, CTRL_CMD_GETFAMILY);
        m.put_attr(CTRL_ATTR_FAMILY_NAME, b"nl80211\0");
        self.send_raw(m.finish())?;

        let mut buf = vec![0u8; 16384];
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let Some(n) = self.recv_one(&mut buf)? else {
                continue;
            };
            let mut off = 0;
            while off + 20 <= n {
                let len = u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
                let typ = u16::from_ne_bytes(buf[off + 4..off + 6].try_into().unwrap());
                if len < 20 || off + len > n {
                    break;
                }
                if typ == GENL_ID_CTRL {
                    for (attr, data) in iter_attrs(&buf[off + 20..off + len]) {
                        if attr == CTRL_ATTR_FAMILY_ID && data.len() == 2 {
                            self.family_id = u16::from_ne_bytes([data[0], data[1]]);
                        } else if attr == CTRL_ATTR_MCAST_GROUPS {
                            for (_, grp) in iter_attrs(data) {
                                let mut gname = None;
                                let mut gid = None;
                                for (ga, gd) in iter_attrs(grp) {
                                    if ga == CTRL_ATTR_MCAST_GRP_NAME {
                                        gname = Some(
                                            String::from_utf8_lossy(gd.trim_ascii_end())
                                                .trim_end_matches('\0')
                                                .to_owned(),
                                        );
                                    } else if ga == CTRL_ATTR_MCAST_GRP_ID && gd.len() == 4 {
                                        gid = Some(u32::from_ne_bytes(gd.try_into().unwrap()));
                                    }
                                }
                                if gname.as_deref() == Some("mlme") {
                                    self.mlme_mcast = gid;
                                }
                            }
                        }
                    }
                }
                off += (len + 3) & !3;
            }
            if self.family_id != 0 {
                return Ok(());
            }
        }
        bail!("failed resolving nl80211 generic netlink family ID")
    }

    fn query_wiphy_concurrency(&mut self) -> Result<BTreeMap<u32, (u32, bool)>> {
        let seq = self.next_seq();
        let mut m = NlBuf::new_genl(
            self.family_id,
            NLM_F_REQUEST | NLM_F_DUMP,
            seq,
            NL80211_CMD_GET_WIPHY,
        );
        m.put_flag(NL80211_ATTR_SPLIT_WIPHY_DUMP);
        self.send_raw(m.finish())?;

        let mut results: BTreeMap<u32, (u32, bool)> = BTreeMap::new();
        let mut buf = vec![0u8; 65536];
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let Some(n) = self.recv_one(&mut buf)? else {
                continue;
            };
            let mut off = 0;
            let mut done = false;
            while off + 16 <= n {
                let len = u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
                let typ = u16::from_ne_bytes(buf[off + 4..off + 6].try_into().unwrap());
                let msg_seq = u32::from_ne_bytes(buf[off + 8..off + 12].try_into().unwrap());
                if len < 16 || off + len > n {
                    break;
                }
                if typ == NLMSG_DONE && msg_seq == seq {
                    done = true;
                    break;
                }
                if typ == NLMSG_ERROR && msg_seq == seq && len >= 20 {
                    let err_code = i32::from_ne_bytes(buf[off + 16..off + 20].try_into().unwrap());
                    if err_code != 0 {
                        bail!("GET_WIPHY error {err_code}");
                    }
                    done = true;
                    break;
                }
                if typ == self.family_id && msg_seq == seq && len >= 20 {
                    let mut wiphy_idx = None;
                    let mut comb_data = None;
                    for (attr, data) in iter_attrs(&buf[off + 20..off + len]) {
                        if attr == NL80211_ATTR_WIPHY && data.len() == 4 {
                            wiphy_idx = Some(u32::from_ne_bytes(data.try_into().unwrap()));
                        } else if attr == NL80211_ATTR_INTERFACE_COMBINATIONS {
                            comb_data = Some(data);
                        }
                    }
                    if let Some(idx) = wiphy_idx {
                        let entry = results.entry(idx).or_insert((1, false));
                        if let Some(comb) = comb_data {
                            let (mm, p2pcl) = parse_wiphy_combinations(comb);
                            entry.0 = entry.0.max(mm);
                            entry.1 |= p2pcl;
                        }
                    }
                }
                off += (len + 3) & !3;
            }
            if done {
                break;
            }
        }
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
            let _ = self.add_membership(grp);
        }
        let seq = self.next_seq();
        let mut m = NlBuf::new_genl(
            self.family_id,
            NLM_F_REQUEST | NLM_F_ACK,
            seq,
            NL80211_CMD_CONNECT,
        );
        m.put_u32(NL80211_ATTR_IFINDEX, ifindex);
        m.put_attr(NL80211_ATTR_SSID, ssid.as_bytes());
        m.put_attr(NL80211_ATTR_MAC, &bssid);
        m.put_u32(NL80211_ATTR_WIPHY_FREQ, freq_mhz);
        m.put_u32(NL80211_ATTR_AUTH_TYPE, NL80211_AUTHTYPE_OPEN_SYSTEM);
        m.put_u32(NL80211_ATTR_WPA_VERSIONS, NL80211_WPA_VERSION_2);
        m.put_u32(NL80211_ATTR_CIPHER_SUITES_PAIRWISE, WLAN_CIPHER_SUITE_CCMP);
        m.put_u32(NL80211_ATTR_CIPHER_SUITE_GROUP, WLAN_CIPHER_SUITE_CCMP);
        m.put_u32(NL80211_ATTR_AKM_SUITES, WLAN_AKM_SUITE_PSK);
        m.put_attr(NL80211_ATTR_IE, &RSN_IE_WPA2_CCMP);
        m.put_flag(NL80211_ATTR_PRIVACY);
        m.put_u16(NL80211_ATTR_CONTROL_PORT_ETHERTYPE, ETH_P_PAE);
        m.put_flag(NL80211_ATTR_CONTROL_PORT_NO_ENCRYPT);

        self.send_and_ack(&mut m, seq)
            .context("NL80211_CMD_CONNECT rejected")?;

        let mut buf = vec![0u8; 8192];
        let deadline = Instant::now() + timeout.min(Duration::from_secs(6));
        while Instant::now() < deadline {
            let Some(n) = self.recv_one(&mut buf)? else {
                continue;
            };
            let mut off = 0;
            while off + 20 <= n {
                let len = u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
                let typ = u16::from_ne_bytes(buf[off + 4..off + 6].try_into().unwrap());
                let cmd = buf[off + 16];
                if len < 20 || off + len > n {
                    break;
                }
                if typ == self.family_id && cmd == NL80211_CMD_CONNECT {
                    let mut status_code = None;
                    let mut evt_ifindex = None;
                    let mut evt_mac = None;
                    for (attr, data) in iter_attrs(&buf[off + 20..off + len]) {
                        if attr == NL80211_ATTR_STATUS_CODE && data.len() == 2 {
                            status_code = Some(u16::from_ne_bytes([data[0], data[1]]));
                        } else if attr == NL80211_ATTR_IFINDEX && data.len() == 4 {
                            evt_ifindex = Some(u32::from_ne_bytes(data.try_into().unwrap()));
                        } else if attr == NL80211_ATTR_MAC && data.len() == 6 {
                            evt_mac = Some(data.try_into().unwrap());
                        }
                    }
                    if evt_ifindex == Some(ifindex) {
                        match status_code {
                            Some(0) => return Ok(evt_mac.unwrap_or(bssid)),
                            Some(code) => {
                                bail!("NL80211_CMD_CONNECT failed with 802.11 status_code={code}")
                            }
                            None => {}
                        }
                    }
                }
                off += (len + 3) & !3;
            }
        }
        bail!("timed out waiting for NL80211_CMD_CONNECT result event")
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
        let seq = self.next_seq();
        let mut m = NlBuf::new_genl(
            self.family_id,
            NLM_F_REQUEST | NLM_F_ACK,
            seq,
            NL80211_CMD_NEW_KEY,
        );
        m.put_u32(NL80211_ATTR_IFINDEX, ifindex);
        if pairwise {
            m.put_attr(NL80211_ATTR_MAC, &bssid);
        }
        m.put_u8(NL80211_ATTR_KEY_IDX, key_idx);
        m.put_u32(NL80211_ATTR_KEY_CIPHER, WLAN_CIPHER_SUITE_CCMP);
        m.put_u32(
            NL80211_ATTR_KEY_TYPE,
            if pairwise {
                NL80211_KEYTYPE_PAIRWISE
            } else {
                NL80211_KEYTYPE_GROUP
            },
        );
        m.put_attr(NL80211_ATTR_KEY_DATA, key_data);
        m.put_attr(NL80211_ATTR_KEY_SEQ, rsc);
        self.send_and_ack(&mut m, seq)
            .context("NL80211_CMD_NEW_KEY failed")?;

        if !pairwise {
            let sseq = self.next_seq();
            let mut sm = NlBuf::new_genl(
                self.family_id,
                NLM_F_REQUEST | NLM_F_ACK,
                sseq,
                NL80211_CMD_SET_KEY,
            );
            sm.put_u32(NL80211_ATTR_IFINDEX, ifindex);
            sm.put_u8(NL80211_ATTR_KEY_IDX, key_idx);
            sm.put_flag(NL80211_ATTR_KEY_DEFAULT);
            let nest = sm.start_nest(NL80211_ATTR_KEY_DEFAULT_TYPES);
            sm.put_flag(NL80211_KEY_DEFAULT_TYPE_MULTICAST);
            sm.end_nest(nest);
            let _ = self.send_and_ack(&mut sm, sseq);
        }
        Ok(())
    }

    /// Best-effort `NL80211_CMD_SET_STATION(AUTHORIZED)`.
    pub(crate) fn authorize_station(&mut self, ifindex: u32, bssid: [u8; 6]) {
        let seq = self.next_seq();
        let mut m = NlBuf::new_genl(
            self.family_id,
            NLM_F_REQUEST | NLM_F_ACK,
            seq,
            NL80211_CMD_SET_STATION,
        );
        m.put_u32(NL80211_ATTR_IFINDEX, ifindex);
        m.put_attr(NL80211_ATTR_MAC, &bssid);
        let mut flags2 = [0u8; 8];
        let auth_bit = 1u32 << 1; // BIT(NL80211_STA_FLAG_AUTHORIZED)
        flags2[0..4].copy_from_slice(&auth_bit.to_ne_bytes());
        flags2[4..8].copy_from_slice(&auth_bit.to_ne_bytes());
        m.put_attr(NL80211_ATTR_STA_FLAGS2, &flags2);
        let _ = self.send_and_ack(&mut m, seq);
    }

    pub(crate) fn disconnect(&mut self, ifindex: u32) {
        let seq = self.next_seq();
        let mut m = NlBuf::new_genl(
            self.family_id,
            NLM_F_REQUEST | NLM_F_ACK,
            seq,
            NL80211_CMD_DISCONNECT,
        );
        m.put_u32(NL80211_ATTR_IFINDEX, ifindex);
        let _ = self.send_and_ack(&mut m, seq);
    }
}

fn parse_wiphy_combinations(bytes: &[u8]) -> (u32, bool) {
    let mut best_managed = 1u32;
    let mut supports_p2pcl = false;
    for (_, comb) in iter_attrs(bytes) {
        let mut max_total = 0u32;
        let mut managed_max = 0u32;
        let mut p2pcl_separate_max = 0u32;
        let mut managed_and_p2pcl_shared_max = 0u32;
        for (field, fdata) in iter_attrs(comb) {
            if field == NL80211_IFACE_COMB_MAXNUM && fdata.len() == 4 {
                max_total = u32::from_ne_bytes(fdata.try_into().unwrap());
            } else if field == NL80211_IFACE_COMB_LIMITS {
                for (_, limit) in iter_attrs(fdata) {
                    let mut lmax = 0u32;
                    let mut has_sta = false;
                    let mut has_p2pcl = false;
                    for (lf, ldata) in iter_attrs(limit) {
                        if lf == NL80211_IFACE_LIMIT_MAX && ldata.len() == 4 {
                            lmax = u32::from_ne_bytes(ldata.try_into().unwrap());
                        } else if lf == NL80211_IFACE_LIMIT_TYPES {
                            for (t, _) in iter_attrs(ldata) {
                                if t == NL80211_IFTYPE_STATION {
                                    has_sta = true;
                                } else if t == NL80211_IFTYPE_P2P_CLIENT {
                                    has_p2pcl = true;
                                }
                            }
                        }
                    }
                    if has_sta && has_p2pcl {
                        managed_and_p2pcl_shared_max =
                            managed_and_p2pcl_shared_max.saturating_add(lmax);
                        managed_max = managed_max.saturating_add(lmax);
                    } else if has_sta {
                        managed_max = managed_max.saturating_add(lmax);
                    } else if has_p2pcl {
                        p2pcl_separate_max = p2pcl_separate_max.saturating_add(lmax);
                    }
                }
            }
        }
        let eff_managed = if max_total > 0 {
            managed_max.min(max_total)
        } else {
            managed_max
        };
        best_managed = best_managed.max(eff_managed);
        let eff_total = if max_total == 0 { u32::MAX } else { max_total };
        if eff_total >= 2
            && ((managed_max >= 1 && p2pcl_separate_max >= 1) || managed_and_p2pcl_shared_max >= 2)
        {
            supports_p2pcl = true;
        }
    }
    (best_managed, supports_p2pcl)
}

/// Return `true` when `station`'s wiphy cannot run 2 concurrent `managed` interfaces
/// but *can* run 1 `managed` + 1 `P2P-client` (`__p2pcl`) concurrently (e.g., Intel `iwlwifi`).
pub(crate) fn station_needs_p2pcl(station: &str) -> bool {
    let Ok(phy_raw) = std::fs::read_to_string(format!("/sys/class/net/{station}/phy80211/index"))
    else {
        return false;
    };
    let Ok(phy_idx) = phy_raw.trim().parse::<u32>() else {
        return false;
    };
    let mut nl = match Nl80211::open() {
        Ok(nl) => nl,
        Err(err) => {
            eprintln!("[hyperclix-p2pd] nl80211 open failed for {station}: {err:#}");
            return false;
        }
    };
    let map = match nl.query_wiphy_concurrency() {
        Ok(map) => map,
        Err(err) => {
            eprintln!("[hyperclix-p2pd] GET_WIPHY failed for {station}: {err:#}");
            return false;
        }
    };
    let Some(&(max_managed, p2pcl)) = map.get(&phy_idx) else {
        eprintln!("[hyperclix-p2pd] phy{phy_idx} missing from GET_WIPHY map ({map:?})");
        return false;
    };
    max_managed < 2 && p2pcl
}

pub(crate) fn parse_iw_scan_for_ssid(output: &str, target_ssid: &str) -> Option<([u8; 6], u32)> {
    let mut cur_bssid: Option<[u8; 6]> = None;
    let mut cur_freq: u32 = 0;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = line.strip_prefix("BSS ") {
            let mac_part = rest.split('(').next().unwrap_or("").trim();
            cur_bssid = parse_mac(mac_part);
            cur_freq = 0;
        } else if let Some(rest) = trimmed.strip_prefix("freq:") {
            let num = rest.trim().split('.').next().unwrap_or("");
            cur_freq = num.parse::<u32>().unwrap_or(0);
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
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("freq:") {
            let num = rest.trim().split('.').next().unwrap_or("");
            if let Ok(freq) = num.parse::<u32>()
                && freq > 0
            {
                return Some(freq);
            }
        }
    }
    None
}

pub(crate) fn iw_scan_find_bssid(
    iw: &Path,
    station: &str,
    iface: &str,
    ssid: &str,
    deadline: Instant,
) -> Result<([u8; 6], u32)> {
    let station_freq = read_station_freq_mhz(iw, station);
    let station_freq_str = station_freq.map(|f| f.to_string());
    let mut fast_freqs: Vec<String> = Vec::new();
    if let Some(f) = &station_freq_str {
        fast_freqs.push(f.clone());
    }
    for f in [
        "2412", "2437", "2462", "5180", "5745", "5200", "5220", "5240", "5765", "5785", "5805",
    ] {
        if !fast_freqs.iter().any(|existing| existing == f) {
            fast_freqs.push(f.to_owned());
        }
    }

    let scan_start = Instant::now();
    let scan_deadline = deadline.min(scan_start + Duration::from_secs(10));
    let mut attempt = 0u32;
    let mut last_err = String::new();
    let mut did_5g_probe = false;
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
                ("2.4g+wild".to_owned(), false)
            } else if attempt.is_multiple_of(3) {
                cmd.args(["freq", "2412"]);
                ("2412+ssid".to_owned(), true)
            } else if !did_5g_probe && elapsed >= Duration::from_secs(3) {
                did_5g_probe = true;
                if let Some(f) = &station_freq_str {
                    cmd.args(["freq", f, "5180"]);
                    (format!("5g({f},5180)+wild"), false)
                } else {
                    cmd.args(["freq", "5180", "5745"]);
                    ("5g(5180,5745)+wild".to_owned(), false)
                }
            } else {
                cmd.args(["freq", "2412"]);
                ("2412+wild".to_owned(), false)
            }
        } else if attempt.is_multiple_of(2) {
            cmd.args(["freq", "2412", "2437", "2462"]);
            ("2.4g+wild".to_owned(), false)
        } else {
            cmd.arg("freq");
            cmd.args(&fast_freqs);
            ("common+wild".to_owned(), false)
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
                let bss_count = text.lines().filter(|l| l.starts_with("BSS ")).count();
                last_err = format!("iw({mode}) ok but SSID absent (bss={bss_count})");
            }
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr).trim().to_owned();
                if stderr.contains("(-16)") {
                    backoff = Duration::from_millis(250);
                }
                last_err = format!("iw({mode}) exit {}: {stderr}", o.status);
            }
            Err(e) => {
                last_err = format!("spawn iw failed: {e}");
            }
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
        let mut sta_types = NlBuf(Vec::new());
        sta_types.put_flag(NL80211_IFTYPE_STATION);
        let mut sta_limit = NlBuf(Vec::new());
        sta_limit.put_u32(NL80211_IFACE_LIMIT_MAX, 1);
        sta_limit.put_attr(NL80211_IFACE_LIMIT_TYPES, &sta_types.0);

        let mut p2p_types = NlBuf(Vec::new());
        p2p_types.put_flag(NL80211_IFTYPE_P2P_CLIENT);
        let mut p2p_limit = NlBuf(Vec::new());
        p2p_limit.put_u32(NL80211_IFACE_LIMIT_MAX, 1);
        p2p_limit.put_attr(NL80211_IFACE_LIMIT_TYPES, &p2p_types.0);

        let mut limits = NlBuf(Vec::new());
        let p1 = limits.start_nest(1);
        limits.0.extend_from_slice(&sta_limit.0);
        limits.end_nest(p1);
        let p2 = limits.start_nest(2);
        limits.0.extend_from_slice(&p2p_limit.0);
        limits.end_nest(p2);

        let mut comb = NlBuf(Vec::new());
        let pc = comb.start_nest(1);
        comb.put_u32(NL80211_IFACE_COMB_MAXNUM, 3);
        comb.put_attr(NL80211_IFACE_COMB_LIMITS, &limits.0);
        comb.end_nest(pc);

        assert_eq!(parse_wiphy_combinations(&comb.0), (1, true));
    }
}
