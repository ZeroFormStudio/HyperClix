//! Windows native Wi-Fi Direct Autonomous Group Owner (GO) via WinRT
//! `WiFiDirectAdvertisementPublisher` + `LegacySettings` on an isolated COM/MTA thread.
//!
//! Creates a concurrent Wi-Fi Direct GO port (a virtual adapter that WDI and WiFiCx drivers
//! name differently) without ever disconnecting or modifying the primary `WLAN` station adapter.
use super::{P2pAdapterInfo, P2pGoLease, P2pLease, go_port};
use crate::{
    net::{self, NetBindTarget},
    sys::wifi::{WlanHandle, parse_guid},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use netdev::interface::types::InterfaceType;
use rand::Rng as _;
use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex, mpsc as std_mpsc},
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use windows::{
    Devices::WiFiDirect::{
        WiFiDirectAdvertisementPublisher,
        WiFiDirectAdvertisementPublisherStatus as PublisherStatus,
        WiFiDirectAdvertisementPublisherStatusChangedEventArgs, WiFiDirectConnectionListener,
        WiFiDirectConnectionRequestedEventArgs, WiFiDirectDevice, WiFiDirectError,
        WiFiDirectInformationElement,
    },
    Foundation::TypedEventHandler,
    Storage::Streams::{ByteOrder, DataWriter, UnicodeEncoding},
    core::{GUID, HSTRING},
};

const ALNUM: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
const GO_STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Vendor-specific P2P GO information element advertised alongside legacy SoftAP settings.
const GO_IE_OUI: [u8; 3] = [0x80, 0xAD, 0x16];
const GO_IE_OUI_TYPE: u8 = 1;
const GO_IE_VALUE: &str = "12345";

fn random_alnum(len: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| ALNUM[rng.gen_range(0..ALNUM.len())] as char)
        .collect()
}

fn generate_go_credentials() -> (String, String) {
    let suffix: u32 = rand::thread_rng().r#gen();
    (format!("DIRECT-{suffix:08x}"), random_alnum(12))
}

fn build_go_information_element() -> Result<WiFiDirectInformationElement> {
    let element =
        WiFiDirectInformationElement::new().context("create WiFiDirectInformationElement")?;

    let oui_writer = DataWriter::new().context("create OUI DataWriter")?;
    for byte in GO_IE_OUI {
        oui_writer.WriteByte(byte).context("write OUI byte")?;
    }
    let oui = oui_writer.DetachBuffer().context("detach OUI buffer")?;
    element
        .SetOui(&oui)
        .context("set WiFiDirectInformationElement OUI")?;

    let value_writer = DataWriter::new().context("create value DataWriter")?;
    value_writer
        .SetUnicodeEncoding(UnicodeEncoding::Utf8)
        .context("set value DataWriter encoding")?;
    value_writer
        .SetByteOrder(ByteOrder::LittleEndian)
        .context("set value DataWriter byte order")?;
    value_writer
        .WriteUInt32(GO_IE_VALUE.len() as u32)
        .context("write WiFiDirectInformationElement value length")?;
    value_writer
        .WriteString(&HSTRING::from(GO_IE_VALUE))
        .context("write WiFiDirectInformationElement value")?;
    let value = value_writer
        .DetachBuffer()
        .context("detach WiFiDirectInformationElement value buffer")?;

    element
        .SetOuiType(GO_IE_OUI_TYPE)
        .context("set WiFiDirectInformationElement OUI type")?;
    element
        .SetValue(&value)
        .context("set WiFiDirectInformationElement value")?;
    Ok(element)
}

/// Dropping the sole sender releases the publisher. Explicit shutdown also waits for it.
struct GoStopSignal(std_mpsc::Sender<oneshot::Sender<()>>);

impl GoStopSignal {
    async fn stop(self) {
        let (done_tx, done_rx) = oneshot::channel();
        if self.0.send(done_tx).is_ok() {
            let _ = tokio::time::timeout(GO_STOP_TIMEOUT, done_rx).await;
        }
    }
}

pub(super) struct P2pLeaseInner {
    endpoint: VirtualAdapterEndpoint,
    stop: GoStopSignal,
}

impl P2pLeaseInner {
    pub(super) fn local_ip(&self) -> Ipv4Addr {
        self.endpoint.local_ip
    }

    pub(super) fn peer_ip(&self) -> Option<Ipv4Addr> {
        None
    }

    pub(super) fn bind_target(&self) -> NetBindTarget {
        self.endpoint.bind_target.clone()
    }

    pub(super) async fn leave(self) -> Result<()> {
        self.stop.stop().await;
        Ok(())
    }
}

pub(super) async fn prepare_adapter(adapter_id: &str) -> Result<P2pAdapterInfo> {
    let station = adapter_id.trim().to_owned();
    tokio::task::spawn_blocking(move || {
        let guid = WlanHandle::open()?.station(&station)?.guid;
        let iface = netdev::get_interfaces()
            .into_iter()
            .find(|i| {
                i.if_type == InterfaceType::Wireless80211 && parse_guid(&i.name) == Some(guid)
            })
            .with_context(|| format!("wireless adapter `{station}` not found in netdev"))?;
        let mac = iface
            .mac_addr
            .map(|m| m.address().to_ascii_lowercase())
            .with_context(|| format!("failed to read MAC address for `{}`", iface.name))?;
        Ok(P2pAdapterInfo {
            station: iface.name,
            device_address: mac,
        })
    })
    .await
    .context("Windows WLAN adapter lookup failed")?
}

fn is_usable_go_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
}

fn describe_wfd_error(err: WiFiDirectError) -> String {
    match err {
        WiFiDirectError::RadioNotAvailable => {
            "Wi-Fi radio is unavailable or turned off (RadioNotAvailable)".into()
        }
        WiFiDirectError::ResourceInUse => {
            "Wi-Fi Direct adapter is busy (ResourceInUse — disable Windows Mobile Hotspot if active)"
                .into()
        }
        other => format!("WiFiDirectError({other:?})"),
    }
}

/// Query only active ports distinct from the selected station. Compare descriptions
/// from the same NDIS enumeration, since WLAN and NDIS can label a station differently.
fn find_go_interface(
    client: &WlanHandle,
    station: GUID,
    ssid: &str,
) -> Result<Option<VirtualAdapterEndpoint>> {
    let interfaces = netdev::get_interfaces();
    let Some(sta) = interfaces
        .iter()
        .find(|i| parse_guid(&i.name) == Some(station))
    else {
        return Ok(None);
    };
    let ports = interfaces.iter().filter_map(|iface| {
        if iface.if_type != InterfaceType::Wireless80211 || !iface.is_up() {
            return None;
        }
        let guid = parse_guid(&iface.name)?;
        if guid == station {
            return None;
        }
        Some((iface, client.ssid_matches(&guid, ssid.as_bytes())))
    });
    let Some(port) = go_port::select(sta.description.as_deref().unwrap_or_default(), ports)? else {
        return Ok(None);
    };
    let Some(local_ip) = port
        .ipv4
        .iter()
        .map(|net| net.addr())
        .find(|&ip| is_usable_go_ipv4(ip))
    else {
        return Ok(None);
    };
    let bind_target = NetBindTarget {
        name: Some(port.name.clone()),
        index: (port.index != 0).then_some(port.index),
    };
    // During IPv4 DAD the address is listed but not yet bindable (WSAEADDRNOTAVAIL).
    // Test the same pinned UDP path as KCP and surface other errors immediately.
    match net::udp_socket(local_ip, 0, Some(&bind_target), false, None) {
        Ok(_) => Ok(Some(VirtualAdapterEndpoint {
            bind_target,
            local_ip,
        })),
        Err(err) if err.kind() == std::io::ErrorKind::AddrNotAvailable => Ok(None),
        Err(err) => Err(err).context("bind Windows Wi-Fi Direct GO interface"),
    }
}

struct VirtualAdapterEndpoint {
    bind_target: NetBindTarget,
    local_ip: Ipv4Addr,
}

struct StartedGroup {
    ssid: String,
    password: String,
    endpoint: VirtualAdapterEndpoint,
}

fn spawn_publisher_worker(
    station: String,
    timeout: Duration,
) -> Result<(oneshot::Receiver<Result<StartedGroup>>, GoStopSignal)> {
    let (ready_tx, ready_rx) = oneshot::channel();
    let (stop_tx, stop_rx) = std_mpsc::channel();
    std::thread::Builder::new()
        .name("hyperclix-winrt-wfd-go".into())
        // Use windows-rs's implicit MTA. Tearing down the last explicit apartment at
        // lease end can unload Wi-Fi Direct while its disconnect callbacks still run.
        .spawn(move || run_publisher_thread(&station, timeout, ready_tx, stop_rx))
        .context("spawn Windows Wi-Fi Direct GO thread")?;
    Ok((ready_rx, GoStopSignal(stop_tx)))
}

struct ActivePublisher {
    listener: WiFiDirectConnectionListener,
    publisher: WiFiDirectAdvertisementPublisher,
    status_token: i64,
    status_rx: std_mpsc::Receiver<Result<PublisherStatus>>,
    conn_token: i64,
    peers: Arc<Mutex<Vec<WiFiDirectDevice>>>,
}

fn stop_publisher(
    publisher: &WiFiDirectAdvertisementPublisher,
    status_token: i64,
    status_rx: &std_mpsc::Receiver<Result<PublisherStatus>>,
) {
    // Keep the WinRT apartment alive until the asynchronous stop notification arrives.
    if publisher.Stop().is_ok() {
        let deadline = Instant::now() + GO_STOP_TIMEOUT;
        let mut stopped = false;
        while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
            match status_rx.recv_timeout(rem) {
                Ok(Ok(PublisherStatus::Stopped)) => {
                    stopped = true;
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        if !stopped {
            tracing::warn!("Windows Wi-Fi Direct GO stop notification missing");
        }
    }
    let _ = publisher.RemoveStatusChanged(status_token);
}

impl Drop for ActivePublisher {
    fn drop(&mut self) {
        let _ = self.listener.RemoveConnectionRequested(self.conn_token);
        if let Ok(mut peers) = self.peers.lock() {
            for peer in peers.drain(..) {
                let _ = peer.Close();
            }
        }
        stop_publisher(&self.publisher, self.status_token, &self.status_rx);
    }
}

fn attach_connection_listener(
    peers: Arc<Mutex<Vec<WiFiDirectDevice>>>,
) -> Result<(WiFiDirectConnectionListener, i64)> {
    let listener =
        WiFiDirectConnectionListener::new().context("create WiFiDirectConnectionListener")?;
    let token = listener
        .ConnectionRequested(&TypedEventHandler::<
            WiFiDirectConnectionListener,
            WiFiDirectConnectionRequestedEventArgs,
        >::new(move |_, args| {
            let Some(args) = args.as_ref() else {
                return Ok(());
            };
            let req = match args.GetConnectionRequest() {
                Ok(req) => req,
                Err(err) => {
                    tracing::warn!("Wi-Fi Direct GO GetConnectionRequest failed: {err}");
                    return Ok(());
                }
            };
            let id = match req.DeviceInformation().and_then(|info| info.Id()) {
                Ok(id) => id,
                Err(err) => {
                    tracing::warn!("Wi-Fi Direct GO DeviceInformation.Id failed: {err}");
                    return Ok(());
                }
            };
            tracing::info!(peer_id = %id, "Windows Wi-Fi Direct GO connection requested");
            let peers = Arc::clone(&peers);
            let _ = std::thread::Builder::new()
                .name("hyperclix-winrt-wfd-accept".into())
                .spawn(
                    move || match WiFiDirectDevice::FromIdAsync(&id).and_then(|op| op.join()) {
                        Ok(dev) => {
                            tracing::info!("Windows Wi-Fi Direct GO peer accepted");
                            if let Ok(mut list) = peers.lock() {
                                list.push(dev);
                            }
                        }
                        Err(err) => {
                            tracing::warn!("Wi-Fi Direct GO FromIdAsync failed: {err}");
                        }
                    },
                );
            Ok(())
        }))
        .context("register WiFiDirectConnectionListener.ConnectionRequested")?;
    Ok((listener, token))
}

fn run_publisher_thread(
    station: &str,
    timeout: Duration,
    ready_tx: oneshot::Sender<Result<StartedGroup>>,
    stop_rx: std_mpsc::Receiver<oneshot::Sender<()>>,
) {
    let start_result = (|| -> Result<(ActivePublisher, StartedGroup)> {
        let client = WlanHandle::open()?;
        let selected = client.station(station)?;
        // WinRT cannot target a particular radio if several stations are enabled.
        ensure!(
            selected.only_station,
            "Windows cannot target Wi-Fi adapter `{station}` with multiple WLAN interfaces enabled"
        );
        let peers = Arc::new(Mutex::new(Vec::new()));
        let publisher = WiFiDirectAdvertisementPublisher::new()
            .context("create WiFiDirectAdvertisementPublisher")?;
        let adv = publisher
            .Advertisement()
            .context("access WiFiDirectAdvertisement")?;
        adv.SetIsAutonomousGroupOwnerEnabled(true)
            .context("enable autonomous group owner")?;
        let elements = adv
            .InformationElements()
            .context("access WiFiDirectAdvertisement InformationElements")?;
        elements
            .Append(&build_go_information_element()?)
            .context("append WiFiDirectInformationElement")?;
        adv.SetInformationElements(&elements)
            .context("apply WiFiDirectAdvertisement InformationElements")?;
        let legacy = adv.LegacySettings().context("access LegacySettings")?;
        legacy
            .SetIsEnabled(true)
            .context("enable Wi-Fi Direct LegacySettings")?;
        let (desired_ssid, desired_pass) = generate_go_credentials();
        legacy
            .SetSsid(&HSTRING::from(&desired_ssid))
            .context("set Wi-Fi Direct LegacySettings SSID")?;
        let pass_cred = legacy
            .Passphrase()
            .context("access Wi-Fi Direct LegacySettings Passphrase")?;
        pass_cred
            .SetPassword(&HSTRING::from(&desired_pass))
            .context("set Wi-Fi Direct LegacySettings password")?;

        let (status_tx, status_rx) = std_mpsc::channel();
        let status_token = publisher
            .StatusChanged(&TypedEventHandler::<
                WiFiDirectAdvertisementPublisher,
                WiFiDirectAdvertisementPublisherStatusChangedEventArgs,
            >::new(move |_, args| {
                let Some(a) = args.as_ref() else {
                    return Ok(());
                };
                let status = a.Status();
                tracing::info!(?status, "Windows Wi-Fi Direct GO status changed");
                let event = match status {
                    Ok(PublisherStatus::Aborted) => {
                        let reason = a
                            .Error()
                            .map(describe_wfd_error)
                            .unwrap_or_else(|e| format!("unknown error ({e})"));
                        Err(anyhow!("Wi-Fi Direct GO aborted: {reason}"))
                    }
                    Ok(s) => Ok(s),
                    Err(e) => Err(e.into()),
                };
                let _ = status_tx.send(event);
                Ok(())
            }))
            .context("register WiFiDirectAdvertisementPublisher.StatusChanged")?;

        if let Err(err) = publisher.Start() {
            let _ = publisher.RemoveStatusChanged(status_token);
            return Err(err).context("start WiFiDirectAdvertisementPublisher");
        }

        let started = match status_rx.recv_timeout(timeout) {
            Ok(Ok(PublisherStatus::Started)) => Ok(()),
            Ok(Ok(_)) => Err(anyhow!("Wi-Fi Direct GO stopped before start")),
            Ok(Err(err)) => Err(err),
            Err(_) => Err(anyhow!(
                "timed out waiting for Windows Wi-Fi Direct GO advertisement to start"
            )),
        };
        if let Err(err) = started {
            let _ = publisher.RemoveStatusChanged(status_token);
            let _ = publisher.Stop();
            return Err(err);
        }

        let (listener, conn_token) = match attach_connection_listener(Arc::clone(&peers)) {
            Ok(pair) => pair,
            Err(err) => {
                stop_publisher(&publisher, status_token, &status_rx);
                return Err(err);
            }
        };
        let active = ActivePublisher {
            publisher,
            status_token,
            status_rx,
            listener,
            conn_token,
            peers,
        };

        let ssid = legacy
            .Ssid()
            .context("read Wi-Fi Direct LegacySettings SSID")?
            .to_string();
        let password = legacy
            .Passphrase()
            .and_then(|cred| cred.Password())
            .context("read Wi-Fi Direct LegacySettings passphrase")?
            .to_string();
        ensure!(
            !ssid.is_empty() && !password.is_empty(),
            "Windows Wi-Fi Direct GO returned empty SSID or passphrase"
        );
        tracing::info!(%ssid, "Windows Wi-Fi Direct GO advertisement started");

        // This dedicated worker owns the WLAN handle. The caller bounds startup
        // with a single timeout and closes the ready channel on cancellation.
        let endpoint = loop {
            ensure!(
                !ready_tx.is_closed(),
                "Windows Wi-Fi Direct GO startup cancelled"
            );
            if let Some(endpoint) = find_go_interface(&client, selected.guid, &ssid)? {
                break endpoint;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        Ok((
            active,
            StartedGroup {
                ssid,
                password,
                endpoint,
            },
        ))
    })();

    match start_result {
        Ok((active, group)) => {
            if ready_tx.send(Ok(group)).is_ok() {
                let done_tx = stop_rx.recv().ok();
                drop(active);
                if let Some(tx) = done_tx {
                    let _ = tx.send(());
                }
            }
        }
        Err(err) => {
            let _ = ready_tx.send(Err(err));
        }
    }
}

/// Start a native Windows Wi-Fi Direct Autonomous GO virtual adapter without modifying the
/// primary WLAN station connection.
pub(super) async fn start_group(adapter_id: &str, timeout: Duration) -> Result<P2pGoLease> {
    let station = adapter_id.trim().to_owned();
    ensure!(!station.is_empty(), "no Wi-Fi Direct adapter selected");
    let (ready_rx, stop_signal) = spawn_publisher_worker(station, timeout)?;
    let ready = tokio::time::timeout(timeout, ready_rx).await;
    let StartedGroup {
        ssid,
        password,
        endpoint,
    } = match ready {
        Ok(result) => result.context("Windows Wi-Fi Direct GO worker exited unexpectedly")??,
        Err(_) => {
            stop_signal.stop().await;
            bail!("timed out starting Windows Wi-Fi Direct GO and waiting for its IPv4 address");
        }
    };

    tracing::info!(%ssid, target = ?endpoint.bind_target, local_ip = %endpoint.local_ip, "Windows Wi-Fi Direct GO virtual adapter ready");
    let lease = P2pLease(P2pLeaseInner {
        endpoint,
        stop: stop_signal,
    });
    Ok(P2pGoLease {
        ssid,
        password,
        local_ip: lease.local_ip(),
        bind_target: lease.bind_target(),
        lease,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_out_apipa_and_non_unicast_go_ipv4() {
        assert!(!is_usable_go_ipv4(Ipv4Addr::UNSPECIFIED));
        assert!(!is_usable_go_ipv4(Ipv4Addr::LOCALHOST));
        assert!(!is_usable_go_ipv4(Ipv4Addr::new(169, 254, 10, 1)));
        assert!(!is_usable_go_ipv4(Ipv4Addr::new(224, 0, 0, 1)));
        assert!(!is_usable_go_ipv4(Ipv4Addr::BROADCAST));
        assert!(is_usable_go_ipv4(Ipv4Addr::new(192, 168, 137, 1)));
        assert!(is_usable_go_ipv4(Ipv4Addr::new(192, 168, 173, 1)));
    }

    #[test]
    fn generates_wifi_direct_prefixed_credentials() {
        let (ssid, pass) = generate_go_credentials();
        assert!(ssid.starts_with("DIRECT-"));
        assert_eq!(ssid.len(), 15);
        assert!(ssid[7..].bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(pass.len(), 12);
        assert!(pass.bytes().all(|b| b.is_ascii_alphanumeric()));
    }

    #[tokio::test]
    async fn start_group_rejects_unselected_or_missing_adapter() {
        assert!(start_group("", Duration::from_secs(1)).await.is_err());
        assert!(
            start_group("hc-no-such-wlan", Duration::from_secs(1))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    #[ignore = "starts a live Windows Wi-Fi Direct GO virtual adapter briefly"]
    async fn live_windows_wifi_direct_go_start_and_stop_probe() -> Result<()> {
        use crate::net::LanAdapter;
        let config: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(crate::paths::config_path()).await?)?;
        let wifi = config["wifi_adapter_id"]
            .as_str()
            .context("no Wi-Fi Direct adapter selected")?;
        let lan = config["lan_adapter_id"]
            .as_str()
            .context("no LAN adapter selected")?;
        let primary_ip = LanAdapter::resolve(lan).await?.address;
        let conc = crate::sys::wifi::probe_wifi_concurrency(wifi).await?;
        println!("probe_wifi_concurrency: {conc:?}");
        assert!(conc.supports_concurrent_p2p, "host should support WFD GO");

        let go = start_group(wifi, Duration::from_secs(15)).await?;
        println!(
            "GO started: ssid={} ip={} target={:?}",
            go.ssid, go.local_ip, go.bind_target
        );
        assert!(go.ssid.starts_with("DIRECT-"));
        assert!(!go.password.is_empty());
        assert!(is_usable_go_ipv4(go.local_ip));

        // Verify KCP listener binds cleanly to the GO virtual adapter with IP_UNICAST_IF.
        let (kcp_link, kcp_port) =
            crate::transport::link::Link::listen_ip(crate::transport::link::IpLink {
                kind: crate::transport::link::LinkKind::Direct,
                hotspot_client: false,
                local_ip: go.local_ip,
                peer_ip: Ipv4Addr::UNSPECIFIED,
                bind_target: go.bind_target.clone(),
            })
            .await?;
        assert!(kcp_port > 0);
        println!("GO KCP listening on {}:{}", go.local_ip, kcp_port);
        drop(kcp_link);

        assert_eq!(LanAdapter::resolve(lan).await?.address, primary_ip);
        go.lease.leave().await?;
        assert_eq!(LanAdapter::resolve(lan).await?.address, primary_ip);
        println!("GO stopped cleanly");
        Ok(())
    }
}
