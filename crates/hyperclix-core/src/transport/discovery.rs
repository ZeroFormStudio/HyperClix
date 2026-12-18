//! Lyra mDNS discovery on an explicitly chosen local IPv4 interface via `mdns-sd` + `if-addrs`.
use crate::Result;
use anyhow::Context;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr},
    path::Path,
    time::Duration,
};

const SERVICE: &str = "_lyra-mdns._udp.local.";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceEndpoint {
    pub local_ip: Ipv4Addr,
    pub ip: Ipv4Addr,
    pub port: u16,
    pub name: String,
    pub device_type: u32,
    pub instance: String,
}

impl DeviceEndpoint {
    pub fn new(local_ip: Ipv4Addr, ip: Ipv4Addr, port: u16) -> Self {
        Self {
            local_ip,
            ip,
            port,
            name: ip.to_string(),
            device_type: 1,
            instance: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NetworkInterface {
    pub name: String,
    pub address: Ipv4Addr,
}

fn is_excluded_lan_interface_name(name: &str) -> bool {
    is_virtual_wifi_name(name)
        || name.starts_with("docker")
        || name.starts_with("br-")
        || name.starts_with("virbr")
        || name.starts_with("veth")
        || name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("wg")
        || name.starts_with("tailscale")
        || name.starts_with("zt")
        || name.starts_with("cni")
        || name.starts_with("flannel")
        || name.starts_with("podman")
}

fn is_usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
    {
        return false;
    }
    // RFC 2544 benchmarking / proxy TUN fake-IP pool (198.18.0.0/15, e.g. Clash/Mihomo/sing-box).
    let [a, b, ..] = ip.octets();
    !(a == 198 && (b == 18 || b == 19))
}

fn is_safe_sysfs_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}

fn is_interface_usable_in(name: &str, net_root: &Path) -> bool {
    if is_excluded_lan_interface_name(name) {
        return false;
    }
    if is_safe_sysfs_name(name) {
        let dir = net_root.join(name);
        // Any Linux kernel TUN/TAP device exposes `tun_flags` regardless of interface name.
        if dir.join("tun_flags").exists() {
            return false;
        }
        // Require ARPHRD_ETHER (1) when sysfs exposes `type`; excludes ARPHRD_NONE (65534)
        // TUN/WireGuard/mesh VPN interfaces, loopback (772), and monitor-mode (803).
        if let Ok(kind) = std::fs::read_to_string(dir.join("type"))
            && kind.trim() != "1"
        {
            return false;
        }
        if let Ok(state) = std::fs::read_to_string(dir.join("operstate"))
            && state.trim().eq_ignore_ascii_case("down")
        {
            return false;
        }
    }
    true
}

fn is_physical_interface_in(name: &str, net_root: &Path) -> bool {
    is_safe_sysfs_name(name) && net_root.join(name).join("device").exists()
}

fn raw_ipv4_interfaces() -> Result<Vec<(String, Ipv4Addr, Ipv4Addr)>> {
    let mut out = Vec::new();
    for iface in if_addrs::get_if_addrs().context("failed to read local network interfaces")? {
        if let if_addrs::IfAddr::V4(v4) = iface.addr {
            out.push((iface.name, v4.ip, v4.netmask));
        }
    }
    Ok(out)
}

fn filter_lan_candidates(
    raw: Vec<(String, Ipv4Addr, Ipv4Addr)>,
    net_root: &Path,
) -> Vec<(String, Ipv4Addr, Ipv4Addr)> {
    let mut candidates: Vec<_> = raw
        .into_iter()
        .filter(|(name, ip, _)| is_usable_lan_ipv4(*ip) && is_interface_usable_in(name, net_root))
        .collect();
    // Physical hardware NICs (sysfs `device` symlink present) always sort before virtual Ethernet.
    candidates.sort_by(|a, b| {
        let a_virtual = !is_physical_interface_in(&a.0, net_root);
        let b_virtual = !is_physical_interface_in(&b.0, net_root);
        a_virtual
            .cmp(&b_virtual)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    candidates
}

pub fn interfaces() -> Result<Vec<NetworkInterface>> {
    let candidates = filter_lan_candidates(raw_ipv4_interfaces()?, Path::new("/sys/class/net"));
    Ok(candidates
        .into_iter()
        .map(|(name, address, _)| NetworkInterface { name, address })
        .collect())
}

/// Returns `true` when `local_ip` and `peer_ip` share the same IPv4 subnet under `netmask`.
/// Rejects zero netmasks, loopback, and unspecified addresses.
pub fn same_ipv4_subnet(local_ip: Ipv4Addr, netmask: Ipv4Addr, peer_ip: Ipv4Addr) -> bool {
    let mask = u32::from(netmask);
    if mask == 0
        || local_ip.is_loopback()
        || local_ip.is_unspecified()
        || peer_ip.is_loopback()
        || peer_ip.is_unspecified()
    {
        return false;
    }
    (u32::from(local_ip) & mask) == (u32::from(peer_ip) & mask)
}

fn select_local_ip_for_peer(
    peer_ip: Ipv4Addr,
    preferred_local_ip: Option<Ipv4Addr>,
    candidates: &[(Ipv4Addr, Ipv4Addr)],
) -> Option<Ipv4Addr> {
    let mut best: Option<(Ipv4Addr, u32)> = None;
    for &(local_ip, netmask) in candidates {
        if !same_ipv4_subnet(local_ip, netmask, peer_ip) {
            continue;
        }
        if preferred_local_ip == Some(local_ip) {
            return Some(local_ip);
        }
        let prefix_len = u32::from(netmask).count_ones();
        if best.is_none_or(|(_, best_prefix)| prefix_len > best_prefix) {
            best = Some((local_ip, prefix_len));
        }
    }
    best.map(|(ip, _)| ip)
}

fn find_local_ip_in_subnet_from(
    peer_ip: Ipv4Addr,
    preferred_local_ip: Option<Ipv4Addr>,
    raw: Vec<(String, Ipv4Addr, Ipv4Addr)>,
    net_root: &Path,
) -> Option<Ipv4Addr> {
    let pairs: Vec<(Ipv4Addr, Ipv4Addr)> = filter_lan_candidates(raw, net_root)
        .into_iter()
        .map(|(_, ip, mask)| (ip, mask))
        .collect();
    select_local_ip_for_peer(peer_ip, preferred_local_ip, &pairs)
}

/// Check all usable local non-loopback IPv4 interfaces (excluding virtual,
/// container, VPN, tunnel, and down interfaces) and return a local IPv4 address
/// sharing a subnet (masked with the interface's IPv4 netmask) with `peer_ip`.
/// Prefers `preferred_local_ip` when it matches `peer_ip`'s subnet.
pub fn find_local_ip_in_subnet(
    peer_ip: Ipv4Addr,
    preferred_local_ip: Option<Ipv4Addr>,
) -> Result<Option<Ipv4Addr>> {
    Ok(find_local_ip_in_subnet_from(
        peer_ip,
        preferred_local_ip,
        raw_ipv4_interfaces()?,
        Path::new("/sys/class/net"),
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DefaultRoute {
    iface: String,
    gateway: Ipv4Addr,
    metric: u32,
}

/// Parse Linux `/proc/net/route` default IPv4 gateway routes (`Destination == 0`,
/// `Mask == 0`, flags containing `RTF_UP | RTF_GATEWAY`), sorted by ascending metric.
fn parse_default_routes(table: &str) -> Vec<DefaultRoute> {
    const RTF_UP_GATEWAY: u32 = 0x3;
    let mut routes = Vec::new();
    for line in table.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let (
            Some(iface),
            Some(dest),
            Some(gw),
            Some(flags),
            Some(_),
            Some(_),
            Some(metric),
            Some(mask),
        ) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        )
        else {
            continue;
        };
        if dest != "00000000" || mask != "00000000" {
            continue;
        }
        let Ok(flags) = u32::from_str_radix(flags, 16) else {
            continue;
        };
        if (flags & RTF_UP_GATEWAY) != RTF_UP_GATEWAY {
            continue;
        }
        let Ok(raw_gw) = u32::from_str_radix(gw, 16) else {
            continue;
        };
        if raw_gw == 0 {
            continue;
        }
        let gateway = Ipv4Addr::from(raw_gw.to_ne_bytes());
        if !is_usable_lan_ipv4(gateway) {
            continue;
        }
        let Ok(metric) = metric.parse::<u32>() else {
            continue;
        };
        routes.push(DefaultRoute {
            iface: iface.to_owned(),
            gateway,
            metric,
        });
    }
    routes.sort_by_key(|route| route.metric);
    routes
}

fn select_default_gateway_from(
    routes: &[DefaultRoute],
    preferred_local_ip: Option<Ipv4Addr>,
    raw_ifaces: Vec<(String, Ipv4Addr, Ipv4Addr)>,
    net_root: &Path,
) -> Option<(Ipv4Addr, Ipv4Addr)> {
    let usable = filter_lan_candidates(raw_ifaces, net_root);
    let mut best_fallback: Option<(Ipv4Addr, Ipv4Addr)> = None;
    for route in routes {
        let iface_pairs: Vec<(Ipv4Addr, Ipv4Addr)> = usable
            .iter()
            .filter(|(name, _, _)| name == &route.iface)
            .map(|&(_, ip, mask)| (ip, mask))
            .collect();
        let Some(local_ip) =
            select_local_ip_for_peer(route.gateway, preferred_local_ip, &iface_pairs)
        else {
            continue;
        };
        if preferred_local_ip == Some(local_ip) {
            return Some((local_ip, route.gateway));
        }
        if best_fallback.is_none() {
            best_fallback = Some((local_ip, route.gateway));
        }
    }
    best_fallback
}

/// Resolve `(local_ip, gateway_ip)` for an active usable LAN default gateway.
/// Prefers the default route matching `preferred_local_ip` (the NIC selected in UI),
/// otherwise selects the lowest-metric usable non-VPN default gateway.
pub fn find_default_gateway_for_lan(
    preferred_local_ip: Option<Ipv4Addr>,
) -> Result<Option<(Ipv4Addr, Ipv4Addr)>> {
    let Ok(table) = std::fs::read_to_string("/proc/net/route") else {
        return Ok(None);
    };
    let routes = parse_default_routes(&table);
    Ok(select_default_gateway_from(
        &routes,
        preferred_local_ip,
        raw_ipv4_interfaces()?,
        Path::new("/sys/class/net"),
    ))
}

/// Enumerate physical Wi-Fi interfaces via Linux sysfs (`/sys/class/net/*/phy80211`),
/// excluding virtual P2P / HyperClix interfaces (`hcp2p*`, `p2p-*`, `xcp*`, `xclab*`).
pub fn wireless_interfaces() -> Vec<String> {
    wireless_interfaces_in(Path::new("/sys/class/net"))
}

fn is_virtual_wifi_name(name: &str) -> bool {
    name.starts_with("xcp")
        || name.starts_with("xclab")
        || name.starts_with("p2p-")
        || name.starts_with("hcp2p")
}

fn wireless_interfaces_in(net_root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(net_root) else {
        return Vec::new();
    };
    let mut interfaces = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if is_virtual_wifi_name(&name) {
            continue;
        }
        let path = entry.path();
        if !path.join("phy80211").exists() {
            continue;
        }
        // ARPHRD_ETHER (1) excludes monitor-mode interfaces (803).
        if let Ok(kind) = std::fs::read_to_string(path.join("type"))
            && kind.trim() != "1"
        {
            continue;
        }
        interfaces.push(name);
    }
    interfaces.sort();
    interfaces.dedup();
    interfaces
}

/// Discover current phone IP/KCP endpoints via `mdns-sd`. The SRV port is not the KCP port.
pub async fn discover(local_ip: Ipv4Addr, duration: Duration) -> Result<Vec<DeviceEndpoint>> {
    tracing::info!(
        "mDNS discovery start: local_ip={local_ip}, duration_ms={}",
        duration.as_millis()
    );
    let daemon = ServiceDaemon::new().context("failed to start mDNS client")?;
    daemon
        .disable_interface(IfKind::All)
        .context("failed to disable default mDNS interfaces")?;
    daemon
        .enable_interface(IfKind::Addr(IpAddr::V4(local_ip)))
        .with_context(|| format!("failed to enable mDNS interface local_ip={local_ip}"))?;
    let receiver = daemon
        .browse(SERVICE)
        .context("failed to start mDNS service browse")?;

    let deadline = tokio::time::sleep(duration);
    tokio::pin!(deadline);
    let mut found: BTreeMap<String, DeviceEndpoint> = BTreeMap::new();

    loop {
        tokio::select! {
            _ = &mut deadline => break,
            event = receiver.recv_async() => {
                match event {
                    Ok(ServiceEvent::ServiceResolved(info)) => {
                        let instance = info.get_fullname().to_lowercase();
                        let encoded: Vec<u8> = info
                            .get_properties()
                            .iter()
                            .filter(|prop| prop.key().eq_ignore_ascii_case("AppData"))
                            .filter_map(|prop| prop.val())
                            .flatten()
                            .copied()
                            .collect();
                        if encoded.is_empty() {
                            continue;
                        }
                        let Some(parsed) = parse_app_data(&encoded) else {
                            tracing::debug!("mDNS AppData ignored for instance={instance}");
                            continue;
                        };
                        let Some(ip) = info
                            .get_addresses_v4()
                            .into_iter()
                            .find(|&ip| ip != local_ip && !ip.is_loopback())
                        else {
                            continue;
                        };
                        found.insert(
                            instance.clone(),
                            DeviceEndpoint {
                                local_ip,
                                ip,
                                port: parsed.port,
                                name: parsed.name,
                                device_type: parsed.device_type,
                                instance,
                            },
                        );
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        }
    }

    let _ = daemon.stop_browse(SERVICE);
    let _ = daemon.shutdown();

    let devices: Vec<DeviceEndpoint> = found.into_values().collect();
    for device in &devices {
        tracing::info!(
            "mDNS device: name={:?}, ip={}, port={}, type={}, instance={}",
            device.name,
            device.ip,
            device.port,
            device.device_type,
            device.instance
        );
    }
    if devices.is_empty() {
        tracing::warn!(
            "mDNS discovery finished without a peer; multicast may be blocked or the phone did not answer; use BLE discovery"
        );
    } else {
        tracing::info!("mDNS discovery finished: devices={}", devices.len());
    }
    Ok(devices)
}

/// Browse `_lyra-mdns._udp.local.` concurrently across all usable LAN IPv4 interfaces
/// and deduplicate endpoints by `(peer_ip, port)`.
pub async fn discover_all(duration: Duration) -> Result<Vec<DeviceEndpoint>> {
    let mut local_ips: Vec<Ipv4Addr> = interfaces()?.into_iter().map(|i| i.address).collect();
    local_ips.dedup();
    if local_ips.is_empty() {
        tracing::warn!("mDNS discover_all skipped: no usable LAN IPv4 interfaces found");
        return Ok(Vec::new());
    }
    if local_ips.len() == 1 {
        return discover(local_ips[0], duration).await;
    }

    let mut set = tokio::task::JoinSet::new();
    for ip in local_ips {
        set.spawn(async move { (ip, discover(ip, duration).await) });
    }

    let mut by_peer: BTreeMap<(Ipv4Addr, u16), DeviceEndpoint> = BTreeMap::new();
    let mut any_ok = false;
    let mut last_err = None;
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((_ip, Ok(list))) => {
                any_ok = true;
                for dev in list {
                    let key = (dev.ip, dev.port);
                    by_peer.entry(key).or_insert(dev);
                }
            }
            Ok((ip, Err(err))) => {
                tracing::warn!("mDNS discovery failed on local_ip={ip}: {err:#}");
                last_err = Some(err);
            }
            Err(err) => {
                tracing::warn!("mDNS discovery task aborted: {err}");
            }
        }
    }
    if !any_ok && let Some(err) = last_err {
        return Err(err);
    }
    Ok(by_peer.into_values().collect())
}

struct ParsedAppData {
    name: String,
    port: u16,
    device_type: u32,
}

fn parse_app_data(encoded: &[u8]) -> Option<ParsedAppData> {
    let data = STANDARD
        .decode(encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(encoded))
        .ok()?;
    if data.len() < 7 {
        return None;
    }
    let flags = u16::from_be_bytes([data[0], data[1]]);
    let mut offset = 7;
    for (bit, width) in [(0, 2), (1, 2), (2, 3)] {
        if flags & (1 << bit) != 0 {
            offset += width;
        }
    }
    let mut name = String::new();
    let mut port = 0u16;
    while offset + 2 <= data.len() {
        let kind = data[offset];
        let len = data[offset + 1] as usize;
        offset += 2;
        let value = data.get(offset..offset + len)?;
        if kind == 2 {
            name = String::from_utf8_lossy(value).into_owned();
        }
        if kind == 10 && len >= 3 && value[0] & 1 != 0 {
            port = u16::from_be_bytes([value[1], value[2]]);
        }
        offset += len;
    }
    if port == 0 {
        return None;
    }
    Some(ParsedAppData {
        name,
        port,
        device_type: data[2] as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_lyra_app_data_extracts_name_port_and_device_type() {
        let mut raw = vec![0x00, 0x00, 0x03, 0, 0, 0, 0];
        let name = b"Xiaomi 14";
        raw.push(2);
        raw.push(name.len() as u8);
        raw.extend_from_slice(name);
        raw.push(10);
        raw.push(3);
        raw.push(0x01);
        raw.extend_from_slice(&34886u16.to_be_bytes());
        let encoded = STANDARD.encode(&raw);
        let parsed = parse_app_data(encoded.as_bytes()).unwrap();
        assert_eq!(parsed.name, "Xiaomi 14");
        assert_eq!(parsed.port, 34886);
        assert_eq!(parsed.device_type, 3);
    }

    #[test]
    fn wireless_interfaces_in_filters_virtual_wired_and_monitor() {
        let root = std::env::temp_dir().join(format!(
            "hyperclix-sysnet-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mk = |name: &str, has_phy: bool, kind: &str| {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            if has_phy {
                std::fs::create_dir_all(dir.join("phy80211")).unwrap();
            }
            std::fs::write(dir.join("type"), format!("{kind}\n")).unwrap();
        };
        mk("eth0", false, "1");
        mk("hcp2p0", true, "1");
        mk("p2p-dev-wlp1s0", true, "1");
        mk("mon0", true, "803");
        mk("wlp1s0", true, "1");
        mk("wlan0", true, "1");
        assert_eq!(wireless_interfaces_in(&root), vec!["wlan0", "wlp1s0"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn same_ipv4_subnet_matches_24_16_and_custom_masks() {
        // Same /24
        assert!(same_ipv4_subnet(
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(255, 255, 255, 0),
            Ipv4Addr::new(192, 168, 1, 200),
        ));
        // Different /24
        assert!(!same_ipv4_subnet(
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(255, 255, 255, 0),
            Ipv4Addr::new(192, 168, 2, 200),
        ));
        // Same /16
        assert!(same_ipv4_subnet(
            Ipv4Addr::new(172, 16, 1, 5),
            Ipv4Addr::new(255, 255, 0, 0),
            Ipv4Addr::new(172, 16, 250, 99),
        ));
        // Different /16
        assert!(!same_ipv4_subnet(
            Ipv4Addr::new(172, 16, 1, 5),
            Ipv4Addr::new(255, 255, 0, 0),
            Ipv4Addr::new(172, 17, 1, 5),
        ));
        // Non-byte-aligned /20 (10.1.0.0 - 10.1.15.255)
        assert!(same_ipv4_subnet(
            Ipv4Addr::new(10, 1, 0, 5),
            Ipv4Addr::new(255, 255, 240, 0),
            Ipv4Addr::new(10, 1, 15, 254),
        ));
        assert!(!same_ipv4_subnet(
            Ipv4Addr::new(10, 1, 0, 5),
            Ipv4Addr::new(255, 255, 240, 0),
            Ipv4Addr::new(10, 1, 16, 1),
        ));
        // Reject zero mask, loopback, and unspecified addresses
        assert!(!same_ipv4_subnet(
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(10, 0, 0, 1),
        ));
        assert!(!same_ipv4_subnet(
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(255, 0, 0, 0),
            Ipv4Addr::new(127, 0, 0, 2),
        ));
        assert!(!same_ipv4_subnet(
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(255, 255, 255, 0),
            Ipv4Addr::UNSPECIFIED,
        ));
    }

    #[test]
    fn select_local_ip_prefers_matching_preferred_or_most_specific_subnet() {
        let candidates = [
            (Ipv4Addr::new(10, 0, 0, 5), Ipv4Addr::new(255, 255, 0, 0)),
            (Ipv4Addr::new(10, 0, 5, 10), Ipv4Addr::new(255, 255, 255, 0)),
            (
                Ipv4Addr::new(192, 168, 1, 10),
                Ipv4Addr::new(255, 255, 255, 0),
            ),
            (
                Ipv4Addr::new(192, 168, 1, 20),
                Ipv4Addr::new(255, 255, 255, 0),
            ),
        ];

        // Prefers preferred_local_ip when it shares the peer's subnet
        assert_eq!(
            select_local_ip_for_peer(
                Ipv4Addr::new(192, 168, 1, 99),
                Some(Ipv4Addr::new(192, 168, 1, 20)),
                &candidates,
            ),
            Some(Ipv4Addr::new(192, 168, 1, 20))
        );

        // Falls back to matching local interface when preferred_local_ip is in a different subnet
        assert_eq!(
            select_local_ip_for_peer(
                Ipv4Addr::new(192, 168, 1, 99),
                Some(Ipv4Addr::new(10, 0, 0, 5)),
                &candidates,
            ),
            Some(Ipv4Addr::new(192, 168, 1, 10))
        );

        // Prefers more specific /24 over /16 when preferred is None
        assert_eq!(
            select_local_ip_for_peer(Ipv4Addr::new(10, 0, 5, 42), None, &candidates),
            Some(Ipv4Addr::new(10, 0, 5, 10))
        );

        // Still matches /16 when /24 does not match
        assert_eq!(
            select_local_ip_for_peer(Ipv4Addr::new(10, 0, 8, 42), None, &candidates),
            Some(Ipv4Addr::new(10, 0, 0, 5))
        );

        // Returns None when peer is in an unrelated subnet
        assert_eq!(
            select_local_ip_for_peer(
                Ipv4Addr::new(192, 168, 99, 10),
                Some(Ipv4Addr::new(192, 168, 1, 10)),
                &candidates,
            ),
            None
        );
    }

    #[test]
    fn find_local_ip_excludes_virtual_container_vpn_and_down_interfaces() {
        let root = std::env::temp_dir().join(format!(
            "hyperclix-lanfilter-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mk_state = |name: &str, state: &str| {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("operstate"), format!("{state}\n")).unwrap();
        };
        mk_state("docker0", "up");
        mk_state("br-1234abcd", "up");
        mk_state("virbr0", "up");
        mk_state("veth0123", "up");
        mk_state("hcp2p0", "up");
        mk_state("tun0", "unknown");
        mk_state("tap0", "up");
        mk_state("wg0", "unknown");
        mk_state("tailscale0", "unknown");
        mk_state("zt0", "up");
        mk_state("cni0", "up");
        mk_state("flannel.1", "up");
        mk_state("podman0", "up");
        mk_state("eth0", "down");
        mk_state("wlan0", "up");

        let mask24 = Ipv4Addr::new(255, 255, 255, 0);
        let mask16 = Ipv4Addr::new(255, 255, 0, 0);
        let raw = vec![
            (
                "lo".into(),
                Ipv4Addr::LOCALHOST,
                Ipv4Addr::new(255, 0, 0, 0),
            ),
            ("docker0".into(), Ipv4Addr::new(172, 17, 0, 1), mask16),
            ("br-1234abcd".into(), Ipv4Addr::new(172, 18, 0, 1), mask16),
            ("virbr0".into(), Ipv4Addr::new(192, 168, 122, 1), mask24),
            ("veth0123".into(), Ipv4Addr::new(172, 19, 0, 2), mask16),
            ("hcp2p0".into(), Ipv4Addr::new(192, 168, 49, 2), mask24),
            ("tun0".into(), Ipv4Addr::new(10, 10, 0, 2), mask24),
            ("tap0".into(), Ipv4Addr::new(10, 11, 0, 2), mask24),
            ("wg0".into(), Ipv4Addr::new(10, 12, 0, 2), mask24),
            ("tailscale0".into(), Ipv4Addr::new(100, 64, 0, 2), mask16),
            ("zt0".into(), Ipv4Addr::new(10, 147, 0, 2), mask24),
            ("cni0".into(), Ipv4Addr::new(10, 88, 0, 1), mask16),
            ("flannel.1".into(), Ipv4Addr::new(10, 244, 0, 1), mask24),
            ("podman0".into(), Ipv4Addr::new(10, 89, 0, 1), mask24),
            ("eth0".into(), Ipv4Addr::new(192, 168, 1, 50), mask24),
            ("wlan0".into(), Ipv4Addr::new(192, 168, 1, 10), mask24),
            // No operstate file present -> allowed when name is not excluded
            ("enp3s0".into(), Ipv4Addr::new(10, 0, 0, 5), mask24),
        ];

        // Docker / bridge / hcp2p / VPN / container interfaces must all be excluded.
        assert_eq!(
            find_local_ip_in_subnet_from(Ipv4Addr::new(172, 17, 0, 9), None, raw.clone(), &root),
            None
        );
        assert_eq!(
            find_local_ip_in_subnet_from(Ipv4Addr::new(172, 18, 0, 9), None, raw.clone(), &root),
            None
        );
        assert_eq!(
            find_local_ip_in_subnet_from(Ipv4Addr::new(192, 168, 49, 1), None, raw.clone(), &root),
            None
        );
        assert_eq!(
            find_local_ip_in_subnet_from(Ipv4Addr::new(10, 12, 0, 9), None, raw.clone(), &root),
            None
        );
        assert_eq!(
            find_local_ip_in_subnet_from(Ipv4Addr::new(100, 64, 0, 9), None, raw.clone(), &root),
            None
        );
        assert_eq!(
            find_local_ip_in_subnet_from(Ipv4Addr::new(10, 89, 0, 9), None, raw.clone(), &root),
            None
        );

        // Down interface eth0 (192.168.1.50) must be ignored even if preferred; up wlan0 wins.
        assert_eq!(
            find_local_ip_in_subnet_from(
                Ipv4Addr::new(192, 168, 1, 99),
                Some(Ipv4Addr::new(192, 168, 1, 50)),
                raw.clone(),
                &root,
            ),
            Some(Ipv4Addr::new(192, 168, 1, 10))
        );

        // Interface without an operstate sysfs file is kept.
        assert_eq!(
            find_local_ip_in_subnet_from(Ipv4Addr::new(10, 0, 0, 42), None, raw.clone(), &root),
            Some(Ipv4Addr::new(10, 0, 0, 5))
        );

        let kept_names: Vec<String> = filter_lan_candidates(raw, &root)
            .into_iter()
            .map(|(name, _, _)| name)
            .collect();
        assert_eq!(kept_names, vec!["enp3s0", "wlan0"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn filter_lan_candidates_excludes_arbitrary_named_tun_tap_and_prefers_physical_nics() {
        let root = std::env::temp_dir().join(format!(
            "hyperclix-sysfs-tun-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mk_iface = |name: &str, kind: &str, state: &str, is_tun: bool, is_physical: bool| {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("type"), format!("{kind}\n")).unwrap();
            std::fs::write(dir.join("operstate"), format!("{state}\n")).unwrap();
            if is_tun {
                std::fs::write(dir.join("tun_flags"), "0x1001\n").unwrap();
            }
            if is_physical {
                std::fs::create_dir_all(dir.join("device")).unwrap();
            }
        };

        // Real-world proxy / mesh TUN/TAP interfaces with arbitrary names (no "tun"/"wg" prefix)
        mk_iface("Mihomo", "65534", "unknown", true, false);
        mk_iface("easytier0", "65534", "unknown", true, false);
        mk_iface("MetaTap", "1", "up", true, false);
        // Virtual Ethernet (no `device` symlink) with alphabetically earlier name
        mk_iface("aeth0", "1", "up", false, false);
        // Physical Wi-Fi NIC (`device` symlink present)
        mk_iface("wlp1s0", "1", "up", false, true);
        // Physical Ethernet carrying link-local & RFC 2544 addresses (must be filtered by IP)
        mk_iface("enp2s0", "1", "up", false, true);

        let mask24 = Ipv4Addr::new(255, 255, 255, 0);
        let mask30 = Ipv4Addr::new(255, 255, 255, 252);
        let raw = vec![
            ("Mihomo".into(), Ipv4Addr::new(198, 18, 0, 1), mask30),
            ("easytier0".into(), Ipv4Addr::new(10, 66, 0, 2), mask24),
            ("MetaTap".into(), Ipv4Addr::new(10, 77, 0, 2), mask24),
            ("aeth0".into(), Ipv4Addr::new(192, 168, 50, 2), mask24),
            ("wlp1s0".into(), Ipv4Addr::new(10, 10, 0, 130), mask24),
            ("enp2s0".into(), Ipv4Addr::new(169, 254, 10, 5), mask24),
            ("enp2s0".into(), Ipv4Addr::new(198, 19, 0, 5), mask24),
        ];

        let kept: Vec<(String, Ipv4Addr)> = filter_lan_candidates(raw, &root)
            .into_iter()
            .map(|(name, ip, _)| (name, ip))
            .collect();
        // Physical `wlp1s0` must sort ahead of virtual `aeth0`, while Mihomo/easytier0/MetaTap/link-local/fake-IP are dropped.
        assert_eq!(
            kept,
            vec![
                ("wlp1s0".into(), Ipv4Addr::new(10, 10, 0, 130)),
                ("aeth0".into(), Ipv4Addr::new(192, 168, 50, 2)),
            ]
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_default_routes_filters_flags_mask_and_sorts_by_metric() {
        let gw_hex = |ip: Ipv4Addr| format!("{:08X}", u32::from_ne_bytes(ip.octets()));
        let table = format!(
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
             wlan0\t00000000\t{gw_wifi}\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
             eth0\t00000000\t{gw_eth}\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
             tun0\t00000000\t{gw_fake}\t0003\t0\t0\t50\t00000000\t0\t0\t0\n\
             wlan0\t00000000\t{gw_wifi}\t0001\t0\t0\t10\t00000000\t0\t0\t0\n\
             wlan0\t00000000\t{gw_wifi}\t0003\t0\t0\t10\t00FFFFFF\t0\t0\t0\n\
             wlan0\t002BA8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0\n",
            gw_wifi = gw_hex(Ipv4Addr::new(192, 168, 43, 1)),
            gw_eth = gw_hex(Ipv4Addr::new(192, 168, 1, 1)),
            gw_fake = gw_hex(Ipv4Addr::new(198, 18, 0, 1)),
        );
        let routes = parse_default_routes(&table);
        assert_eq!(
            routes,
            vec![
                DefaultRoute {
                    iface: "eth0".into(),
                    gateway: Ipv4Addr::new(192, 168, 1, 1),
                    metric: 100,
                },
                DefaultRoute {
                    iface: "wlan0".into(),
                    gateway: Ipv4Addr::new(192, 168, 43, 1),
                    metric: 600,
                },
            ]
        );
    }

    #[test]
    fn select_default_gateway_prefers_selected_nic_and_skips_vpn() {
        let root = std::env::temp_dir().join(format!(
            "hyperclix-sysfs-gw-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mk_iface = |name: &str, kind: &str, state: &str, is_tun: bool, is_physical: bool| {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("type"), format!("{kind}\n")).unwrap();
            std::fs::write(dir.join("operstate"), format!("{state}\n")).unwrap();
            if is_tun {
                std::fs::write(dir.join("tun_flags"), "0x1001\n").unwrap();
            }
            if is_physical {
                std::fs::create_dir_all(dir.join("device")).unwrap();
            }
        };

        mk_iface("tun0", "65534", "unknown", true, false);
        mk_iface("enp3s0", "1", "up", false, true);
        mk_iface("wlan0", "1", "up", false, true);

        let routes = vec![
            DefaultRoute {
                iface: "tun0".into(),
                gateway: Ipv4Addr::new(10, 8, 0, 1),
                metric: 50,
            },
            DefaultRoute {
                iface: "enp3s0".into(),
                gateway: Ipv4Addr::new(192, 168, 1, 1),
                metric: 100,
            },
            DefaultRoute {
                iface: "wlan0".into(),
                gateway: Ipv4Addr::new(192, 168, 43, 1),
                metric: 600,
            },
        ];
        let mask24 = Ipv4Addr::new(255, 255, 255, 0);
        let raw = vec![
            ("tun0".into(), Ipv4Addr::new(10, 8, 0, 2), mask24),
            ("enp3s0".into(), Ipv4Addr::new(192, 168, 1, 10), mask24),
            ("wlan0".into(), Ipv4Addr::new(192, 168, 43, 100), mask24),
        ];

        assert_eq!(
            select_default_gateway_from(
                &routes,
                Some(Ipv4Addr::new(192, 168, 43, 100)),
                raw.clone(),
                &root
            ),
            Some((
                Ipv4Addr::new(192, 168, 43, 100),
                Ipv4Addr::new(192, 168, 43, 1)
            ))
        );
        assert_eq!(
            select_default_gateway_from(&routes, None, raw, &root),
            Some((
                Ipv4Addr::new(192, 168, 1, 10),
                Ipv4Addr::new(192, 168, 1, 1)
            ))
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
