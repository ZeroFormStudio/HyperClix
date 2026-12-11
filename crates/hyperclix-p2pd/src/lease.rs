//! Isolated `hcp2p0..7` interface lease creation and guaranteed teardown.
use crate::{
    dhcp::dhcpv4_acquire,
    net::{
        find_tool, find_wpa_supplicant, netlink_addr_replace, netlink_flush_addrs,
        netlink_set_link_state, pick_vif_mac, pick_vif_name, read_ifindex, read_wiphy_index,
        runtime_base_dir, validate_group_hints,
    },
    nl80211::create_p2p_client_vif,
    wpa::{
        WpaGroup, unmanage_in_network_manager, wait_wpa_completed, wpa_ctrl_command,
        write_wpa_conf,
    },
};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    net::Ipv4Addr,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub(crate) struct LeaseRequest<'a> {
    pub lease_id: &'a str,
    pub owner: String,
    pub station: &'a str,
    pub ssid: &'a str,
    pub password: &'a str,
    pub client_ip: Option<Ipv4Addr>,
    /// GO BSSID from the phone offer; empty when unknown.
    pub server_mac: &'a str,
    /// GO operating channel number; `0` when unknown.
    pub channel: u32,
    pub timeout_ms: u64,
}

pub(crate) struct Lease {
    pub owner: String,
    pub vif: String,
    pub ifindex: u32,
    pub local_ip: Ipv4Addr,
    pub run_dir: PathBuf,
    pub wpa_child: Option<Child>,
}

impl Lease {
    pub(crate) async fn teardown(&mut self, nl: Option<&rtnetlink::Handle>) {
        teardown_resources(
            nl,
            Some(self.vif.as_str()),
            Some(self.ifindex),
            Some(&self.run_dir),
            &mut self.wpa_child,
        )
        .await;
    }
}

pub(crate) struct CleanupGuard {
    pub vif: Option<String>,
    pub ifindex: Option<u32>,
    pub run_dir: Option<PathBuf>,
    pub wpa_child: Option<Child>,
}

impl CleanupGuard {
    fn new() -> Self {
        Self {
            vif: None,
            ifindex: None,
            run_dir: None,
            wpa_child: None,
        }
    }

    async fn cleanup(&mut self, nl: Option<&rtnetlink::Handle>) {
        let vif = self.vif.take();
        let ifindex = self.ifindex.take();
        let run_dir = self.run_dir.take();
        teardown_resources(
            nl,
            vif.as_deref(),
            ifindex,
            run_dir.as_deref(),
            &mut self.wpa_child,
        )
        .await;
    }

    fn into_lease(mut self, owner: String, local_ip: Ipv4Addr) -> Result<Lease> {
        Ok(Lease {
            owner,
            vif: self.vif.take().context("missing vif")?,
            ifindex: self.ifindex.take().context("missing ifindex")?,
            local_ip,
            run_dir: self.run_dir.take().context("missing run_dir")?,
            wpa_child: self.wpa_child.take(),
        })
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        // Synchronous safety net if `establish_lease` is cancelled/dropped mid-await.
        if let Some(mut child) = self.wpa_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(vif) = self.vif.take()
            && let Ok(iw) = find_tool("iw")
        {
            let _ = Command::new(iw)
                .args(["dev", &vif, "del"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if let Some(dir) = self.run_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

async fn teardown_resources(
    nl: Option<&rtnetlink::Handle>,
    vif: Option<&str>,
    ifindex: Option<u32>,
    run_dir: Option<&std::path::Path>,
    wpa_child: &mut Option<Child>,
) {
    if let (Some(vif), Some(run_dir)) = (vif, run_dir) {
        let ctrl_socket = run_dir.join("ctrl").join(vif);
        let _ = wpa_ctrl_command(&ctrl_socket, run_dir, b"TERMINATE").await;
    }
    if let Some(mut child) = wpa_child.take() {
        let deadline = Instant::now() + Duration::from_millis(800);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
    }
    if let (Some(handle), Some(ifindex)) = (nl, ifindex) {
        let _ = netlink_flush_addrs(handle, ifindex).await;
        let _ = netlink_set_link_state(handle, ifindex, false).await;
    }
    if let Some(vif) = vif
        && let Ok(iw) = find_tool("iw")
    {
        let _ = tokio::process::Command::new(iw)
            .args(["dev", vif, "del"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    if let Some(dir) = run_dir {
        let _ = fs::remove_dir_all(dir);
    }
}

pub(crate) async fn establish_lease(
    nl: &rtnetlink::Handle,
    req: LeaseRequest<'_>,
) -> Result<Lease> {
    validate_group_hints(req.server_mac, req.channel)?;
    let mut guard = CleanupGuard::new();
    match establish_lease_inner(nl, &mut guard, &req).await {
        Ok(local_ip) => guard.into_lease(req.owner, local_ip),
        Err(error) => {
            // The lease runtime directory (and its wpa.log) is removed during
            // cleanup, so surface the full detail here for the system journal.
            eprintln!("[hyperclix-p2pd] P2P join failed: {error:#}");
            guard.cleanup(Some(nl)).await;
            Err(error)
        }
    }
}

async fn establish_lease_inner(
    nl: &rtnetlink::Handle,
    guard: &mut CleanupGuard,
    req: &LeaseRequest<'_>,
) -> Result<Ipv4Addr> {
    let timeout = Duration::from_millis(req.timeout_ms.clamp(5_000, 60_000));
    // Keep a margin below the caller's own deadline. Both used to expire at the
    // same instant, so the caller always won the race and reported a bare
    // "deadline has elapsed" while the detailed wpa_supplicant diagnostics were
    // discarded.
    let deadline = Instant::now()
        + timeout
            .saturating_sub(Duration::from_millis(4_000))
            .max(Duration::from_millis(2_000));

    let vif_mac = pick_vif_mac(req.station)?;
    let vif = pick_vif_name()?;
    let wpa_supplicant = find_wpa_supplicant()?;

    // A P2P-client VIF is required because hardware that permits only one
    // `managed` interface cannot host a second station alongside the host STA.
    // `iw` cannot create this iftype, so go straight through nl80211.
    let wiphy = read_wiphy_index(req.station)?;
    create_p2p_client_vif(wiphy, &vif, vif_mac).with_context(|| {
        format!(
            "failed to create concurrent P2P-client interface {vif} on {}",
            req.station
        )
    })?;
    guard.vif = Some(vif.clone());

    let ifindex = read_ifindex(&vif)?;
    guard.ifindex = Some(ifindex);

    unmanage_in_network_manager(&vif).await;

    netlink_set_link_state(nl, ifindex, true)
        .await
        .with_context(|| format!("failed to bring up virtual interface {vif} via rtnetlink"))?;

    let base_dir = runtime_base_dir()?;
    let run_dir = base_dir.join(format!("lease-{}", req.lease_id));
    let _ = fs::remove_dir_all(&run_dir);
    fs::create_dir_all(&run_dir).context("failed to create private wpa_supplicant runtime directory")?;
    fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700))?;
    guard.run_dir = Some(run_dir.clone());

    let ctrl_dir = run_dir.join("ctrl");
    fs::create_dir_all(&ctrl_dir).context("failed to create wpa_supplicant control socket directory")?;
    let conf_path = run_dir.join("wpa.conf");
    // `wpa_supplicant` writes diagnostics to stdout *and* stderr depending on the
    // message path, so both streams must land in the log; `-f` additionally keeps a
    // copy that survives an early exit.
    let log_path = run_dir.join("wpa.log");
    let group = WpaGroup {
        ssid: req.ssid,
        password: req.password,
        server_mac: req.server_mac,
        channel: req.channel,
    };

    // Keep the iftype as P2P-client by flagging the network as a P2P group. That
    // field is internal to wpa_supplicant; stock builds reject it while parsing,
    // in which case retry once with a plain station network (only viable on
    // hardware that allows a second managed interface).
    let mut p2p_group = true;
    loop {
        write_wpa_conf(&conf_path, &ctrl_dir, &group, p2p_group)?;
        let log_file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&log_path)
            .context("failed to create wpa_supplicant log file")?;
        fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600))?;
        let stdout_file = log_file
            .try_clone()
            .context("failed to duplicate wpa_supplicant log handle")?;
        let conf_arg = conf_path.to_string_lossy();
        // No `-f`: this build's option parser rejects it and exits 0 after
        // printing usage. Both streams are already redirected to `wpa.log`.
        let args = [
            "-d",
            "-t",
            "-D",
            "nl80211",
            "-i",
            vif.as_str(),
            "-c",
            conf_arg.as_ref(),
        ];
        eprintln!(
            "[hyperclix-p2pd] spawning private wpa_supplicant {} iface={vif} p2p_group={p2p_group} \
             ssid_len={} channel={} server_mac={}",
            wpa_supplicant.display(),
            req.ssid.len(),
            req.channel,
            if req.server_mac.trim().is_empty() {
                "none"
            } else {
                req.server_mac
            }
        );
        let wpa_child = Command::new(&wpa_supplicant)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(log_file))
            .spawn()
            .with_context(|| {
                format!(
                    "failed to spawn private wpa_supplicant {} -d -t -D nl80211 -i {vif} -c {}",
                    wpa_supplicant.display(),
                    conf_path.display()
                )
            })?;
        guard.wpa_child = Some(wpa_child);

        match wait_wpa_completed(
            &mut guard.wpa_child,
            &run_dir,
            &ctrl_dir,
            &log_path,
            &vif,
            deadline,
        )
        .await
        {
            Ok(()) => break,
            Err(error) if p2p_group && unknown_p2p_group_field(&error) => {
                eprintln!(
                    "[hyperclix-p2pd] wpa_supplicant rejects the p2p_group field; \
                     retrying with a plain station network (Wi-Fi Direct may fail on this hardware)"
                );
                if let Some(mut child) = guard.wpa_child.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                p2p_group = false;
            }
            Err(error) => return Err(error),
        }
    }

    let (local_ip, prefix_len) = if let Some(ip) = req.client_ip {
        (ip, 24u8)
    } else {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "WPA association completed after overall timeout");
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

fn unknown_p2p_group_field(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("unknown network field 'p2p_group'")
}

#[cfg(test)]
mod tests {
    use super::unknown_p2p_group_field;

    #[test]
    fn detects_stock_supplicant_rejection_of_p2p_group() {
        let stock = anyhow::anyhow!(
            "private wpa_supplicant exited early (exit status: 255), last_state=UNKNOWN: Line 6: unknown network field 'p2p_group'."
        );
        assert!(unknown_p2p_group_field(&stock));

        let unrelated = anyhow::anyhow!("timed out waiting for phone P2P GO WPA2 association");
        assert!(!unknown_p2p_group_field(&unrelated));
    }
}
