//! Linux network capability validation, `rtnetlink` link/address operations, and MAC/VIF selection.
use anyhow::{Context, Result, bail, ensure};
use futures_util::TryStreamExt;
use hyperclix_ipc::mac;
use rtnetlink::LinkUnspec;
use std::{
    collections::HashSet,
    fs::{self, DirBuilder},
    net::{IpAddr, Ipv4Addr},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};

const CAP_NET_ADMIN_BIT: u32 = 12;
const CAP_NET_RAW_BIT: u32 = 13;

pub(crate) fn runtime_base_dir() -> Result<PathBuf> {
    let dir = match std::env::var("RUNTIME_DIRECTORY") {
        Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir),
        _ => PathBuf::from("/run/hyperclix-p2p"),
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("failed to create privileged runtime directory {}", dir.display()))?;
    let meta = fs::symlink_metadata(&dir)
        .with_context(|| format!("failed to inspect runtime directory {}", dir.display()))?;
    ensure!(
        !meta.file_type().is_symlink() && meta.is_dir(),
        "privileged runtime path {} must be a real directory",
        dir.display()
    );
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to enforce 0o700 on {}", dir.display()))?;
    Ok(dir)
}

pub(crate) fn find_tool(name: &str) -> Result<PathBuf> {
    for dir in ["/usr/sbin", "/usr/bin", "/sbin", "/bin"] {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!("system tool {name} not found (checked /usr/sbin, /usr/bin, /sbin, /bin)")
}

/// Prefer the HyperClix build that accepts the internal `p2p_group` network
/// field, then fall back to the distribution `wpa_supplicant`.
pub(crate) fn find_wpa_supplicant() -> Result<PathBuf> {
    // The patched build installs to `/usr/local/bin`, so that tree must be
    // searched first; otherwise the stock binary wins and `p2p_group` is
    // rejected, forcing a plain-station retry that fails on hardware with a
    // single-managed-interface limit.
    for name in ["hyperclix-wpa_supplicant", "wpa_supplicant"] {
        for dir in [
            "/usr/local/sbin",
            "/usr/local/bin",
            "/usr/sbin",
            "/usr/bin",
            "/sbin",
            "/bin",
        ] {
            let candidate = Path::new(dir).join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    bail!(
        "wpa_supplicant not found; install it or build hyperclix-wpa_supplicant for Wi-Fi Direct support"
    )
}

pub(crate) fn ensure_net_capabilities() -> Result<()> {
    let status = fs::read_to_string("/proc/self/status").context("failed to read /proc/self/status")?;
    let eff = parse_cap_eff(&status).context("failed to parse process effective capabilities (CapEff)")?;
    let needed = (1u64 << CAP_NET_ADMIN_BIT) | (1u64 << CAP_NET_RAW_BIT);
    ensure!(
        (eff & needed) == needed,
        "hyperclix-p2pd requires CAP_NET_ADMIN and CAP_NET_RAW (CapEff=0x{eff:x})"
    );
    Ok(())
}

fn parse_cap_eff(status_text: &str) -> Option<u64> {
    status_text.lines().find_map(|line| {
        let hex = line.strip_prefix("CapEff:")?.trim();
        u64::from_str_radix(hex, 16).ok()
    })
}

pub(crate) fn read_ifindex(vif: &str) -> Result<u32> {
    fs::read_to_string(format!("/sys/class/net/{vif}/ifindex"))
        .with_context(|| format!("failed to read ifindex for {vif}"))?
        .trim()
        .parse()
        .context("failed to parse ifindex")
}

pub(crate) fn read_wiphy_index(station: &str) -> Result<u32> {
    fs::read_to_string(format!("/sys/class/net/{station}/phy80211/index"))
        .with_context(|| format!("failed to read wiphy index for {station}"))?
        .trim()
        .parse()
        .context("failed to parse wiphy index")
}

/// Reject malformed GO hints before they reach the wpa_supplicant config.
pub(crate) fn validate_group_hints(server_mac: &str, channel: u32) -> Result<()> {
    let bssid = server_mac.trim();
    if !bssid.is_empty() {
        ensure!(
            mac::parse(bssid).is_some(),
            "invalid P2P GO BSSID {bssid:?}"
        );
    }
    ensure!(channel <= 233, "invalid P2P GO channel {channel}");
    Ok(())
}

/// Map a P2P channel number to MHz for `scan_freq`. Values above 233 are
/// already frequencies and pass through unchanged.
pub(crate) fn channel_to_mhz(channel: u32) -> Option<u32> {
    match channel {
        0 => None,
        2412..=7125 => Some(channel),
        1..=13 => Some(2407 + 5 * channel),
        14 => Some(2484),
        32..=177 => Some(5000 + 5 * channel),
        _ => None,
    }
}

pub(crate) async fn netlink_set_link_state(
    nl: &rtnetlink::Handle,
    ifindex: u32,
    up: bool,
) -> Result<()> {
    let builder = LinkUnspec::new_with_index(ifindex);
    let msg = if up {
        builder.up().build()
    } else {
        builder.down().build()
    };
    nl.link().set(msg).execute().await?;
    Ok(())
}

pub(crate) async fn netlink_addr_replace(
    nl: &rtnetlink::Handle,
    ifindex: u32,
    ip: Ipv4Addr,
    prefix_len: u8,
) -> Result<()> {
    nl.address()
        .add(ifindex, IpAddr::V4(ip), prefix_len)
        .replace()
        .execute()
        .await?;
    Ok(())
}

pub(crate) async fn netlink_flush_addrs(nl: &rtnetlink::Handle, ifindex: u32) -> Result<()> {
    let mut addrs = nl.address().get().set_link_index_filter(ifindex).execute();
    let mut to_del = Vec::new();
    while let Some(addr) = addrs.try_next().await? {
        to_del.push(addr);
    }
    for addr in to_del {
        let _ = nl.address().del(addr).execute().await;
    }
    Ok(())
}

pub(crate) fn validate_params(station: &str, ssid: &str, password: &str) -> Result<()> {
    let bytes = station.as_bytes();
    let valid_station = (1..=15).contains(&bytes.len())
        && station != "."
        && station != ".."
        && !station.starts_with('-')
        && !station.contains('/')
        && !station.starts_with("hcp2p")
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    ensure!(valid_station, "invalid wireless interface name: {station:?}");
    ensure!(!ssid.is_empty() && ssid.len() <= 32, "invalid P2P SSID length");
    ensure!(
        (8..=64).contains(&password.len())
            && !password.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')),
        "invalid P2P WPA2 passphrase format"
    );
    Ok(())
}

pub(crate) fn pick_vif_name() -> Result<String> {
    for idx in 0..8 {
        let name = format!("hcp2p{idx}");
        if !Path::new(&format!("/sys/class/net/{name}")).exists() {
            return Ok(name);
        }
    }
    bail!("no available hcp2p0..7 virtual interface slot")
}

pub(crate) fn pick_vif_mac(station: &str) -> Result<[u8; 6]> {
    let mut used = HashSet::new();
    if let Ok(entries) = fs::read_dir("/sys/class/net") {
        for entry in entries.flatten() {
            if let Ok(text) = fs::read_to_string(entry.path().join("address"))
                && let Some(mac_addr) = mac::parse(text.trim())
            {
                used.insert(mac_addr);
            }
        }
    }
    // Always reserve the radio's permanent MAC (used by station + p2p-dev even
    // while NetworkManager temporarily randomizes station MAC during scanning).
    let phy_perm = format!("/sys/class/net/{station}/phy80211/macaddress");
    if let Ok(text) = fs::read_to_string(&phy_perm)
        && let Some(mac_addr) = mac::parse(text.trim())
    {
        used.insert(mac_addr);
    }
    let phy_addresses = format!("/sys/class/net/{station}/phy80211/addresses");
    if let Ok(text) = fs::read_to_string(&phy_addresses) {
        for line in text.lines() {
            if let Some(mac_addr) = mac::parse(line.trim())
                && !used.contains(&mac_addr)
            {
                return Ok(mac_addr);
            }
        }
    }
    let station_text = fs::read_to_string(format!("/sys/class/net/{station}/address"))
        .with_context(|| format!("failed to read MAC address for {station}"))?;
    let mut mac_addr = mac::parse(station_text.trim()).context("failed to parse station MAC address")?;
    let orig = mac_addr;
    mac_addr[0] = (mac_addr[0] | 0x02) & !0x01;
    if mac_addr == orig || used.contains(&mac_addr) {
        mac_addr[0] ^= 0x04;
    }
    Ok(mac_addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_eff_parser_validates_net_admin_and_net_raw() {
        let sample = "Name:\thyperclix-p2pd\nCapEff:\t0000000000003000\n";
        let eff = parse_cap_eff(sample).unwrap();
        let needed = (1u64 << CAP_NET_ADMIN_BIT) | (1u64 << CAP_NET_RAW_BIT);
        assert_eq!(eff & needed, needed);
        assert_eq!(
            parse_cap_eff("CapEff:\t0000000000001000\n").unwrap() & needed,
            1 << 12
        );
    }

    #[test]
    fn validate_params_station_enforces_ifnamsiz_and_rejects_traversal() {
        for ok_name in ["wlp1s0", "wlan0.1", "wlx001122334455", "a", "eth0_a-1"] {
            validate_params(ok_name, "DIRECT-ab-Phone", "12345678")
                .unwrap_or_else(|e| panic!("expected {ok_name:?} to be valid: {e:#}"));
        }
        for bad_name in [
            "",
            ".",
            "..",
            "-x",
            "../foo",
            "wlp1s0/foo",
            "a234567890123456", // 16 chars > IFNAMSIZ - 1
            "hcp2p0",
            ".hidden",
            "_wlan0",
        ] {
            assert!(
                validate_params(bad_name, "DIRECT-ab-Phone", "12345678").is_err(),
                "expected {bad_name:?} to be rejected"
            );
        }
    }
}
