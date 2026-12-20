//! Headless boot-time auto-reconnect to the last connected phone.
//!
//! Runs in `hyperclixd` right after startup so users with `hyperclixd.service`
//! enabled reconnect automatically after reboot without opening the UI.

use crate::state::{ConnectOrigin, HyperClixDaemon};
use hyperclix_core::{Account, discovery::DeviceEndpoint};
use hyperclix_ipc::{DaemonSettings, LastDeviceConfig};
use std::{net::Ipv4Addr, time::Duration};
use tokio::sync::watch;

const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(20),
];
const MDNS_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

/// Spawn the background boot auto-reconnect loop if enabled in `DaemonSettings`.
pub(crate) fn spawn(daemon: HyperClixDaemon) {
    tokio::spawn(async move {
        let (mut stop_rx, mut shutdown_rx) = {
            let st = daemon.state.lock().await;
            (
                st.boot_reconnect_stop.subscribe(),
                st.shutdown_tx.subscribe(),
            )
        };
        let Some((initial, _)) = snapshot_target(&daemon).await else {
            return;
        };
        tracing::info!(
            "[hyperclixd] boot auto-reconnect scheduled for `{}` (up to {} attempts)",
            initial.name,
            RETRY_DELAYS.len()
        );

        for (index, delay) in RETRY_DELAYS.iter().enumerate() {
            if wait_backoff(*delay, &mut stop_rx, &mut shutdown_rx).await {
                tracing::info!("[hyperclixd] boot auto-reconnect cancelled");
                return;
            }
            let Some((last, settings)) = snapshot_target(&daemon).await else {
                tracing::info!("[hyperclixd] boot auto-reconnect skipped (state changed)");
                return;
            };
            let attempt = index + 1;
            tracing::info!(
                "[hyperclixd] boot auto-reconnect attempt {attempt}/{} for `{}`",
                RETRY_DELAYS.len(),
                last.name
            );
            if try_connect_once(&daemon, &last, &settings, &stop_rx, &shutdown_rx).await {
                tracing::info!(
                    "[hyperclixd] boot auto-reconnect connected to `{}` on attempt {attempt}/{}",
                    last.name,
                    RETRY_DELAYS.len()
                );
                return;
            }
            if is_stopped(&stop_rx, &shutdown_rx) {
                tracing::info!("[hyperclixd] boot auto-reconnect cancelled");
                return;
            }
        }
        tracing::info!(
            "[hyperclixd] boot auto-reconnect exhausted {} attempts; keeping last_device intact",
            RETRY_DELAYS.len()
        );
    });
}

async fn snapshot_target(daemon: &HyperClixDaemon) -> Option<(LastDeviceConfig, DaemonSettings)> {
    let st = daemon.state.lock().await;
    let active_id = st.account.as_ref().map(Account::account_key);
    let last = should_attempt_boot_reconnect(
        &st.settings,
        active_id.as_deref(),
        st.active.is_some(),
        st.connect_cancel.is_some(),
    )?;
    Some((last, st.settings.clone()))
}

fn is_stopped(stop_rx: &watch::Receiver<bool>, shutdown_rx: &watch::Receiver<bool>) -> bool {
    *stop_rx.borrow() || *shutdown_rx.borrow()
}

async fn wait_backoff(
    delay: Duration,
    stop_rx: &mut watch::Receiver<bool>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if is_stopped(stop_rx, shutdown_rx) {
        return true;
    }
    tokio::select! {
        biased;
        _ = stop_rx.wait_for(|stop| *stop) => true,
        _ = shutdown_rx.wait_for(|stop| *stop) => true,
        _ = tokio::time::sleep(delay) => false,
    }
}

async fn try_connect_once(
    daemon: &HyperClixDaemon,
    last: &LastDeviceConfig,
    settings: &DaemonSettings,
    stop_rx: &watch::Receiver<bool>,
    shutdown_rx: &watch::Receiver<bool>,
) -> bool {
    let resolved_lan_ip = crate::dbus::resolve_preferred_lan_ip(settings);
    let local_ip = resolved_lan_ip.as_str();
    let name = settings.device_name.as_str();
    let wifi = settings.preferred_wifi_iface.as_str();

    if let Some(ble) = non_empty(last.ble_address.as_deref()) {
        if let Err(err) = daemon
            .handle_connect_ble_smart(ble, local_ip, name, wifi, ConnectOrigin::BootReconnect)
            .await
        {
            tracing::info!("[hyperclixd] boot auto-reconnect BLE smart ({ble}) failed: {err}");
        } else {
            return true;
        }
        if is_stopped(stop_rx, shutdown_rx) {
            return false;
        }
    }

    if let (Some(ip), Some(port)) = (
        non_empty(last.lan_ip.as_deref()),
        last.lan_port.filter(|&p| p != 0),
    ) {
        if let Err(err) = daemon
            .handle_connect_lan(local_ip, ip, port, name, wifi, ConnectOrigin::BootReconnect)
            .await
        {
            tracing::info!("[hyperclixd] boot auto-reconnect LAN ({ip}:{port}) failed: {err}");
        } else {
            return true;
        }
        if is_stopped(stop_rx, shutdown_rx) {
            return false;
        }
    }

    // Fallback mDNS discovery handles phones whose DHCP IP/port changed across reboot.
    if non_empty(Some(&last.name)).is_none() {
        return false;
    }
    let hint_ip = local_ip.parse::<Ipv4Addr>().map_or("", |_| local_ip);
    let discovered = HyperClixDaemon::discover_lan_endpoints(hint_ip, MDNS_DISCOVERY_TIMEOUT)
        .await
        .unwrap_or_default();
    if is_stopped(stop_rx, shutdown_rx) {
        return false;
    }
    let Some(ep) = find_matching_lan_endpoint(&discovered, last) else {
        return false;
    };
    let (ep_local, ep_peer) = (ep.local_ip.to_string(), ep.ip.to_string());
    if let Err(err) = daemon
        .handle_connect_lan(
            &ep_local,
            &ep_peer,
            ep.port,
            name,
            wifi,
            ConnectOrigin::BootReconnect,
        )
        .await
    {
        tracing::info!(
            "[hyperclixd] boot auto-reconnect mDNS LAN ({ep_peer}:{}) failed: {err}",
            ep.port
        );
        return false;
    }
    true
}

fn non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

fn should_attempt_boot_reconnect(
    settings: &DaemonSettings,
    active_account_id: Option<&str>,
    has_session: bool,
    connecting: bool,
) -> Option<LastDeviceConfig> {
    if !settings.auto_connect_on_boot || has_session || connecting {
        return None;
    }
    let last = settings.last_device.as_ref()?;
    if active_account_id != Some(last.account_id.as_str()) {
        return None;
    }
    let reachable = non_empty(last.ble_address.as_deref()).is_some()
        || (non_empty(last.lan_ip.as_deref()).is_some() && last.lan_port.is_some_and(|p| p != 0))
        || non_empty(Some(&last.name)).is_some();
    reachable.then(|| last.clone())
}

fn find_matching_lan_endpoint<'a>(
    devices: &'a [DeviceEndpoint],
    last: &LastDeviceConfig,
) -> Option<&'a DeviceEndpoint> {
    if let Some(target_name) = non_empty(Some(&last.name))
        && let Some(found) = devices
            .iter()
            .find(|ep| ep.name.trim().eq_ignore_ascii_case(target_name))
    {
        return Some(found);
    }
    let target_ip = non_empty(last.lan_ip.as_deref())?
        .parse::<Ipv4Addr>()
        .ok()?;
    devices.iter().find(|ep| ep.ip == target_ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_last(account_id: &str) -> LastDeviceConfig {
        LastDeviceConfig {
            name: "Xiaomi 15".into(),
            ble_address: Some("AA:BB:CC:DD:EE:FF".into()),
            lan_ip: Some("192.168.1.50".into()),
            lan_port: Some(34886),
            account_id: account_id.into(),
        }
    }

    #[test]
    fn boot_reconnect_requires_toggle_matching_account_and_idle_daemon() {
        let mut settings = DaemonSettings {
            auto_connect_on_boot: false,
            last_device: Some(sample_last("pc-1")),
            ..Default::default()
        };
        assert!(should_attempt_boot_reconnect(&settings, Some("pc-1"), false, false).is_none());

        settings.auto_connect_on_boot = true;
        assert!(should_attempt_boot_reconnect(&settings, Some("pc-1"), false, false).is_some());
        assert!(should_attempt_boot_reconnect(&settings, Some("pc-2"), false, false).is_none());
        assert!(should_attempt_boot_reconnect(&settings, None, false, false).is_none());
        assert!(should_attempt_boot_reconnect(&settings, Some("pc-1"), true, false).is_none());
        assert!(should_attempt_boot_reconnect(&settings, Some("pc-1"), false, true).is_none());

        settings.last_device = Some(LastDeviceConfig {
            name: "   ".into(),
            ble_address: None,
            lan_ip: None,
            lan_port: None,
            account_id: "pc-1".into(),
        });
        assert!(should_attempt_boot_reconnect(&settings, Some("pc-1"), false, false).is_none());
    }

    #[test]
    fn find_matching_lan_endpoint_prefers_name_then_ip() {
        let ep1 = DeviceEndpoint {
            local_ip: Ipv4Addr::new(192, 168, 1, 10),
            ip: Ipv4Addr::new(192, 168, 1, 88),
            port: 40001,
            name: "xiaomi 15".into(),
            device_type: 1,
            instance: String::new(),
        };
        let ep2 = DeviceEndpoint {
            local_ip: Ipv4Addr::new(192, 168, 1, 10),
            ip: Ipv4Addr::new(192, 168, 1, 50),
            port: 34886,
            name: "Other Phone".into(),
            device_type: 1,
            instance: String::new(),
        };
        let list = [ep2.clone(), ep1.clone()];
        let last = sample_last("pc-1");
        assert_eq!(find_matching_lan_endpoint(&list, &last), Some(&ep1));

        let unnamed = LastDeviceConfig {
            name: String::new(),
            ..last
        };
        assert_eq!(find_matching_lan_endpoint(&list, &unnamed), Some(&ep2));
    }
}
