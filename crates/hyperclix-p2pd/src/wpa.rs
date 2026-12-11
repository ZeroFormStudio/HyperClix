//! Private `wpa_supplicant` configuration, native control socket, and NetworkManager unmanage safeguard.
use anyhow::{Context, Result, bail};
use std::{
    fs,
    io::{self, Read, Seek, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Child,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::net::UnixDatagram;
use zbus::{
    Connection, Proxy,
    zvariant::{OwnedObjectPath, Value},
};

static WPA_CTRL_SEQ: AtomicU64 = AtomicU64::new(1);

struct SocketCleanup(PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Send a single control command (`STATUS`, `TERMINATE`, ...) directly over
/// `wpa_supplicant`'s Unix datagram control socket without spawning `wpa_cli`.
pub(crate) async fn wpa_ctrl_command(
    ctrl_socket: &Path,
    client_dir: &Path,
    cmd: &[u8],
) -> Result<String> {
    let seq = WPA_CTRL_SEQ.fetch_add(1, Ordering::Relaxed);
    let client_path = client_dir.join(format!("ctrl-{seq}.sock"));
    let _ = fs::remove_file(&client_path);
    let socket = UnixDatagram::bind(&client_path)
        .with_context(|| format!("failed to bind wpa control client socket {}", client_path.display()))?;
    let cleanup = SocketCleanup(client_path);
    let _ = fs::set_permissions(&cleanup.0, fs::Permissions::from_mode(0o600));
    socket
        .connect(ctrl_socket)
        .with_context(|| format!("failed to connect to wpa control socket {}", ctrl_socket.display()))?;
    let mut buf = [0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(1), async {
        socket.send(cmd).await?;
        socket.recv(&mut buf).await
    })
    .await
    .context("wpa control command timed out")?
    .context("wpa control socket I/O failed")?;
    Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
}

fn read_log_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else {
        return String::new();
    };
    let len = meta.len();
    let to_read = len.min(max_bytes as u64);
    if len > to_read && file.seek(io::SeekFrom::Start(len - to_read)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity(to_read as usize);
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).trim().to_owned()
}

/// Startup failures land at the top of the supplicant log while association
/// errors land at the bottom, so diagnostics keep both ends.
fn read_log_excerpt(path: &Path, edge_bytes: usize) -> String {
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else {
        return String::new();
    };
    let len = meta.len();
    let mut head = vec![0u8; len.min(edge_bytes as u64) as usize];
    if file.read_exact(&mut head).is_err() {
        return String::new();
    }
    let head = String::from_utf8_lossy(&head).trim().to_owned();
    if len <= (edge_bytes as u64) * 2 {
        return head;
    }
    format!(
        "{head}\n... [{} bytes omitted] ...\n{}",
        len - (edge_bytes as u64) * 2,
        read_log_tail(path, edge_bytes)
    )
}

/// Best-effort runtime safeguard: mark ONLY `hcp2pN` unmanaged in NetworkManager
/// (also covered statically by `/etc/NetworkManager/conf.d/90-hyperclix-unmanaged.conf`).
pub(crate) async fn unmanage_in_network_manager(vif: &str) {
    let Ok(bus) = Connection::system().await else {
        return;
    };
    let Ok(nm) = Proxy::new(
        &bus,
        "org.freedesktop.NetworkManager",
        "/org/freedesktop/NetworkManager",
        "org.freedesktop.NetworkManager",
    )
    .await
    else {
        return;
    };
    let deadline = Instant::now() + Duration::from_millis(800);
    while Instant::now() < deadline {
        if let Ok(path) = nm
            .call::<_, _, OwnedObjectPath>("GetDeviceByIpIface", &(vif,))
            .await
        {
            if let Ok(props) = Proxy::new(
                &bus,
                "org.freedesktop.NetworkManager",
                path.as_str(),
                "org.freedesktop.DBus.Properties",
            )
            .await
            {
                let _: zbus::Result<()> = props
                    .call(
                        "Set",
                        &(
                            "org.freedesktop.NetworkManager.Device",
                            "Managed",
                            Value::Bool(false),
                        ),
                    )
                    .await;
            }
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Phone-provided P2P group hints used to build the private supplicant config.
pub(crate) struct WpaGroup<'a> {
    pub ssid: &'a str,
    pub password: &'a str,
    pub server_mac: &'a str,
    pub channel: u32,
}

pub(crate) fn write_wpa_conf(
    path: &Path,
    ctrl_dir: &Path,
    group: &WpaGroup<'_>,
    p2p_group: bool,
) -> Result<()> {
    let ssid_hex = hex::encode(group.ssid.as_bytes());
    let psk_line = if group.password.len() == 64
        && group.password.bytes().all(|b| b.is_ascii_hexdigit())
    {
        format!("    psk={}", group.password)
    } else {
        let escaped = group.password.replace('\\', "\\\\").replace('"', "\\\"");
        format!("    psk=\"{escaped}\"")
    };
    let p2p_line = if p2p_group {
        // Internal supplicant flag: keeps the interface type as P2P-client during
        // association instead of switching back to managed. Requires a
        // wpa_supplicant build that accepts this network field.
        "    p2p_group=1\n"
    } else {
        ""
    };
    let bssid_line = {
        let bssid = group.server_mac.trim();
        if bssid.is_empty() {
            String::new()
        } else {
            format!("    bssid={bssid}\n")
        }
    };
    let freq_line = crate::net::channel_to_mhz(group.channel)
        .map(|mhz| format!("    scan_freq={mhz}\n"))
        .unwrap_or_default();
    let conf = format!(
        "ctrl_interface={}\nap_scan=1\np2p_disabled=1\nnetwork={{\n    ssid={}\n{}\n    scan_ssid=1\n    proto=RSN\n    key_mgmt=WPA-PSK\n    pairwise=CCMP\n{p2p_line}{bssid_line}{freq_line}}}\n",
        ctrl_dir.display(),
        ssid_hex,
        psk_line,
    );
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .context("failed to create private wpa_supplicant config file")?;
    file.write_all(conf.as_bytes())
        .context("failed to write private wpa_supplicant config")?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// States in which a subsequent `CTRL-EVENT-DISCONNECTED` means the association
/// we were building fell over (rather than the iface never being connected).
const ASSOCIATION_STATES: &[&str] = &[
    "ASSOCIATING",
    "ASSOCIATED",
    "4WAY_HANDSHAKE",
    "GROUP_HANDSHAKE",
    "COMPLETED",
];

/// Scan the supplicant log tail for a terminal failure. Returns the offending
/// line so the caller can fail immediately instead of burning the whole
/// deadline (which keeps the phone's GO up and disrupts its main Wi-Fi link).
fn fatal_wpa_marker(log_tail: &str, state: &str) -> Option<String> {
    for line in log_tail.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.contains("CTRL-EVENT-ASSOC-REJECT")
            || line.contains("4-Way Handshake failed")
            || line.contains("pre-shared key may be incorrect")
            // Terminal only when the mode change really failed; a bare
            // "Failed to set interface N to mode M: -16" is benign because
            // wpa_supplicant then compares against the live iftype and clears it.
            || (line.contains("Interface mode change to") && line.contains("failed"))
            || line.contains("Failed to set interface up after switching mode")
        {
            return Some(line.to_owned());
        }
        if line.contains("CTRL-EVENT-DISCONNECTED") && ASSOCIATION_STATES.contains(&state) {
            return Some(line.to_owned());
        }
    }
    None
}

pub(crate) async fn wait_wpa_completed(
    wpa_child: &mut Option<Child>,
    run_dir: &Path,
    ctrl_dir: &Path,
    log_path: &Path,
    vif: &str,
    deadline: Instant,
) -> Result<()> {
    let ctrl_socket = ctrl_dir.join(vif);
    let mut last_state = String::from("UNKNOWN");
    let mut previous_state = String::from("UNKNOWN");
    let started = Instant::now();
    let mut last_log_check = Instant::now();
    while Instant::now() < deadline {
        if let Some(child) = wpa_child.as_mut()
            && let Some(status) = child.try_wait()?
        {
            let err = read_log_excerpt(log_path, 2048);
            let detail = if err.is_empty() {
                format!("no output captured in {}", log_path.display())
            } else {
                err
            };
            // This build exits 0 after printing usage when an option is not
            // recognised, which otherwise looks like an opaque wall of text.
            let hint = if detail.contains("usage: wpa_supplicant") {
                "wpa_supplicant rejected its command line (unsupported option); "
            } else {
                ""
            };
            bail!("private wpa_supplicant exited early ({status}), last_state={last_state}: {hint}{detail}");
        }
        if let Ok(text) = wpa_ctrl_command(&ctrl_socket, run_dir, b"STATUS").await
            && let Some(state) = text
                .lines()
                .find_map(|line| line.strip_prefix("wpa_state="))
        {
            last_state = state.trim().to_owned();
            if last_state == "COMPLETED" {
                return Ok(());
            }
            if last_state != previous_state {
                eprintln!(
                    "[hyperclix-p2pd] wpa_supplicant state={last_state} iface={vif} elapsed={:?}",
                    started.elapsed()
                );
                previous_state.clone_from(&last_state);
            }
        }
        if last_log_check.elapsed() >= Duration::from_millis(500) {
            last_log_check = Instant::now();
            let tail = read_log_tail(log_path, 8192);
            if let Some(marker) = fatal_wpa_marker(&tail, &last_state) {
                bail!(
                    "private wpa_supplicant reported a fatal error (last_state={last_state}): {marker}"
                );
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let excerpt = read_log_excerpt(log_path, 2048);
    let detail = if excerpt.is_empty() {
        format!("no output captured in {}", log_path.display())
    } else {
        excerpt
    };
    bail!(
        "timed out waiting for phone P2P GO WPA2 association (last_state={last_state}): {detail}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_wpa_conf_sets_0600_and_escapes_password() {
        let dir = std::env::temp_dir().join(format!(
            "hyperclix-wpa-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let conf_path = dir.join("wpa.conf");
        let ctrl_dir = dir.join("ctrl");
        let group = WpaGroup {
            ssid: "DIRECT-ab-Phone",
            password: r#"pass"word\12"#,
            server_mac: "",
            channel: 0,
        };
        write_wpa_conf(&conf_path, &ctrl_dir, &group, false).unwrap();
        let meta = fs::metadata(&conf_path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let text = fs::read_to_string(&conf_path).unwrap();
        assert!(text.contains(r#"psk="pass\"word\\12""#));
        assert!(text.contains("ssid=4449524543542d61622d50686f6e65"));
        assert!(!text.contains("p2p_group=1"));
        assert!(!text.contains("bssid="));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_wpa_conf_emits_p2p_group_bssid_and_scan_freq_hints() {
        let dir = std::env::temp_dir().join(format!(
            "hyperclix-wpa-hints-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let conf_path = dir.join("wpa.conf");
        let ctrl_dir = dir.join("ctrl");
        let group = WpaGroup {
            ssid: "DIRECT-ab-Phone",
            password: "12345678",
            server_mac: "aa:bb:cc:dd:ee:ff",
            channel: 6,
        };
        write_wpa_conf(&conf_path, &ctrl_dir, &group, true).unwrap();
        let text = fs::read_to_string(&conf_path).unwrap();
        assert!(text.contains("p2p_group=1"));
        assert!(text.contains("bssid=aa:bb:cc:dd:ee:ff"));
        // Channel 6 -> 2437 MHz.
        assert!(text.contains("scan_freq=2437"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fatal_markers_only_fire_on_terminal_failures() {
        // Rejection of an association is terminal.
        assert!(fatal_wpa_marker("wlan: CTRL-EVENT-ASSOC-REJECT status_code=1", "ASSOCIATING").is_some());
        // Handshake failure is terminal.
        assert!(
            fatal_wpa_marker("wlan: WPA: 4-Way Handshake failed - pre-shared key may be incorrect", "4WAY_HANDSHAKE")
                .is_some()
        );
        // EBUSY from SET_INTERFACE on an already-P2P-client iface is recovered
        // internally, so it must NOT abort the wait.
        assert!(
            fatal_wpa_marker(
                "nl80211: Failed to set interface 13 to mode 8: -16 (Device or resource busy)",
                "AUTHENTICATING"
            )
            .is_none()
        );
        // The terminal mode-change failure is worded differently.
        assert!(
            fatal_wpa_marker("nl80211: Interface mode change to 8 from 2 failed", "SCANNING")
                .is_some()
        );
        // A disconnect before we ever associated is the normal starting state.
        assert!(
            fatal_wpa_marker("wlan: CTRL-EVENT-DISCONNECTED bssid=.. reason=3", "DISCONNECTED").is_none()
        );
        // ...but the same event after associating means the link fell over.
        assert!(
            fatal_wpa_marker("wlan: CTRL-EVENT-DISCONNECTED bssid=.. reason=15", "ASSOCIATED")
                .is_some()
        );
        // Ordinary progress must not abort the wait.
        assert!(fatal_wpa_marker("wlan: Trying to associate with 7a:63:1f:50:32:dd", "ASSOCIATING").is_none());
    }

    #[test]
    fn log_excerpt_keeps_head_and_tail_within_bounds() {
        let dir = std::env::temp_dir().join(format!(
            "hyperclix-wpa-log-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wpa.log");
        assert_eq!(read_log_tail(&path, 64), "");
        assert_eq!(read_log_excerpt(&path, 64), "");

        fs::write(&path, b"HEAD_MARKER\nshort\n").unwrap();
        assert!(read_log_excerpt(&path, 64).starts_with("HEAD_MARKER"));

        let mut payload = b"HEAD_MARKER\n".to_vec();
        payload.extend_from_slice(&vec![b'a'; 5000]);
        payload.extend_from_slice(b"\nTAIL_MARKER\n");
        fs::write(&path, &payload).unwrap();

        let tail = read_log_tail(&path, 64);
        assert!(tail.len() <= 64);
        assert!(tail.ends_with("TAIL_MARKER"));

        let excerpt = read_log_excerpt(&path, 64);
        assert!(excerpt.starts_with("HEAD_MARKER"));
        assert!(excerpt.contains("bytes omitted"));
        assert!(excerpt.ends_with("TAIL_MARKER"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wpa_ctrl_command_roundtrips_and_cleans_up_client_socket() {
        let dir = std::env::temp_dir().join(format!(
            "hc-wpa-ctrl-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        let ctrl_dir = dir.join("ctrl");
        fs::create_dir_all(&ctrl_dir).unwrap();
        let ctrl_socket = ctrl_dir.join("hcp2p0");
        let server = UnixDatagram::bind(&ctrl_socket).unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            for _ in 0..2 {
                let (n, peer) = server.recv_from(&mut buf).await.unwrap();
                let reply: &[u8] = match &buf[..n] {
                    b"STATUS" => b"bssid=00:11:22:33:44:55\nwpa_state=COMPLETED\n",
                    b"TERMINATE" => b"OK\n",
                    _ => b"UNKNOWN COMMAND\n",
                };
                let peer_path = peer.as_pathname().unwrap();
                server.send_to(reply, peer_path).await.unwrap();
            }
        });

        let status = wpa_ctrl_command(&ctrl_socket, &dir, b"STATUS")
            .await
            .unwrap();
        assert!(status.contains("wpa_state=COMPLETED"));
        let term = wpa_ctrl_command(&ctrl_socket, &dir, b"TERMINATE")
            .await
            .unwrap();
        assert_eq!(term, "OK\n");
        server_task.await.unwrap();

        let leftover_clients: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("ctrl-"))
            .collect();
        assert!(
            leftover_clients.is_empty(),
            "ephemeral ctrl sockets must be cleaned up"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
