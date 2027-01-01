//! Linux `nl80211` Generic Netlink query for `NL80211_ATTR_INTERFACE_COMBINATIONS`.
use super::WifiConcurrencyInfo;
use netlink_packet_core::{
    DecodeError, DefaultNla, Emitable, NLM_F_DUMP, NLM_F_REQUEST, NLMSG_ALIGNTO,
    NetlinkDeserializable, NetlinkHeader, NetlinkMessage, NetlinkPayload, NetlinkSerializable,
    NlasIterator, parse_u16, parse_u32,
};
use netlink_sys::{Socket, SocketAddr, protocols::NETLINK_GENERIC};
use std::{io, path::Path};

const GENL_ID_CTRL: u16 = 16;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
const NL80211_CMD_GET_WIPHY: u8 = 1;
const NL80211_ATTR_WIPHY: u16 = 1;
const NL80211_ATTR_WIPHY_BANDS: u16 = 22;
const NL80211_ATTR_INTERFACE_COMBINATIONS: u16 = 120;
const NL80211_ATTR_SPLIT_WIPHY_DUMP: u16 = 174;
const NL80211_BAND_ATTR_FREQS: u16 = 1;
const NL80211_FREQUENCY_ATTR_FREQ: u16 = 1;
const NL80211_FREQUENCY_ATTR_DISABLED: u16 = 2;
const NL80211_FREQUENCY_ATTR_NO_IR: u16 = 3;
const NL80211_IFTYPE_STATION: u16 = 2;
const NL80211_IFTYPE_P2P_CLIENT: u16 = 8;
const NL80211_IFACE_LIMIT_MAX: u16 = 1;
const NL80211_IFACE_LIMIT_TYPES: u16 = 2;
const NL80211_IFACE_COMB_LIMITS: u16 = 1;
const NL80211_IFACE_COMB_MAXNUM: u16 = 2;
const NL80211_IFACE_COMB_NUM_CHANNELS: u16 = 4;

const NON_DFS_5GHZ_P2P_FREQS: [u32; 8] = [5180, 5200, 5220, 5240, 5745, 5765, 5785, 5805];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct WiphyConcurrency {
    max_managed: u32,
    supports_p2pcl: bool,
    max_channels: u32,
}

impl WiphyConcurrency {
    const ONE: Self = Self {
        max_managed: 1,
        supports_p2pcl: false,
        max_channels: 1,
    };
}

#[derive(Clone, Copy, Debug, Default)]
struct WiphyReport {
    concurrency: Option<WiphyConcurrency>,
    five_ghz_enabled: u32,
    five_ghz_no_ir: u32,
}

impl WiphyReport {
    fn is_five_ghz_restricted(self) -> bool {
        self.five_ghz_enabled > 0 && self.five_ghz_no_ir == self.five_ghz_enabled
    }
}

/// Reject ephemeral group devices and addresses before persisting user selections.
pub fn validate_station(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id.contains('/')
        || id.chars().any(char::is_control)
        || id.parse::<std::net::IpAddr>().is_ok()
        || id.starts_with("p2p-dev-")
        || id.starts_with("hcp2p")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid or temporary adapter ID",
        ));
    }
    Ok(())
}

pub(crate) fn is_station(id: &str) -> bool {
    Path::new("/sys/class/net")
        .join(id)
        .join("phy80211")
        .exists()
}

pub(super) fn probe_wifi_concurrency(adapter_id: &str) -> io::Result<WifiConcurrencyInfo> {
    validate_station(adapter_id)?;
    let index = Path::new("/sys/class/net")
        .join(adapter_id)
        .join("phy80211/index");
    let phy = std::fs::read_to_string(index)?
        .trim()
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let report = query_wiphy(phy)?;
    let best = report
        .concurrency
        .unwrap_or(WiphyConcurrency::ONE)
        .max(WiphyConcurrency::ONE);
    let max_m = best.max_managed;
    let max_c = best.max_channels.max(1);
    let five_ghz_no_ir = report.is_five_ghz_restricted();
    let ok = max_m >= 2 || best.supports_p2pcl;
    let detail = if max_m >= 2 {
        format!(
            "{adapter_id} · Supports {max_m} concurrent managed interfaces ({max_c} ch, P2P supported)"
        )
    } else if best.supports_p2pcl && five_ghz_no_ir {
        format!(
            "{adapter_id} · Supports 1 managed + 1 P2P-client (__p2pcl) (5 GHz NO_IR: auto 2.4 GHz P2P; use OTHER_PC (21) for full Wi-Fi 6 LAN speed)"
        )
    } else if best.supports_p2pcl {
        format!(
            "{adapter_id} · Supports 1 managed + 1 P2P-client (__p2pcl) ({max_c} ch, P2P supported)"
        )
    } else {
        format!(
            "{adapter_id} · Hardware supports {max_m} managed interface(s); concurrent P2P unavailable"
        )
    };
    Ok(WifiConcurrencyInfo {
        max_managed_concurrent: max_m,
        max_channels: max_c,
        supports_concurrent_p2p: ok,
        five_ghz_no_ir,
        detail,
    })
}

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
        buf[..4].copy_from_slice(&[self.cmd, 1, 0, 0]);
        buf[4..].copy_from_slice(&self.attrs);
    }
}

impl NetlinkDeserializable for GenlMsg {
    type Error = DecodeError;
    fn deserialize(h: &NetlinkHeader, p: &[u8]) -> Result<Self, DecodeError> {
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

fn genl_call(
    sock: &Socket,
    flags: u16,
    seq: u32,
    family: u16,
    cmd: u8,
    attrs: &[DefaultNla],
    mut on_msg: impl FnMut(&GenlMsg) -> bool,
) -> io::Result<()> {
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
    sock.send(&tx, 0)?;
    for _ in 0..256 {
        let (rx, _) = sock.recv_from_full()?;
        let mut off = 0;
        while off < rx.len() {
            let msg = NetlinkMessage::<GenlMsg>::deserialize(&rx[off..])
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let step = (msg.header.length as usize).next_multiple_of(NLMSG_ALIGNTO as usize);
            if step == 0 {
                break;
            }
            off += step;
            match msg.payload {
                NetlinkPayload::Done(_) => return Ok(()),
                NetlinkPayload::Error(e) => {
                    return e
                        .code
                        .map_or(Ok(()), |c| Err(io::Error::from_raw_os_error(-c.get())));
                }
                NetlinkPayload::InnerMessage(ref g) if on_msg(g) => return Ok(()),
                _ => {}
            }
        }
        if flags & NLM_F_DUMP == 0 {
            break;
        }
    }
    Ok(())
}

fn query_wiphy(phy: u32) -> io::Result<WiphyReport> {
    let mut sock = Socket::new(NETLINK_GENERIC)?;
    sock.bind_auto()?;
    sock.connect(&SocketAddr::new(0, 0))?;
    let mut fam = None;
    genl_call(
        &sock,
        NLM_F_REQUEST,
        1,
        GENL_ID_CTRL,
        CTRL_CMD_GETFAMILY,
        &[DefaultNla::new(
            CTRL_ATTR_FAMILY_NAME,
            b"nl80211\0".to_vec(),
        )],
        |g| {
            fam = NlasIterator::new(&g.attrs)
                .flatten()
                .find(|n| n.kind() == CTRL_ATTR_FAMILY_ID)
                .and_then(|n| parse_u16(n.value()).ok());
            fam.is_some()
        },
    )?;
    let fam = fam.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "nl80211 not found"))?;
    let mut selected: Option<WiphyReport> = None;
    genl_call(
        &sock,
        NLM_F_REQUEST | NLM_F_DUMP,
        2,
        fam,
        NL80211_CMD_GET_WIPHY,
        &[
            DefaultNla::new(NL80211_ATTR_WIPHY, phy.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_ATTR_SPLIT_WIPHY_DUMP, Vec::new()),
        ],
        |g| {
            if g.family != fam {
                return false;
            }
            let (mut idx, mut comb, mut bands) = (None, None, None);
            for n in NlasIterator::new(&g.attrs).flatten() {
                match n.kind() {
                    NL80211_ATTR_WIPHY => idx = parse_u32(n.value()).ok(),
                    NL80211_ATTR_INTERFACE_COMBINATIONS => comb = Some(n),
                    NL80211_ATTR_WIPHY_BANDS => bands = Some(n),
                    _ => {}
                }
            }
            if idx == Some(phy) {
                let entry = selected.get_or_insert_with(WiphyReport::default);
                if let Some(c) = comb {
                    let parsed = parse_combinations(c.value());
                    entry.concurrency = Some(
                        entry
                            .concurrency
                            .map_or(parsed, |existing| existing.max(parsed)),
                    );
                }
                if let Some(b) = bands {
                    let (enabled, no_ir) = parse_wiphy_bands_5ghz_no_ir(b.value());
                    entry.five_ghz_enabled = entry.five_ghz_enabled.saturating_add(enabled);
                    entry.five_ghz_no_ir = entry.five_ghz_no_ir.saturating_add(no_ir);
                }
            }
            false
        },
    )?;
    selected
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "selected Wi-Fi adapter not found"))
}

/// Count enabled non-DFS 5 GHz P2P frequencies and how many of them carry `NO_IR`.
fn parse_wiphy_bands_5ghz_no_ir(bytes: &[u8]) -> (u32, u32) {
    let mut enabled = 0u32;
    let mut no_ir = 0u32;
    for band in NlasIterator::new(bytes).flatten() {
        for field in NlasIterator::new(band.value()).flatten() {
            if field.kind() != NL80211_BAND_ATTR_FREQS {
                continue;
            }
            for freq_nla in NlasIterator::new(field.value()).flatten() {
                let mut freq_mhz = 0u32;
                let mut disabled = false;
                let mut restricted = false;
                for attr in NlasIterator::new(freq_nla.value()).flatten() {
                    match attr.kind() {
                        NL80211_FREQUENCY_ATTR_FREQ => {
                            if let Ok(v) = parse_u32(attr.value()) {
                                freq_mhz = v;
                            }
                        }
                        NL80211_FREQUENCY_ATTR_DISABLED => disabled = true,
                        NL80211_FREQUENCY_ATTR_NO_IR => restricted = true,
                        _ => {}
                    }
                }
                if !disabled && NON_DFS_5GHZ_P2P_FREQS.contains(&freq_mhz) {
                    enabled = enabled.saturating_add(1);
                    if restricted {
                        no_ir = no_ir.saturating_add(1);
                    }
                }
            }
        }
    }
    (enabled, no_ir)
}

fn parse_limit(limit_bytes: &[u8]) -> (u32, bool, bool) {
    let mut limit_max = 0u32;
    let mut has_managed = false;
    let mut has_p2pcl = false;
    for lf in NlasIterator::new(limit_bytes).flatten() {
        match lf.kind() {
            NL80211_IFACE_LIMIT_MAX => {
                limit_max = parse_u32(lf.value()).unwrap_or(0);
            }
            NL80211_IFACE_LIMIT_TYPES => {
                for t in NlasIterator::new(lf.value()).flatten() {
                    if t.kind() == NL80211_IFTYPE_STATION {
                        has_managed = true;
                    } else if t.kind() == NL80211_IFTYPE_P2P_CLIENT {
                        has_p2pcl = true;
                    }
                }
            }
            _ => {}
        }
    }
    (limit_max, has_managed, has_p2pcl)
}

fn parse_combinations(bytes: &[u8]) -> WiphyConcurrency {
    let mut best = WiphyConcurrency::ONE;
    for comb in NlasIterator::new(bytes).flatten() {
        let (mut max_total, mut ch, mut managed, mut p2pcl_separate, mut shared) =
            (0u32, 1u32, 0u32, 0u32, 0u32);
        for f in NlasIterator::new(comb.value()).flatten() {
            match f.kind() {
                NL80211_IFACE_COMB_MAXNUM => {
                    max_total = parse_u32(f.value()).unwrap_or(max_total);
                }
                NL80211_IFACE_COMB_NUM_CHANNELS => {
                    ch = parse_u32(f.value()).unwrap_or(ch);
                }
                NL80211_IFACE_COMB_LIMITS => {
                    for lim in NlasIterator::new(f.value()).flatten() {
                        let (lmax, has_sta, has_p2pcl) = parse_limit(lim.value());
                        if has_sta && has_p2pcl {
                            managed = managed.saturating_add(lmax);
                            shared = shared.saturating_add(lmax);
                        } else if has_sta {
                            managed = managed.saturating_add(lmax);
                        } else if has_p2pcl {
                            p2pcl_separate = p2pcl_separate.saturating_add(lmax);
                        }
                    }
                }
                _ => {}
            }
        }
        let max_managed = if max_total > 0 {
            managed.min(max_total)
        } else {
            managed
        };
        let eff_total = if max_total == 0 { u32::MAX } else { max_total };
        let supports_p2pcl =
            eff_total >= 2 && ((managed >= 1 && p2pcl_separate >= 1) || shared >= 2);
        best = best.max(WiphyConcurrency {
            max_managed,
            supports_p2pcl,
            max_channels: ch.max(1),
        });
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_and_temporary_wifi_interfaces() {
        for id in ["", "p2p-dev-wlan0", "hcp2p0", "invalid/id"] {
            assert!(validate_station(id).is_err());
        }
        assert!(validate_station("wlan1").is_ok());
    }

    #[test]
    fn parses_nl80211_combinations() {
        let types = emit_nlas(&[DefaultNla::new(NL80211_IFTYPE_STATION, vec![])]);
        let lim = emit_nlas(&[
            DefaultNla::new(NL80211_IFACE_LIMIT_MAX, 2u32.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_IFACE_LIMIT_TYPES, types),
        ]);
        let comb = emit_nlas(&[
            DefaultNla::new(
                NL80211_IFACE_COMB_LIMITS,
                emit_nlas(&[DefaultNla::new(1, lim)]),
            ),
            DefaultNla::new(NL80211_IFACE_COMB_MAXNUM, 3u32.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_IFACE_COMB_NUM_CHANNELS, 2u32.to_ne_bytes().to_vec()),
        ]);
        assert_eq!(
            parse_combinations(&emit_nlas(&[DefaultNla::new(1, comb)])),
            WiphyConcurrency {
                max_managed: 2,
                supports_p2pcl: false,
                max_channels: 2,
            }
        );

        // Single-managed + P2P-client radio (e.g. Intel iwlwifi).
        let sta_types = emit_nlas(&[DefaultNla::new(NL80211_IFTYPE_STATION, vec![])]);
        let sta_lim = emit_nlas(&[
            DefaultNla::new(NL80211_IFACE_LIMIT_MAX, 1u32.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_IFACE_LIMIT_TYPES, sta_types),
        ]);
        let p2p_types = emit_nlas(&[DefaultNla::new(NL80211_IFTYPE_P2P_CLIENT, vec![])]);
        let p2p_lim = emit_nlas(&[
            DefaultNla::new(NL80211_IFACE_LIMIT_MAX, 1u32.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_IFACE_LIMIT_TYPES, p2p_types),
        ]);
        let iwl_comb = emit_nlas(&[
            DefaultNla::new(
                NL80211_IFACE_COMB_LIMITS,
                emit_nlas(&[DefaultNla::new(1, sta_lim), DefaultNla::new(2, p2p_lim)]),
            ),
            DefaultNla::new(NL80211_IFACE_COMB_MAXNUM, 3u32.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_IFACE_COMB_NUM_CHANNELS, 2u32.to_ne_bytes().to_vec()),
        ]);
        assert_eq!(
            parse_combinations(&emit_nlas(&[DefaultNla::new(1, iwl_comb)])),
            WiphyConcurrency {
                max_managed: 1,
                supports_p2pcl: true,
                max_channels: 2,
            }
        );
    }

    #[test]
    fn parses_5ghz_no_ir_band_flags() {
        let freq_nla = |mhz: u32, no_ir: bool| {
            let mut attrs = vec![DefaultNla::new(
                NL80211_FREQUENCY_ATTR_FREQ,
                mhz.to_ne_bytes().to_vec(),
            )];
            if no_ir {
                attrs.push(DefaultNla::new(NL80211_FREQUENCY_ATTR_NO_IR, vec![]));
            }
            emit_nlas(&attrs)
        };
        let freqs = emit_nlas(&[
            DefaultNla::new(1, freq_nla(5180, true)),
            DefaultNla::new(2, freq_nla(5745, true)),
        ]);
        let band = emit_nlas(&[DefaultNla::new(NL80211_BAND_ATTR_FREQS, freqs)]);
        let bands = emit_nlas(&[DefaultNla::new(1, band)]);
        assert_eq!(parse_wiphy_bands_5ghz_no_ir(&bands), (2, 2));

        let mixed = emit_nlas(&[
            DefaultNla::new(1, freq_nla(5180, true)),
            DefaultNla::new(2, freq_nla(5745, false)),
        ]);
        let mixed_band = emit_nlas(&[DefaultNla::new(NL80211_BAND_ATTR_FREQS, mixed)]);
        let mixed_bands = emit_nlas(&[DefaultNla::new(1, mixed_band)]);
        assert_eq!(parse_wiphy_bands_5ghz_no_ir(&mixed_bands), (2, 1));
    }
}
