//! Wi-Fi Direct capability flags and cross-platform Client (GC) / Server (GO) upgrade staging.
use super::{
    ConnectOptions, CoreEvent, SessionShared, SessionState,
    device::{build_physical_sync, build_physical_sync_reply},
    logical::LogicalChannel,
};
use crate::{
    account::Account,
    net::LanAdapter,
    sys::p2p::{self, P2pLease},
    transport::link::{IpLink, Link, LinkKind},
};
use anyhow::{Context, Result, ensure};
use hyperclix_proto::{
    aes_encrypt,
    messages::{
        lyra::{LogicalBody, LogicalEnvelope},
        upgrade::{self, UpgradeMedium, UpgradeOffer},
    },
    wire::lyra,
};
use prost::Message as _;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// Wi-Fi Direct upgrades cover GO startup, full-band scanning, WPA2 retries, and KCP sync.
pub(super) const UPGRADE_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn upgrade_timeout(base: Duration) -> Duration {
    base.max(UPGRADE_TIMEOUT)
}

/// Wi-Fi Direct capability flags announced in `PhysicalDevice.wifi_proto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiCapabilities(pub u32);

impl WifiCapabilities {
    const SUPPORT_P2P_STATION_COEXIST: u32 = 1 << 6;
    const SUPPORT_P2P: u32 = 1 << 11;
    const SUPPORT_BAND_5G: u32 = 1 << 12;
    const SUPPORT_GO: u32 = 1 << 21;
    const SUPPORT_GC: u32 = 1 << 22;

    /// Linux GC-only role (joins phone GO via `hyperclix-p2pd`).
    pub const GC_ONLY: Self = Self(
        Self::SUPPORT_P2P_STATION_COEXIST
            | Self::SUPPORT_P2P
            | Self::SUPPORT_BAND_5G
            | Self::SUPPORT_GC,
    );
    /// Windows Autonomous GO role (hosts concurrent `Microsoft Wi-Fi Direct Virtual Adapter`).
    pub const GO_ONLY: Self = Self((1 << 0) | (1 << 2) | (1 << 4) | (1 << 10) | (1 << 12));

    #[cfg(target_os = "linux")]
    pub const LOCAL: Self = Self::GC_ONLY;

    #[cfg(target_os = "windows")]
    pub const LOCAL: Self = Self::GO_ONLY;

    /// Select Linux P2P GC capability flags from the probed adapter hardware.
    /// Single-managed + P2P-client radios (e.g. Intel `iwlwifi`) advertise `SUPPORT_GO`
    /// and omit `SUPPORT_BAND_5G` when all non-DFS 5 GHz P2P channels carry `NO_IR`.
    pub fn p2p_gc_for_hardware(info: &crate::sys::wifi::WifiConcurrencyInfo) -> Self {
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
        Self(flags)
    }

    /// Wi-Fi Direct flags for this platform when the selected radio is used.
    pub fn from_probe(info: &crate::sys::wifi::WifiConcurrencyInfo) -> Self {
        if Self::LOCAL == Self::GC_ONLY {
            Self::p2p_gc_for_hardware(info)
        } else {
            Self::LOCAL
        }
    }

    pub(super) async fn resolve_local(wifi_adapter: Option<&str>) -> Self {
        #[cfg(target_os = "linux")]
        if let Some(station) = wifi_adapter
            && let Ok(info) = crate::sys::wifi::probe_wifi_concurrency(station).await
        {
            let caps = Self::from_probe(&info);
            tracing::info!(
                station,
                caps = format_args!("0x{:08x}", caps.0),
                five_ghz_no_ir = info.five_ghz_no_ir,
                "resolved Linux P2P Wi-Fi capabilities"
            );
            return caps;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = wifi_adapter;
        Self::LOCAL
    }

    pub fn encode(self) -> Vec<u8> {
        lyra::WifiCapabilities {
            flags: Some(self.0),
        }
        .encode_to_vec()
    }
}

/// Join the peer's upgrade endpoint: LAN on any platform, or P2P GC on Linux.
async fn join_upgrade_link(
    station: &str,
    lan_adapter_id: Option<&str>,
    offer: &UpgradeOffer,
    timeout: Duration,
) -> Result<(Option<P2pLease>, Link)> {
    let wifi = &offer.wifi;
    if !offer.medium.is_p2p() {
        let id = lan_adapter_id.context("no LAN adapter selected")?;
        let adapter = LanAdapter::resolve(id).await?;
        let link = Link::open_ip(IpLink::lan(adapter, wifi.kcp_ip), wifi.kcp_port).await?;
        return Ok((None, link));
    }
    #[cfg(target_os = "linux")]
    {
        let lease = p2p::join_group(p2p::P2pJoinRequest {
            station: station.to_owned(),
            ssid: wifi.ssid.clone(),
            password: wifi.password.clone(),
            client_ip: wifi.client_ip,
            peer_ip: wifi.kcp_ip,
            timeout,
        })
        .await?;
        let path = IpLink {
            kind: LinkKind::Direct,
            hotspot_client: false,
            local_ip: lease.local_ip(),
            peer_ip: lease.peer_ip().unwrap_or(wifi.kcp_ip),
            bind_target: lease.bind_target(),
        };
        match Link::open_ip(path, wifi.kcp_port).await {
            Ok(link) => Ok((Some(lease), link)),
            Err(err) => {
                let _ = lease.leave().await;
                Err(err)
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = (station, timeout);
        anyhow::bail!(
            "peer offered P2P GO mode (ssid={}), which is unsupported on Windows (PC must act as GO)",
            wifi.ssid
        )
    }
}

pub(super) enum UpgradeOutcome {
    Joined {
        full: u32,
        result: Result<StagingLink>,
    },
    Prepared {
        request: UpgradeRequest,
        result: Result<PreparedUpgrade>,
    },
}

impl UpgradeOutcome {
    async fn deliver(self, tx: mpsc::Sender<Self>) {
        if let Err(error) = tx.send(self).await {
            error.0.discard().await;
        }
    }

    pub(super) async fn discard(self) {
        let staging = match self {
            Self::Joined { result, .. } => result.ok(),
            Self::Prepared { result, .. } => result.ok().and_then(|prepared| prepared.staging),
        };
        if let Some(stale) = staging {
            stale.close().await;
        }
    }
}

pub(super) enum UpgradeRequest {
    Outbound(oneshot::Sender<Result<()>>),
    Inbound { full: u32, user_data: Vec<u8> },
}

pub(super) struct PreparedUpgrade {
    pub adapter: p2p::P2pAdapterInfo,
    pub frame: Vec<u8>,
    pub staging: Option<StagingLink>,
}

impl PreparedUpgrade {
    pub(super) fn client(adapter: p2p::P2pAdapterInfo) -> Self {
        let frame = upgrade::query(&adapter.device_address, UpgradeMedium::P2p);
        Self {
            adapter,
            frame,
            staging: None,
        }
    }
}

impl UpgradeRequest {
    pub(super) fn prepare(
        self,
        station: String,
        timeout: Duration,
        peer_query: Option<upgrade::ServerQueryInfo>,
        tx: mpsc::Sender<UpgradeOutcome>,
    ) {
        tokio::spawn(async move {
            let result = self
                .prepare_group(&station, timeout, peer_query.as_ref())
                .await;
            UpgradeOutcome::Prepared {
                request: self,
                result,
            }
            .deliver(tx)
            .await;
        });
    }

    async fn prepare_group(
        &self,
        station: &str,
        timeout: Duration,
        peer_query: Option<&upgrade::ServerQueryInfo>,
    ) -> Result<PreparedUpgrade> {
        let (adapter, group) = p2p::prepare_group(station, timeout).await?;
        let Some(group) = group else {
            return Ok(PreparedUpgrade::client(adapter));
        };
        let (full, outbound) = match self {
            Self::Outbound(_) => (0, true),
            Self::Inbound { full, .. } => (*full, false),
        };
        let (staging, frame) = host_group(full, outbound, group, peer_query).await?;
        Ok(PreparedUpgrade {
            adapter,
            frame,
            staging: Some(staging),
        })
    }
}

/// Active auxiliary physical link (e.g. phone-initiated P2P link for MiShare) that coexists with primary.
pub(super) struct SecondaryLink {
    pub link: Link,
    pub lease: Option<P2pLease>,
    pub peer_port: u16,
}

impl SecondaryLink {
    pub(super) fn promote_to_primary(
        self,
        primary: &mut Link,
        active_lease: &mut Option<P2pLease>,
        shared: &SessionShared,
    ) -> Result<()> {
        let path = self
            .link
            .ip()
            .context("upgraded link has no IP endpoint")?
            .clone();
        ensure!(
            !path.peer_ip.is_unspecified(),
            "upgraded link has not learned peer IPv4"
        );
        let peer_port = self.link.peer_port().unwrap_or(self.peer_port);
        let local_port = self.link.local_port();
        let old_link = std::mem::replace(primary, self.link);
        let old_lease = std::mem::replace(active_lease, self.lease);
        tokio::spawn(close_link(old_link, old_lease));
        shared.update(|s| {
            s.link_kind = path.kind;
            s.bind_target = Some(path.bind_target);
            s.local_ip = Some(path.local_ip);
            s.local_port = local_port;
            s.peer_ip = Some(path.peer_ip);
            s.peer_port = (peer_port != 0).then_some(peer_port);
            s.state = SessionState::Ready;
        });
        let _ = shared.events.send(CoreEvent::LinkChanged {
            session_id: shared.id.clone(),
            link_kind: path.kind,
            local_ip: Some(path.local_ip),
            peer_ip: Some(path.peer_ip),
        });
        Ok(())
    }

    pub(super) async fn close(self) {
        close_link(self.link, self.lease).await;
    }
}

pub(super) enum StagingRole {
    /// Local host joins the peer's endpoint (Linux P2P GC or LAN upgrade).
    Client {
        server_id: Vec<u8>,
        device_addr: String,
    },
    /// Local host acts as P2P Autonomous GO and awaits the peer's `PhysicalSync` + `ClientIntroduction`.
    Server {
        server_id: Vec<u8>,
        offer_frame: Vec<u8>,
    },
}

/// Keep the candidate and its lease together until authenticated introduction completes the swap.
pub(super) struct StagingLink {
    pub full: u32,
    pub link: Link,
    pub lease: Option<P2pLease>,
    pub medium: UpgradeMedium,
    pub role: StagingRole,
    pub peer_port: u16,
    pub outbound: bool,
}

impl StagingLink {
    pub(super) fn join(
        ch: &LogicalChannel,
        opts: &ConnectOptions,
        offer: UpgradeOffer,
        timeout: Duration,
        tx: mpsc::Sender<UpgradeOutcome>,
    ) -> Result<()> {
        let info = ch
            .upgrade_ctx
            .clone()
            .context("received upgrade offer without upgrade context")?;
        let (full, outbound) = (ch.full, ch.outbound);
        let lan = opts.lan_adapter_id.clone();
        tokio::spawn(async move {
            let result = join_upgrade_link(&info.station, lan.as_deref(), &offer, timeout)
                .await
                .map(|(lease, link)| Self {
                    full,
                    link,
                    lease,
                    medium: offer.medium,
                    role: StagingRole::Client {
                        server_id: offer.server_id,
                        device_addr: info.device_address,
                    },
                    peer_port: offer.wifi.kcp_port,
                    outbound,
                });
            UpgradeOutcome::Joined { full, result }.deliver(tx).await;
        });
        Ok(())
    }

    pub(super) fn sync(
        &mut self,
        account: &Account,
        opts: &ConnectOptions,
        wifi_caps: WifiCapabilities,
    ) -> Result<()> {
        let frame = build_physical_sync(account, opts, wifi_caps, self.link.medium());
        self.link.queue(&frame.encode())
    }

    pub(super) fn respond_sync(
        &mut self,
        account: &Account,
        opts: &ConnectOptions,
        wifi_caps: WifiCapabilities,
    ) -> Result<()> {
        ensure!(
            matches!(self.role, StagingRole::Server { .. }),
            "received PhysicalSync on client staging link"
        );
        let frame = build_physical_sync_reply(account, opts, wifi_caps, self.link.medium());
        self.link.queue(&frame.encode())
    }

    pub(super) fn introduce(&mut self, account: &Account, channel: &LogicalChannel) -> Result<()> {
        let StagingRole::Client {
            server_id,
            device_addr,
        } = &self.role
        else {
            anyhow::bail!("received PhysicalSyncReply on server staging link");
        };
        let intro = upgrade::introduction(
            account.short_id().as_bytes(),
            server_id,
            device_addr,
            self.medium,
        );
        let body = if self.outbound {
            LogicalBody::Ack {
                status_code: Some(0),
                user_data: Vec::new(),
                tunnel_port: self
                    .medium
                    .is_p2p()
                    .then(|| self.link.local_port())
                    .flatten(),
                upgrade: Some(intro),
            }
        } else {
            LogicalBody::Upgrade(intro)
        };
        let env = LogicalEnvelope {
            local: channel.local,
            remote: 0,
            full: self.full,
            encrypted: true,
            body: aes_encrypt(channel.key()?, &body.encode_inner())?,
        };
        self.link.queue(&env.encode())
    }

    pub(super) fn ack_introduction(
        &mut self,
        channel: &LogicalChannel,
        peer_slot: u8,
    ) -> Result<()> {
        let remote = if peer_slot != 0 {
            peer_slot
        } else {
            channel.remote
        };
        let body = LogicalBody::Upgrade(upgrade::client_introduction_ack());
        let env = LogicalEnvelope {
            local: channel.local,
            remote,
            full: self.full,
            encrypted: true,
            body: aes_encrypt(channel.key()?, &body.encode_inner())?,
        };
        self.link.queue(&env.encode())
    }

    pub(super) fn into_secondary(self) -> SecondaryLink {
        let peer_port = self.link.peer_port().unwrap_or(self.peer_port);
        SecondaryLink {
            link: self.link,
            lease: self.lease,
            peer_port,
        }
    }

    pub(super) fn activate(
        self,
        primary: &mut Link,
        active_lease: &mut Option<P2pLease>,
        shared: &SessionShared,
    ) -> Result<()> {
        self.into_secondary()
            .promote_to_primary(primary, active_lease, shared)
    }

    pub(super) async fn close(self) {
        close_link(self.link, self.lease).await;
    }
}

async fn host_group(
    full: u32,
    outbound: bool,
    go: p2p::P2pGoLease,
    peer_query: Option<&upgrade::ServerQueryInfo>,
) -> Result<(StagingLink, Vec<u8>)> {
    let path = IpLink {
        kind: LinkKind::Direct,
        hotspot_client: false,
        local_ip: go.local_ip,
        peer_ip: std::net::Ipv4Addr::UNSPECIFIED,
        bind_target: go.bind_target,
    };
    let (link, kcp_port) = match Link::listen_ip(path).await {
        Ok(pair) => pair,
        Err(err) => {
            let _ = go.lease.leave().await;
            return Err(err);
        }
    };
    let server_id = uuid::Uuid::new_v4().simple().to_string().as_bytes()[..16].to_vec();
    let role_pair_types = peer_query.and_then(|q| q.role_pair_types).or(Some(32));
    let role_pair = peer_query.and_then(upgrade::select_go_role_pair);
    tracing::debug!(
        full,
        outbound,
        local_ip = %go.local_ip,
        kcp_port,
        ?role_pair_types,
        "built GO ServerAvailable offer"
    );
    let offer_frame = upgrade::server_available(&upgrade::ServerOffer {
        server_id: server_id.clone(),
        ssid: go.ssid,
        password: go.password,
        channel: 0,
        kcp_ip: go.local_ip,
        kcp_port,
        server_mac: String::new(),
        role_pair_types,
        role_pair,
    });
    let staging = StagingLink {
        full,
        link,
        lease: Some(go.lease),
        medium: UpgradeMedium::P2p,
        role: StagingRole::Server {
            server_id,
            offer_frame: offer_frame.clone(),
        },
        peer_port: 0,
        outbound,
    };
    Ok((staging, offer_frame))
}

pub(super) async fn close_link(link: Link, lease: Option<P2pLease>) {
    let _ = link.close().await;
    if let Some(lease) = lease {
        let _ = lease.leave().await;
    }
}

#[cfg(test)]
mod tests {
    use super::WifiCapabilities;
    use crate::sys::wifi::WifiConcurrencyInfo;

    #[test]
    fn p2p_gc_capabilities_adapt_for_p2pcl_and_5ghz_no_ir() {
        let multi = WifiConcurrencyInfo {
            max_managed_concurrent: 2,
            max_channels: 2,
            supports_concurrent_p2p: true,
            five_ghz_no_ir: true,
            detail: String::new(),
        };
        assert_eq!(
            WifiCapabilities::p2p_gc_for_hardware(&multi),
            WifiCapabilities::GC_ONLY
        );

        let p2pcl_5g = WifiConcurrencyInfo {
            max_managed_concurrent: 1,
            max_channels: 2,
            supports_concurrent_p2p: true,
            five_ghz_no_ir: false,
            detail: String::new(),
        };
        assert_eq!(
            WifiCapabilities::p2p_gc_for_hardware(&p2pcl_5g).0,
            0x0060_1840
        );

        let p2pcl_no_ir = WifiConcurrencyInfo {
            five_ghz_no_ir: true,
            ..p2pcl_5g
        };
        assert_eq!(
            WifiCapabilities::p2p_gc_for_hardware(&p2pcl_no_ir).0,
            0x0060_0840
        );
    }
}
