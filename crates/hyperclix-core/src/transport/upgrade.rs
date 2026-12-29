//! Authenticated Lyra medium negotiation (GC-only role; credentials stay in memory).
use crate::Result;
use crate::protocol::messages::upgrade::{self, UpgradeMedium, UpgradeOffer};
use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{fmt, net::Ipv4Addr, path::PathBuf, process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// Target medium requested when upgrading an authenticated session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpgradeTarget {
    P2p,
}

impl UpgradeTarget {
    fn medium(self) -> UpgradeMedium {
        match self {
            Self::P2p => UpgradeMedium::P2p,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum P2pRole {
    GroupClient,
    GroupOwner,
}

#[derive(Serialize)]
struct HelperRequest<'a> {
    station: &'a str,
    ssid: &'a str,
    password: &'a str,
    client_ip: Option<Ipv4Addr>,
    timeout_ms: u64,
}

#[derive(Deserialize)]
struct HelperResponse {
    ok: bool,
    interface: Option<String>,
    local_ip: Option<Ipv4Addr>,
    error: Option<String>,
}

/// Active concurrent P2P GC group handle backed by `hyperclix-p2pd`
/// (System D-Bus `xyz.zeroform.HyperClix.P2P` when installed, or `--stdio` + `pkexec` fallback)
/// running on an isolated `hcp2pN` virtual interface.
enum DirectBackend {
    Daemon {
        connection: zbus::Connection,
        lease_id: String,
    },
    Stdio {
        stdin: Option<tokio::process::ChildStdin>,
        child: tokio::process::Child,
    },
}

pub(crate) struct DirectGroup {
    interface: String,
    backend: Option<DirectBackend>,
}

impl DirectGroup {
    pub(crate) fn interface(&self) -> &str {
        &self.interface
    }

    pub(crate) async fn close(mut self) -> Result<()> {
        match self.backend.take() {
            Some(DirectBackend::Daemon {
                connection,
                lease_id,
            }) => {
                if let Ok(proxy) = zbus::Proxy::new(
                    &connection,
                    crate::ipc::P2P_BUS_NAME,
                    crate::ipc::P2P_OBJECT_PATH,
                    crate::ipc::P2P_INTERFACE,
                )
                .await
                {
                    let _: zbus::Result<()> = proxy.call("Leave", &(lease_id.as_str(),)).await;
                }
                tracing::info!(
                    "[direct] concurrent P2P GC interface {} released via hyperclix-p2pd",
                    self.interface
                );
            }
            Some(DirectBackend::Stdio {
                mut stdin,
                mut child,
            }) => {
                if let Some(mut s) = stdin.take() {
                    let _ = s.write_all(b"close\n").await;
                    let _ = s.flush().await;
                    drop(s);
                }
                match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                    Ok(Ok(_)) => {
                        tracing::info!(
                            "[direct] concurrent P2P GC interface {} released",
                            self.interface
                        );
                    }
                    _ => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                    }
                }
            }
            None => {}
        }
        Ok(())
    }
}

impl Drop for DirectGroup {
    fn drop(&mut self) {
        // Dropping Daemon closes its zbus::Connection, triggering NameOwnerChanged cleanup
        // in hyperclix-p2pd. Dropping Stdio closes stdin EOF, tearing down --stdio immediately.
        drop(self.backend.take());
    }
}

/// 28-bit Wi-Fi capability bitmask (`fixed32` little-endian) advertised in
/// physical sync frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiCapabilities {
    flags: u32,
}

impl WifiCapabilities {
    const SUPPORT_P2P_STATION_COEXIST: u32 = 1 << 6;
    const SUPPORT_P2P: u32 = 1 << 11;
    const SUPPORT_BAND_5G: u32 = 1 << 12;
    const SUPPORT_GO: u32 = 1 << 21;
    const SUPPORT_GC: u32 = 1 << 22;

    /// GC-only P2P capability (`0x0040_1840`): `SUPPORT_P2P | SUPPORT_GC |
    /// SUPPORT_P2P_STATION_COEXIST | SUPPORT_BAND_5G` (omitting `SUPPORT_GO`)
    /// so role negotiation selects `Phone = GO, PC = GC`.
    pub const fn p2p_gc() -> Self {
        Self {
            flags: Self::SUPPORT_P2P
                | Self::SUPPORT_GC
                | Self::SUPPORT_P2P_STATION_COEXIST
                | Self::SUPPORT_BAND_5G,
        }
    }

    pub fn p2p_gc_for_hardware(info: &crate::WifiConcurrencyInfo) -> Self {
        let mut flags = Self::SUPPORT_P2P | Self::SUPPORT_GC | Self::SUPPORT_P2P_STATION_COEXIST;
        let is_p2pcl = info.max_managed_concurrent < 2 && info.supports_concurrent_p2p;
        let advertise_go = match std::env::var("HYPERCLIX_P2P_ADVERTISE_GO").as_deref() {
            Ok("1") => true,
            Ok("0") => false,
            _ => is_p2pcl,
        };
        let disable_5g = match std::env::var("HYPERCLIX_P2P_NO_5G").as_deref() {
            Ok("1") => true,
            Ok("0") => false,
            _ => is_p2pcl && info.five_ghz_no_ir,
        };
        if !disable_5g {
            flags |= Self::SUPPORT_BAND_5G;
        }
        if advertise_go {
            flags |= Self::SUPPORT_GO;
        }
        Self { flags }
    }

    /// Reports whether these capability flags permit the P2P GC role.
    pub(crate) const fn supports_gc(self) -> bool {
        let has_gc = (self.flags & Self::SUPPORT_GC) != 0;
        let has_go = (self.flags & Self::SUPPORT_GO) != 0;
        let has_p2p = (self.flags & Self::SUPPORT_P2P) != 0;
        let legacy = !has_gc && has_p2p;
        if legacy { !has_go } else { has_gc }
    }

    pub(crate) fn physical_proto(self) -> Vec<u8> {
        use crate::protocol::wire::lyra as pb;
        use prost::Message as _;

        // Encoded as fixed32 in the wire schema.
        pb::WifiCapabilities {
            flags: Some(self.flags),
        }
        .encode_to_vec()
    }
}

/// The phone's P2P/LAN group configuration received over the authenticated
/// logical channel. Debug deliberately omits network identity and credentials.
pub(crate) struct WifiGroup {
    pub(crate) medium: UpgradeMedium,
    pub(crate) ssid: String,
    pub(crate) password: String,
    pub(crate) client_ip: Option<Ipv4Addr>,
    pub endpoint: std::net::SocketAddrV4,
    pub channel: u32,
    pub(crate) server_id: Vec<u8>,
    pub(crate) server_mac: String,
    pub role: P2pRole,
}

impl fmt::Debug for WifiGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WifiGroup")
            .field("channel", &self.channel)
            .field("role", &self.role)
            .field("has_static_ip", &self.client_ip.is_some())
            .field(
                "has_credentials",
                &(!self.ssid.is_empty() && !self.password.is_empty()),
            )
            .finish_non_exhaustive()
    }
}

/// Linux participates as P2P GC / phone GO (role pair 1).
#[derive(Clone, Debug)]
pub struct UpgradeClient {
    station: String,
    address: String,
    capabilities: WifiCapabilities,
}

impl UpgradeClient {
    pub async fn new(interface: &str) -> Result<Self> {
        let station = interface
            .strip_prefix("p2p-dev-")
            .unwrap_or(interface)
            .to_owned();
        let phy_path = format!("/sys/class/net/{station}/phy80211");
        ensure!(
            !station.is_empty()
                && !station.contains('/')
                && tokio::fs::try_exists(&phy_path).await.unwrap_or(false),
            "wireless interface {station} does not exist or is not an 802.11 device"
        );
        let address = p2p_device_address(&station).await?;
        let probe_station = station.clone();
        let info =
            tokio::task::spawn_blocking(move || crate::probe_wifi_concurrency(&[probe_station]))
                .await
                .unwrap_or_else(|_| crate::WifiConcurrencyInfo {
                    max_managed_concurrent: 1,
                    max_channels: 1,
                    supports_concurrent_p2p: false,
                    five_ghz_no_ir: false,
                    detail: String::new(),
                });
        let capabilities = WifiCapabilities::p2p_gc_for_hardware(&info);
        tracing::info!(
            "[direct] Linux P2P GC client prepared: station={station} p2p_addr={address} caps=0x{:08x} five_ghz_no_ir={}",
            capabilities.flags,
            info.five_ghz_no_ir
        );
        Ok(Self {
            station,
            address,
            capabilities,
        })
    }

    pub fn capabilities(&self) -> WifiCapabilities {
        self.capabilities
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    pub(crate) fn query(&self, target: UpgradeTarget) -> Vec<u8> {
        upgrade::query(&self.address, target.medium())
    }

    /// Resolve the local IPv4 for LAN upgrade or join the phone's P2P GO on an
    /// isolated concurrent `hcp2pN` virtual interface via `hyperclix-p2pd`.
    pub(crate) async fn join_group(
        &self,
        group: &WifiGroup,
        timeout: Duration,
    ) -> Result<(Option<DirectGroup>, Ipv4Addr)> {
        if !group.medium.is_p2p() {
            let local_ip = crate::discovery::find_local_ip_in_subnet(*group.endpoint.ip(), None)
                .ok()
                .flatten()
                .or_else(|| {
                    crate::discovery::interfaces()
                        .ok()?
                        .into_iter()
                        .find(|item| item.name == self.station)
                        .map(|item| item.address)
                })
                .with_context(|| {
                    format!(
                        "no LAN IPv4 matching {} or {}",
                        group.endpoint.ip(),
                        self.station
                    )
                })?;
            tracing::info!(
                "[direct] link=lan authenticated LAN upgrade: local={} endpoint={}",
                local_ip,
                group.endpoint
            );
            return Ok((None, local_ip));
        }
        ensure!(
            group.role == P2pRole::GroupClient,
            "phone selected p2p_role_pair requiring PC as GO, but only PC as GC is currently supported"
        );
        tracing::info!(
            "[direct] link=direct joining phone P2P GO on concurrent VIF: station={} channel={} server_mac={} static_ip={:?}",
            self.station,
            group.channel,
            group.server_mac,
            group.client_ip,
        );
        let timeout_ms = timeout.as_millis().clamp(5_000, 60_000) as u64;
        // Prefer installed non-root System D-Bus service `xyz.zeroform.HyperClix.P2P`.
        match try_join_via_daemon(
            &self.station,
            &group.ssid,
            &group.password,
            group.client_ip,
            timeout_ms,
        )
        .await
        {
            DaemonJoinOutcome::Joined(direct, local_ip) => {
                tracing::info!(
                    "[direct] link=direct concurrent P2P GC ready via hyperclix-p2pd: vif={} local_ip={local_ip} endpoint={}",
                    direct.interface,
                    group.endpoint
                );
                return Ok((Some(*direct), local_ip));
            }
            DaemonJoinOutcome::Error(error) => return Err(error),
            DaemonJoinOutcome::Unavailable(reason) => {
                #[cfg(feature = "flatpak")]
                if hyperclix_ipc::flatpak::is_sandboxed() {
                    bail!(
                        "Wi-Fi Direct requires the optional host hyperclix-p2pd service ({}): {reason}",
                        crate::ipc::P2P_BUS_NAME
                    );
                }
                tracing::info!(
                    "[direct] System D-Bus {} unavailable ({reason}); falling back to hyperclix-p2pd --stdio",
                    crate::ipc::P2P_BUS_NAME
                );
            }
        }

        let helper = resolve_helper_path();
        let is_root = unsafe { libc::geteuid() } == 0;
        let mut command = if is_root {
            let mut cmd = tokio::process::Command::new(&helper);
            cmd.arg("--stdio");
            cmd
        } else {
            let mut cmd = tokio::process::Command::new("pkexec");
            cmd.arg(&helper).arg("--stdio");
            cmd
        };
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().with_context(|| {
            if is_root {
                format!("spawn P2P concurrent join helper {}", helper.display())
            } else {
                format!(
                    "spawn P2P concurrent join helper via pkexec {}",
                    helper.display()
                )
            }
        })?;
        let mut stdin = child.stdin.take().context("failed to open helper stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("failed to open helper stdout")?;
        let mut stderr = child.stderr.take();

        let req = HelperRequest {
            station: &self.station,
            ssid: &group.ssid,
            password: &group.password,
            client_ip: group.client_ip,
            timeout_ms,
        };
        let mut payload = serde_json::to_string(&req)?;
        payload.push('\n');
        stdin
            .write_all(payload.as_bytes())
            .await
            .context("send P2P join parameters to helper")?;
        stdin.flush().await?;

        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let read = tokio::time::timeout(
            timeout + Duration::from_secs(5),
            reader.read_line(&mut line),
        )
        .await
        .context("timed out waiting for P2P concurrent join helper response")?
        .context("failed to read P2P concurrent join helper response")?;
        if read == 0 {
            let mut err_text = String::new();
            if let Some(ref mut err) = stderr {
                let _ = err.read_to_string(&mut err_text).await;
            }
            let status = child.wait().await.ok();
            let detail = err_text.trim();
            if detail.is_empty() {
                bail!(
                    "P2P concurrent join helper exited ({status:?}, authorization may have been cancelled)"
                );
            }
            bail!("P2P concurrent join helper failed: {detail}");
        }
        let resp: HelperResponse = serde_json::from_str(&line)
            .context("failed to parse P2P concurrent join helper response")?;
        if !resp.ok {
            let _ = child.wait().await;
            bail!(
                "{}",
                resp.error
                    .unwrap_or_else(|| "P2P concurrent join failed (unknown error)".into())
            );
        }
        let interface = resp
            .interface
            .context("helper did not return virtual interface name")?;
        let local_ip = resp.local_ip.context("helper did not return P2P IPv4")?;
        tracing::info!(
            "[direct] link=direct concurrent P2P GC ready: vif={interface} local_ip={local_ip} endpoint={}",
            group.endpoint
        );
        Ok((
            Some(DirectGroup {
                interface,
                backend: Some(DirectBackend::Stdio {
                    stdin: Some(stdin),
                    child,
                }),
            }),
            local_ip,
        ))
    }

    pub(crate) fn server_available(frame: &[u8]) -> Result<Option<WifiGroup>> {
        let Some(offer) = UpgradeOffer::decode(frame)? else {
            return Ok(None);
        };
        let role = if offer.medium.is_p2p() {
            match offer.role_pair {
                // 1 gc:go and 5 sta:go both put this side in the GC/STA role.
                Some(1 | 5) => P2pRole::GroupClient,
                // 2 gc-sta:go-ap and 6 sta:go-ap put this side in the GO role.
                Some(2 | 6) => P2pRole::GroupOwner,
                Some(other) => {
                    bail!("phone selected unsupported P2P role pair {other}")
                }
                // Older phones omit the optional role-pair list and expect the default GC role.
                None => P2pRole::GroupClient,
            }
        } else {
            P2pRole::GroupClient
        };
        tracing::info!(
            "[direct] authenticated upgrade offer: medium={:?} role_pair={:?} role={:?} channel={} static_ip={}",
            offer.medium,
            offer.role_pair,
            role,
            offer.wifi.channel,
            offer.wifi.client_ip.is_some()
        );
        Ok(Some(WifiGroup {
            medium: offer.medium,
            ssid: offer.wifi.ssid,
            password: offer.wifi.password,
            client_ip: offer.wifi.client_ip,
            endpoint: std::net::SocketAddrV4::new(offer.wifi.kcp_ip, offer.wifi.kcp_port),
            channel: offer.wifi.channel,
            server_id: offer.server_id,
            server_mac: offer.wifi.server_mac,
            role,
        }))
    }

    pub(crate) fn introduction(&self, device_id: &[u8], group: &WifiGroup) -> Vec<u8> {
        upgrade::introduction(device_id, &group.server_id, &self.address, group.medium)
    }
}

enum DaemonJoinOutcome {
    Joined(Box<DirectGroup>, Ipv4Addr),
    Unavailable(String),
    Error(anyhow::Error),
}

async fn try_join_via_daemon(
    station: &str,
    ssid: &str,
    password: &str,
    client_ip: Option<Ipv4Addr>,
    timeout_ms: u64,
) -> DaemonJoinOutcome {
    let connection = match zbus::Connection::system().await {
        Ok(conn) => conn,
        Err(err) => return DaemonJoinOutcome::Unavailable(err.to_string()),
    };
    let proxy = match zbus::Proxy::new(
        &connection,
        crate::ipc::P2P_BUS_NAME,
        crate::ipc::P2P_OBJECT_PATH,
        crate::ipc::P2P_INTERFACE,
    )
    .await
    {
        Ok(proxy) => proxy,
        Err(err) => return DaemonJoinOutcome::Unavailable(err.to_string()),
    };
    let ip_arg = client_ip.map(|ip| ip.to_string()).unwrap_or_default();
    match proxy
        .call::<_, _, (String, String, String)>(
            "Join",
            &(station, ssid, password, ip_arg.as_str(), timeout_ms),
        )
        .await
    {
        Ok((lease_id, interface, local_ip_str)) => match local_ip_str.parse::<Ipv4Addr>() {
            Ok(local_ip) => DaemonJoinOutcome::Joined(
                Box::new(DirectGroup {
                    interface,
                    backend: Some(DirectBackend::Daemon {
                        connection,
                        lease_id,
                    }),
                }),
                local_ip,
            ),
            Err(err) => DaemonJoinOutcome::Error(anyhow::anyhow!(
                "hyperclix-p2pd returned invalid IPv4 `{local_ip_str}`: {err}"
            )),
        },
        Err(zbus::Error::MethodError(name, detail, _))
            if matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.NameHasNoOwner"
                    | "org.freedesktop.DBus.Error.Spawn.ExecFailed"
                    | "org.freedesktop.DBus.Error.Spawn.FileInvalid"
                    | "org.freedesktop.DBus.Error.Spawn.ServiceNotFound"
            ) =>
        {
            DaemonJoinOutcome::Unavailable(format!(
                "{}: {}",
                name.as_str(),
                detail.as_deref().unwrap_or("")
            ))
        }
        Err(err) => DaemonJoinOutcome::Error(anyhow::anyhow!("hyperclix-p2pd join failed: {err}")),
    }
}

fn resolve_helper_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.with_file_name("hyperclix-p2pd");
        if sibling.is_file() {
            return sibling;
        }
    }
    for dir in [
        "/usr/lib/hyperclix",
        "/usr/libexec",
        "/usr/local/libexec",
        "/usr/bin",
        "/usr/local/bin",
    ] {
        let candidate = PathBuf::from(dir).join("hyperclix-p2pd");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("hyperclix-p2pd")
}

async fn p2p_device_address(station: &str) -> Result<String> {
    for path in [
        format!("/sys/class/net/{station}/phy80211/macaddress"),
        format!("/sys/class/net/{station}/address"),
    ] {
        if let Ok(raw) = tokio::fs::read_to_string(&path).await {
            let mac = raw.trim().to_ascii_lowercase();
            if hyperclix_ipc::mac::is_valid(&mac) {
                return Ok(mac);
            }
        }
    }
    anyhow::bail!("failed to read MAC address of wireless interface {station} from sysfs")
}
