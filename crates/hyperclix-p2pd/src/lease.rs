//! Isolated `hcp2p0..7` interface lease creation and guaranteed teardown.
use crate::{
    dhcp::dhcpv4_acquire,
    eapol,
    net::{
        find_tool, format_mac, netlink_addr_replace, netlink_flush_addrs, netlink_set_link_state,
        parse_mac, pick_vif_mac, pick_vif_name, read_ifindex, run_cmd, runtime_base_dir,
    },
    p2pcl,
    wpa::{unmanage_in_network_manager, wait_wpa_completed, wpa_ctrl_command, write_wpa_conf},
};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    net::Ipv4Addr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::process::{Child, Command};

pub(crate) struct LeaseRequest<'a> {
    pub lease_id: &'a str,
    pub owner: String,
    pub station: &'a str,
    pub ssid: &'a str,
    pub password: &'a str,
    pub client_ip: Option<Ipv4Addr>,
    pub timeout_ms: u64,
}

pub(crate) struct Lease {
    pub owner: String,
    pub vif: String,
    pub ifindex: u32,
    pub local_ip: Ipv4Addr,
    pub run_dir: Option<PathBuf>,
    pub wpa_child: Option<Child>,
    pub p2pcl: bool,
}

impl Lease {
    pub(crate) async fn teardown(&mut self, nl: Option<&rtnetlink::Handle>) {
        teardown_resources(
            nl,
            Some(self.vif.as_str()),
            Some(self.ifindex),
            self.run_dir.as_deref(),
            &mut self.wpa_child,
            self.p2pcl,
        )
        .await;
    }
}

pub(crate) struct CleanupGuard {
    pub vif: Option<String>,
    pub ifindex: Option<u32>,
    pub run_dir: Option<PathBuf>,
    pub wpa_child: Option<Child>,
    pub p2pcl: bool,
}

impl CleanupGuard {
    fn new() -> Self {
        Self {
            vif: None,
            ifindex: None,
            run_dir: None,
            wpa_child: None,
            p2pcl: false,
        }
    }

    async fn cleanup(&mut self, nl: Option<&rtnetlink::Handle>) {
        teardown_resources(
            nl,
            self.vif.as_deref(),
            self.ifindex,
            self.run_dir.as_deref(),
            &mut self.wpa_child,
            self.p2pcl,
        )
        .await;
        self.vif = None;
        self.ifindex = None;
        self.run_dir = None;
    }

    fn into_lease(mut self, owner: String, local_ip: Ipv4Addr) -> Result<Lease> {
        Ok(Lease {
            owner,
            vif: self.vif.take().context("missing vif")?,
            ifindex: self.ifindex.take().context("missing ifindex")?,
            local_ip,
            run_dir: self.run_dir.take(),
            wpa_child: self.wpa_child.take(),
            p2pcl: self.p2pcl,
        })
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        // A cancelled association still owns the child and the temporary interface.
        let mut child = self.wpa_child.take();
        let vif = self.vif.take();
        let ifindex = self.ifindex.take();
        let dir = self.run_dir.take();
        let p2pcl = self.p2pcl;
        if child.is_some() || vif.is_some() || dir.is_some() {
            tokio::spawn(async move {
                teardown_resources(
                    None,
                    vif.as_deref(),
                    ifindex,
                    dir.as_deref(),
                    &mut child,
                    p2pcl,
                )
                .await;
            });
        }
    }
}

async fn teardown_resources(
    nl: Option<&rtnetlink::Handle>,
    vif: Option<&str>,
    ifindex: Option<u32>,
    run_dir: Option<&Path>,
    wpa_child: &mut Option<Child>,
    p2pcl: bool,
) {
    if let (Some(vif), Some(run_dir)) = (vif, run_dir) {
        let ctrl_socket = run_dir.join("ctrl").join(vif);
        let _ = wpa_ctrl_command(&ctrl_socket, run_dir, b"TERMINATE").await;
    }
    if let Some(mut child) = wpa_child.take()
        && !matches!(
            tokio::time::timeout(Duration::from_millis(800), child.wait()).await,
            Ok(Ok(_))
        )
    {
        let _ = child.kill().await;
    }
    if p2pcl && let Some(ifindex) = ifindex {
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut nl_cmd) = p2pcl::Nl80211::open() {
                nl_cmd.disconnect(ifindex);
            }
        })
        .await;
    }
    if let (Some(handle), Some(ifindex)) = (nl, ifindex) {
        let _ = netlink_flush_addrs(handle, ifindex).await;
        let _ = netlink_set_link_state(handle, ifindex, false).await;
    }
    if let Some(vif) = vif
        && let Ok(Ok(iw)) = tokio::task::spawn_blocking(|| find_tool("iw")).await
    {
        let _ = Command::new(iw)
            .args(["dev", vif, "del"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    if let Some(dir) = run_dir {
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}

pub(crate) async fn establish_lease(
    nl: &rtnetlink::Handle,
    req: LeaseRequest<'_>,
) -> Result<Lease> {
    let mut guard = CleanupGuard::new();
    match establish_lease_inner(nl, &mut guard, &req).await {
        Ok(local_ip) => guard.into_lease(req.owner, local_ip),
        Err(error) => {
            guard.cleanup(Some(nl)).await;
            Err(error)
        }
    }
}

fn read_iface_mac(iface: &str) -> Result<[u8; 6]> {
    let raw = fs::read_to_string(format!("/sys/class/net/{iface}/address"))
        .with_context(|| format!("failed to read MAC address for {iface}"))?;
    parse_mac(raw.trim()).context("failed to parse virtual interface MAC address")
}

async fn establish_lease_inner(
    nl: &rtnetlink::Handle,
    guard: &mut CleanupGuard,
    req: &LeaseRequest<'_>,
) -> Result<Ipv4Addr> {
    let timeout = Duration::from_millis(req.timeout_ms.clamp(5_000, 60_000));
    let deadline = Instant::now() + timeout;

    let station = req.station.to_owned();
    let ssid = req.ssid.to_owned();
    let password = req.password.to_owned();
    let (use_p2pcl, vif, iw, pmk) = tokio::task::spawn_blocking(move || -> Result<_> {
        Ok((
            p2pcl::station_needs_p2pcl(&station),
            pick_vif_name()?,
            find_tool("iw")?,
            eapol::wpa2_pmk(&password, &ssid)?,
        ))
    })
    .await??;

    // Firmware assigns its native P2P-client MAC for `__p2pcl`; multi-managed cards
    // use a locally-administered MAC on `type managed` with private `wpa_supplicant`.
    guard.p2pcl = use_p2pcl;
    if use_p2pcl {
        eprintln!(
            "[hyperclix-p2pd] establishing lease on {} via {vif} (mode=__p2pcl)",
            req.station
        );
        run_cmd(
            &iw,
            &[
                "dev",
                req.station,
                "interface",
                "add",
                &vif,
                "type",
                "__p2pcl",
            ],
        )
        .await
    } else {
        let station = req.station.to_owned();
        let mac = tokio::task::spawn_blocking(move || pick_vif_mac(&station)).await??;
        let mac_str = format_mac(mac);
        run_cmd(
            &iw,
            &[
                "dev",
                req.station,
                "interface",
                "add",
                &vif,
                "type",
                "managed",
                "addr",
                &mac_str,
            ],
        )
        .await
    }
    .with_context(|| {
        format!(
            "failed to create concurrent virtual interface {vif} on {}",
            req.station
        )
    })?;
    guard.vif = Some(vif.clone());

    let iface = vif.clone();
    let (ifindex, vif_mac) = tokio::task::spawn_blocking(move || -> Result<_> {
        Ok((read_ifindex(&iface)?, read_iface_mac(&iface)?))
    })
    .await??;
    guard.ifindex = Some(ifindex);

    unmanage_in_network_manager(&vif).await;
    netlink_set_link_state(nl, ifindex, true)
        .await
        .with_context(|| format!("failed to bring up virtual interface {vif} via rtnetlink"))?;

    if use_p2pcl {
        associate_p2pcl(req, &vif, ifindex, vif_mac, &iw, pmk, deadline).await?;
    } else {
        associate_managed_wpa(guard, req, &vif, &pmk, deadline).await?;
    }

    let (local_ip, prefix_len) = if let Some(ip) = req.client_ip {
        (ip, 24u8)
    } else {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "WPA association completed after overall timeout"
        );
        let vif_clone = vif.clone();
        tokio::task::spawn_blocking(move || dhcpv4_acquire(&vif_clone, vif_mac, remaining))
            .await
            .context("DHCPv4 task exited unexpectedly")??
    };

    netlink_addr_replace(nl, ifindex, local_ip, prefix_len)
        .await
        .with_context(|| {
            format!("failed to assign P2P IPv4 {local_ip}/{prefix_len} to {vif} via rtnetlink")
        })?;
    Ok(local_ip)
}

async fn associate_p2pcl(
    req: &LeaseRequest<'_>,
    vif: &str,
    ifindex: u32,
    vif_mac: [u8; 6],
    iw: &Path,
    pmk: [u8; 32],
    deadline: Instant,
) -> Result<()> {
    let ssid = req.ssid.to_owned();
    let station = req.station.to_owned();
    let vif = vif.to_owned();
    let iw = iw.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let (bssid, freq_mhz) = p2pcl::iw_scan_find_bssid(&iw, &station, &vif, &ssid, deadline)?;
        // Open PAE socket BEFORE CONNECT so EAPOL Msg 1/4 arriving right after assoc is caught.
        let pae = eapol::open_pae_socket(ifindex)?;
        let mut nl_cmd = p2pcl::Nl80211::open()?;
        let actual_bssid = nl_cmd.connect_wpa2_psk(
            ifindex,
            &ssid,
            bssid,
            freq_mhz,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        let keys = eapol::complete_4way_handshake(
            &pae,
            actual_bssid,
            vif_mac,
            &pmk,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        nl_cmd.install_ccmp_key(ifindex, actual_bssid, 0, true, &keys.tk, &[0u8; 6])?;
        nl_cmd.install_ccmp_key(
            ifindex,
            actual_bssid,
            keys.gtk_idx,
            false,
            &keys.gtk,
            &keys.gtk_rsc,
        )?;
        nl_cmd.authorize_station(ifindex, actual_bssid);
        Ok(())
    })
    .await
    .context("concurrent __p2pcl join task exited unexpectedly")?
}

async fn associate_managed_wpa(
    guard: &mut CleanupGuard,
    req: &LeaseRequest<'_>,
    vif: &str,
    pmk: &[u8; 32],
    deadline: Instant,
) -> Result<()> {
    let (wpa_supplicant, base_dir) = tokio::task::spawn_blocking(|| -> Result<_> {
        Ok((find_tool("wpa_supplicant")?, runtime_base_dir()?))
    })
    .await??;
    let run_dir = base_dir.join(format!("lease-{}", req.lease_id));
    let _ = tokio::fs::remove_dir_all(&run_dir).await;
    tokio::fs::create_dir_all(&run_dir)
        .await
        .context("failed to create private wpa_supplicant runtime directory")?;
    guard.run_dir = Some(run_dir.clone());
    tokio::fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)).await?;

    let ctrl_dir = run_dir.join("ctrl");
    tokio::fs::create_dir_all(&ctrl_dir)
        .await
        .context("failed to create wpa_supplicant control socket directory")?;
    let conf_path = run_dir.join("wpa.conf");
    write_wpa_conf(&conf_path, &ctrl_dir, req.ssid, pmk).await?;

    let stderr_path = run_dir.join("wpa.stderr");
    let stderr_file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&stderr_path)
        .await
        .context("failed to create wpa_supplicant stderr log file")?;
    tokio::fs::set_permissions(&stderr_path, fs::Permissions::from_mode(0o600)).await?;

    guard.wpa_child = Some(
        Command::new(&wpa_supplicant)
            .args([
                "-D",
                "nl80211",
                "-i",
                vif,
                "-c",
                &conf_path.to_string_lossy(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file.into_std().await))
            .kill_on_drop(true)
            .spawn()
            .context("failed to spawn private wpa_supplicant")?,
    );
    wait_wpa_completed(
        &mut guard.wpa_child,
        &run_dir,
        &ctrl_dir,
        &stderr_path,
        vif,
        deadline,
    )
    .await
}

#[cfg(test)]
#[tokio::test]
async fn normal_and_cancelled_leases_remove_their_runtime_directories() -> Result<()> {
    for cancel in [false, true] {
        let dir = std::env::temp_dir().join(format!("hc-lease-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&dir).await?;
        let mut guard = CleanupGuard::new();
        guard.run_dir = Some(dir.clone());
        if !cancel {
            guard.cleanup(None).await;
            assert!(!tokio::fs::try_exists(&dir).await?);
        }
        drop(guard);
        tokio::time::timeout(Duration::from_secs(2), async {
            while tokio::fs::try_exists(&dir).await.unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
    }
    Ok(())
}
