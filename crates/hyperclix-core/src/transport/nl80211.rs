//! Pure-Rust Linux `nl80211` Generic Netlink query for Wi-Fi hardware interface concurrency.
//!
//! Reads `NL80211_CMD_GET_WIPHY` (`NL80211_ATTR_INTERFACE_COMBINATIONS`) directly from the
//! kernel without spawning `iw` or requiring root privileges, so HyperClix can determine
//! whether the wireless hardware supports concurrent `managed` interfaces (`hcp2p0` alongside
//! the host's primary Wi-Fi station) or must restrict identity selection to `OTHER_PC (21)`.

use std::{collections::BTreeMap, io, path::Path};

use netlink_packet_core::{
    DecodeError, DefaultNla, Emitable, NLM_F_DUMP, NLM_F_REQUEST, NLMSG_ALIGNTO,
    NetlinkDeserializable, NetlinkHeader, NetlinkMessage, NetlinkPayload, NetlinkSerializable,
    NlasIterator, parse_u16, parse_u32,
};
use netlink_sys::{Socket, SocketAddr, protocols::NETLINK_GENERIC};

const GENL_HEADER_LEN: usize = 4;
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WifiConcurrencyInfo {
    /// Maximum number of concurrent `managed` (`NL80211_IFTYPE_STATION`) interfaces
    /// permitted by the best local Wi-Fi hardware wiphy.
    pub max_managed_concurrent: u32,
    /// Maximum concurrent channels reported alongside a concurrent P2P combination.
    pub max_channels: u32,
    /// `true` iff hardware supports either `>= 2` concurrent `managed` interfaces OR
    /// `1 managed + 1 P2P-client (__p2pcl)` concurrently (e.g., Intel `iwlwifi`).
    pub supports_concurrent_p2p: bool,
    /// `true` iff all enabled non-DFS 5 GHz P2P channels are marked `NO_IR`/`PASSIVE-SCAN`
    /// (common on Intel `iwlwifi` in `country 00` self-managed LAR mode).
    pub five_ghz_no_ir: bool,
    /// Human-readable summary suitable for onboarding & diagnostics.
    pub detail: String,
}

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
struct WiphyEntry {
    concurrency: Option<WiphyConcurrency>,
    five_ghz_enabled: u32,
    five_ghz_no_ir: u32,
}

impl WiphyEntry {
    fn is_five_ghz_restricted(self) -> bool {
        self.five_ghz_enabled > 0 && self.five_ghz_no_ir == self.five_ghz_enabled
    }
}

/// Probe hardware Wi-Fi interface concurrency for the host's physical wireless interfaces.
pub fn probe_wifi_concurrency(wifi_interfaces: &[String]) -> WifiConcurrencyInfo {
    if wifi_interfaces.is_empty() {
        return WifiConcurrencyInfo {
            max_managed_concurrent: 0,
            max_channels: 0,
            supports_concurrent_p2p: false,
            five_ghz_no_ir: false,
            detail: "No wireless adapter detected; LAN only (OTHER_PC 21)".into(),
        };
    }

    let phy_indices: Vec<u32> = wifi_interfaces
        .iter()
        .filter_map(|iface| read_wiphy_index(iface))
        .collect();
    let ifaces = wifi_interfaces.join(", ");

    let all_wiphys = match query_all_wiphys() {
        Ok(map) => map,
        Err(err) => {
            tracing::warn!("[nl80211] failed to query wiphy combinations: {err}");
            return WifiConcurrencyInfo {
                max_managed_concurrent: 1,
                max_channels: 1,
                supports_concurrent_p2p: false,
                five_ghz_no_ir: false,
                detail: format!(
                    "{ifaces} · Failed to query hardware concurrency ({err}); OTHER_PC (21) recommended"
                ),
            };
        }
    };

    let best_entry = all_wiphys
        .iter()
        .filter(|(idx, _)| phy_indices.is_empty() || phy_indices.contains(idx))
        .map(|(_, entry)| *entry)
        .max_by_key(|e| e.concurrency.unwrap_or(WiphyConcurrency::ONE))
        .or_else(|| {
            all_wiphys
                .values()
                .copied()
                .max_by_key(|e| e.concurrency.unwrap_or(WiphyConcurrency::ONE))
        })
        .unwrap_or_default();
    let best = best_entry
        .concurrency
        .unwrap_or(WiphyConcurrency::ONE)
        .max(WiphyConcurrency::ONE);
    let five_ghz_no_ir = best_entry.is_five_ghz_restricted();

    let supports_concurrent_p2p = best.max_managed >= 2 || best.supports_p2pcl;
    let detail = if best.max_managed >= 2 {
        format!(
            "{ifaces} · Supports {m} concurrent managed interfaces (up to {c} channels, PC concurrent P2P supported)",
            m = best.max_managed,
            c = best.max_channels.max(1)
        )
    } else if best.supports_p2pcl && five_ghz_no_ir {
        format!(
            "{ifaces} · Supports 1 managed + 1 P2P-client (__p2pcl) (5 GHz NO_IR: auto 2.4 GHz P2P; use OTHER_PC (21) for full Wi-Fi 6 LAN speed)"
        )
    } else if best.supports_p2pcl {
        format!(
            "{ifaces} · Supports 1 managed + 1 P2P-client (__p2pcl) concurrent interfaces (up to {c} channels, PC concurrent P2P supported)",
            c = best.max_channels.max(1)
        )
    } else {
        format!(
            "{ifaces} · Hardware supports only {m} managed interface(s); use OTHER_PC (21) for MiShare compatibility",
            m = best.max_managed
        )
    };

    WifiConcurrencyInfo {
        max_managed_concurrent: best.max_managed,
        max_channels: best.max_channels.max(1),
        supports_concurrent_p2p,
        five_ghz_no_ir,
        detail,
    }
}

fn read_wiphy_index(iface: &str) -> Option<u32> {
    let path = Path::new("/sys/class/net")
        .join(iface)
        .join("phy80211/index");
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

#[derive(Debug)]
struct GenlMessage {
    family_id: u16,
    cmd: u8,
    attrs: Vec<u8>,
}

impl NetlinkSerializable for GenlMessage {
    fn message_type(&self) -> u16 {
        self.family_id
    }

    fn buffer_len(&self) -> usize {
        GENL_HEADER_LEN + self.attrs.len()
    }

    fn serialize(&self, buffer: &mut [u8]) {
        buffer[..GENL_HEADER_LEN].copy_from_slice(&[self.cmd, 1, 0, 0]);
        buffer[GENL_HEADER_LEN..].copy_from_slice(&self.attrs);
    }
}

impl NetlinkDeserializable for GenlMessage {
    type Error = DecodeError;

    fn deserialize(header: &NetlinkHeader, payload: &[u8]) -> Result<Self, Self::Error> {
        if payload.len() < GENL_HEADER_LEN {
            return Err(DecodeError::from("truncated generic netlink header"));
        }
        Ok(Self {
            family_id: header.message_type,
            cmd: payload[0],
            attrs: payload[GENL_HEADER_LEN..].to_vec(),
        })
    }
}

impl GenlMessage {
    fn new(family_id: u16, cmd: u8, attrs: &[DefaultNla]) -> Self {
        Self {
            family_id,
            cmd,
            attrs: encode_nlas(attrs),
        }
    }
}

fn encode_nlas(nlas: &[DefaultNla]) -> Vec<u8> {
    let mut buf = vec![0u8; nlas.buffer_len()];
    nlas.emit(&mut buf);
    buf
}

fn genl_exchange(
    socket: &Socket,
    flags: u16,
    seq: u32,
    payload: GenlMessage,
    mut on_msg: impl FnMut(&GenlMessage) -> bool,
) -> io::Result<()> {
    let mut header = NetlinkHeader::default();
    header.flags = flags;
    header.sequence_number = seq;
    let mut req = NetlinkMessage::new(header, NetlinkPayload::InnerMessage(payload));
    req.finalize();
    let mut tx = vec![0u8; req.buffer_len()];
    req.serialize(&mut tx);
    socket.send(&tx, 0)?;

    for _ in 0..256 {
        let (rx, _) = socket.recv_from_full()?;
        let mut offset = 0usize;
        while offset < rx.len() {
            let msg = NetlinkMessage::<GenlMessage>::deserialize(&rx[offset..])
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            let step = (msg.header.length as usize).next_multiple_of(NLMSG_ALIGNTO as usize);
            if step == 0 {
                break;
            }
            offset += step;
            match msg.payload {
                NetlinkPayload::Done(_) => return Ok(()),
                NetlinkPayload::Error(err) => {
                    return err
                        .code
                        .map_or(Ok(()), |c| Err(io::Error::from_raw_os_error(-c.get())));
                }
                NetlinkPayload::InnerMessage(ref genl) if on_msg(genl) => return Ok(()),
                _ => {}
            }
        }
        if flags & NLM_F_DUMP == 0 {
            break;
        }
    }
    Ok(())
}

fn query_all_wiphys() -> io::Result<BTreeMap<u32, WiphyEntry>> {
    let mut socket = Socket::new(NETLINK_GENERIC)?;
    socket.bind_auto()?;
    socket.connect(&SocketAddr::new(0, 0))?;

    let mut family_id = None;
    genl_exchange(
        &socket,
        NLM_F_REQUEST,
        1,
        GenlMessage::new(
            GENL_ID_CTRL,
            CTRL_CMD_GETFAMILY,
            &[DefaultNla::new(
                CTRL_ATTR_FAMILY_NAME,
                b"nl80211\0".to_vec(),
            )],
        ),
        |genl| {
            family_id = NlasIterator::new(genl.attrs.as_slice())
                .flatten()
                .find(|nla| nla.kind() == CTRL_ATTR_FAMILY_ID)
                .and_then(|nla| parse_u16(nla.value()).ok());
            family_id.is_some()
        },
    )?;
    let family_id = family_id
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "nl80211 family id not found"))?;

    let mut results: BTreeMap<u32, WiphyEntry> = BTreeMap::new();
    genl_exchange(
        &socket,
        NLM_F_REQUEST | NLM_F_DUMP,
        2,
        GenlMessage::new(
            family_id,
            NL80211_CMD_GET_WIPHY,
            &[DefaultNla::new(NL80211_ATTR_SPLIT_WIPHY_DUMP, Vec::new())],
        ),
        |genl| {
            if genl.family_id != family_id {
                return false;
            }
            let mut wiphy_idx = None;
            let mut comb_nla = None;
            let mut bands_nla = None;
            for nla in NlasIterator::new(genl.attrs.as_slice()).flatten() {
                match nla.kind() {
                    NL80211_ATTR_WIPHY => wiphy_idx = parse_u32(nla.value()).ok(),
                    NL80211_ATTR_INTERFACE_COMBINATIONS => comb_nla = Some(nla),
                    NL80211_ATTR_WIPHY_BANDS => bands_nla = Some(nla),
                    _ => {}
                }
            }
            if let Some(idx) = wiphy_idx {
                let entry = results.entry(idx).or_default();
                if let Some(comb) = comb_nla {
                    let parsed = parse_interface_combinations(comb.value());
                    entry.concurrency = Some(
                        entry
                            .concurrency
                            .map_or(parsed, |existing| existing.max(parsed)),
                    );
                }
                if let Some(bands) = bands_nla {
                    let (enabled, no_ir) = parse_wiphy_bands_5ghz_no_ir(bands.value());
                    entry.five_ghz_enabled = entry.five_ghz_enabled.saturating_add(enabled);
                    entry.five_ghz_no_ir = entry.five_ghz_no_ir.saturating_add(no_ir);
                }
            }
            false
        },
    )?;
    Ok(results)
}

/// Counts enabled non-DFS 5 GHz P2P frequencies and how many of them carry `NO_IR`.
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
    for field in NlasIterator::new(limit_bytes).flatten() {
        match field.kind() {
            NL80211_IFACE_LIMIT_MAX => {
                if let Ok(v) = parse_u32(field.value()) {
                    limit_max = v;
                }
            }
            NL80211_IFACE_LIMIT_TYPES => {
                for t in NlasIterator::new(field.value()).flatten() {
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

/// Parse nested `NL80211_ATTR_INTERFACE_COMBINATIONS` payload into max concurrent
/// `NL80211_IFTYPE_STATION` (`managed`) interfaces, whether `1 managed + 1 P2P-client`
/// (`__p2pcl`) is permitted, and associated channel count.
fn parse_interface_combinations(bytes: &[u8]) -> WiphyConcurrency {
    let mut best = WiphyConcurrency::ONE;
    for comb in NlasIterator::new(bytes).flatten() {
        let mut max_total = 0u32;
        let mut num_channels = 1u32;
        let mut managed_limit_sum = 0u32;
        let mut p2pcl_separate_sum = 0u32;
        let mut shared_sum = 0u32;
        for field in NlasIterator::new(comb.value()).flatten() {
            match field.kind() {
                NL80211_IFACE_COMB_MAXNUM => {
                    if let Ok(v) = parse_u32(field.value()) {
                        max_total = v;
                    }
                }
                NL80211_IFACE_COMB_NUM_CHANNELS => {
                    if let Ok(v) = parse_u32(field.value()) {
                        num_channels = v;
                    }
                }
                NL80211_IFACE_COMB_LIMITS => {
                    for limit in NlasIterator::new(field.value()).flatten() {
                        let (lmax, has_managed, has_p2pcl) = parse_limit(limit.value());
                        if has_managed && has_p2pcl {
                            managed_limit_sum = managed_limit_sum.saturating_add(lmax);
                            shared_sum = shared_sum.saturating_add(lmax);
                        } else if has_managed {
                            managed_limit_sum = managed_limit_sum.saturating_add(lmax);
                        } else if has_p2pcl {
                            p2pcl_separate_sum = p2pcl_separate_sum.saturating_add(lmax);
                        }
                    }
                }
                _ => {}
            }
        }
        let max_managed = if max_total > 0 {
            managed_limit_sum.min(max_total)
        } else {
            managed_limit_sum
        };
        let eff_total = if max_total == 0 { u32::MAX } else { max_total };
        let supports_p2pcl = eff_total >= 2
            && ((managed_limit_sum >= 1 && p2pcl_separate_sum >= 1) || shared_sum >= 2);
        best = best.max(WiphyConcurrency {
            max_managed,
            supports_p2pcl,
            max_channels: num_channels.max(1),
        });
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_combination(managed_max: u32, total_max: u32, num_channels: u32) -> Vec<u8> {
        let types = encode_nlas(&[DefaultNla::new(NL80211_IFTYPE_STATION, Vec::new())]);
        let limit = encode_nlas(&[
            DefaultNla::new(NL80211_IFACE_LIMIT_MAX, managed_max.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_IFACE_LIMIT_TYPES, types),
        ]);
        let limits = encode_nlas(&[DefaultNla::new(1, limit)]);
        let comb = encode_nlas(&[
            DefaultNla::new(NL80211_IFACE_COMB_LIMITS, limits),
            DefaultNla::new(NL80211_IFACE_COMB_MAXNUM, total_max.to_ne_bytes().to_vec()),
            DefaultNla::new(
                NL80211_IFACE_COMB_NUM_CHANNELS,
                num_channels.to_ne_bytes().to_vec(),
            ),
        ]);
        encode_nlas(&[DefaultNla::new(1, comb)])
    }

    #[test]
    fn parses_single_and_multi_managed_combinations() {
        let parsed_single = parse_interface_combinations(&build_combination(1, 2, 1));
        assert_eq!(parsed_single, WiphyConcurrency::ONE);

        let parsed_dual = parse_interface_combinations(&build_combination(2, 3, 2));
        assert_eq!(parsed_dual.max_managed, 2);
        assert_eq!(parsed_dual.max_channels, 2);

        // Total cap constrains managed limit even if limit says 3.
        assert_eq!(
            parse_interface_combinations(&build_combination(3, 1, 1)).max_managed,
            1
        );

        // Intel iwlwifi combination: managed <= 1, P2P-client <= 1, total <= 3, channels <= 2.
        let sta_types = encode_nlas(&[DefaultNla::new(NL80211_IFTYPE_STATION, Vec::new())]);
        let sta_limit = encode_nlas(&[
            DefaultNla::new(NL80211_IFACE_LIMIT_MAX, 1u32.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_IFACE_LIMIT_TYPES, sta_types),
        ]);
        let p2p_types = encode_nlas(&[DefaultNla::new(NL80211_IFTYPE_P2P_CLIENT, Vec::new())]);
        let p2p_limit = encode_nlas(&[
            DefaultNla::new(NL80211_IFACE_LIMIT_MAX, 1u32.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_IFACE_LIMIT_TYPES, p2p_types),
        ]);
        let limits = encode_nlas(&[DefaultNla::new(1, sta_limit), DefaultNla::new(2, p2p_limit)]);
        let comb = encode_nlas(&[
            DefaultNla::new(NL80211_IFACE_COMB_LIMITS, limits),
            DefaultNla::new(NL80211_IFACE_COMB_MAXNUM, 3u32.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_IFACE_COMB_NUM_CHANNELS, 2u32.to_ne_bytes().to_vec()),
        ]);
        let iwlwifi = parse_interface_combinations(&encode_nlas(&[DefaultNla::new(1, comb)]));
        assert_eq!(iwlwifi.max_managed, 1);
        assert!(iwlwifi.supports_p2pcl);
        assert_eq!(iwlwifi.max_channels, 2);
    }

    #[test]
    fn parses_5ghz_no_ir_band_flags() {
        let freq_no_ir = |mhz: u32, no_ir: bool| {
            let mut attrs = vec![DefaultNla::new(
                NL80211_FREQUENCY_ATTR_FREQ,
                mhz.to_ne_bytes().to_vec(),
            )];
            if no_ir {
                attrs.push(DefaultNla::new(NL80211_FREQUENCY_ATTR_NO_IR, Vec::new()));
            }
            encode_nlas(&attrs)
        };
        let freqs = encode_nlas(&[
            DefaultNla::new(1, freq_no_ir(5180, true)),
            DefaultNla::new(2, freq_no_ir(5745, true)),
        ]);
        let band = encode_nlas(&[DefaultNla::new(NL80211_BAND_ATTR_FREQS, freqs)]);
        let bands = encode_nlas(&[DefaultNla::new(1, band)]);
        assert_eq!(parse_wiphy_bands_5ghz_no_ir(&bands), (2, 2));

        let mixed_freqs = encode_nlas(&[
            DefaultNla::new(1, freq_no_ir(5180, true)),
            DefaultNla::new(2, freq_no_ir(5745, false)),
        ]);
        let mixed_band = encode_nlas(&[DefaultNla::new(NL80211_BAND_ATTR_FREQS, mixed_freqs)]);
        let mixed_bands = encode_nlas(&[DefaultNla::new(1, mixed_band)]);
        assert_eq!(parse_wiphy_bands_5ghz_no_ir(&mixed_bands), (2, 1));
    }

    #[test]
    fn probe_wifi_concurrency_handles_empty_and_live_host_safely() {
        let empty = probe_wifi_concurrency(&[]);
        assert!(!empty.supports_concurrent_p2p);
        assert_eq!(empty.max_managed_concurrent, 0);

        let ifaces = crate::discovery::wireless_interfaces();
        let info = probe_wifi_concurrency(&ifaces);
        if !ifaces.is_empty() {
            assert!(info.max_managed_concurrent >= 1);
        }
    }
}
