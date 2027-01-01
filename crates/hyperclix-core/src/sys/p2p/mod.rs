//! Wi-Fi Direct P2P transport lease (`hyperclix-p2pd` GC on Linux, WinRT Autonomous GO on Windows).
#[cfg(any(target_os = "windows", test))]
mod go_port;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod imp;

#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod imp;

use crate::net::NetBindTarget;
use anyhow::Result;
use std::{net::Ipv4Addr, time::Duration};

#[derive(Clone, Debug)]
pub struct P2pAdapterInfo {
    pub station: String,
    pub device_address: String,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
pub struct P2pJoinRequest {
    pub station: String,
    pub ssid: String,
    pub password: String,
    pub client_ip: Option<Ipv4Addr>,
    pub peer_ip: Ipv4Addr,
    pub timeout: Duration,
}

/// Active OS-level Wi-Fi Direct lease (GC virtual STA on Linux, Autonomous GO SoftAP on Windows).
pub struct P2pLease(imp::P2pLeaseInner);

impl P2pLease {
    pub fn local_ip(&self) -> Ipv4Addr {
        self.0.local_ip()
    }

    pub fn peer_ip(&self) -> Option<Ipv4Addr> {
        self.0.peer_ip()
    }

    pub fn bind_target(&self) -> NetBindTarget {
        self.0.bind_target()
    }

    pub async fn leave(self) -> Result<()> {
        self.0.leave().await
    }
}

/// Active Wi-Fi Direct group owner lease and credentials.
pub struct P2pGoLease {
    pub ssid: String,
    pub password: String,
    pub local_ip: Ipv4Addr,
    pub bind_target: NetBindTarget,
    pub lease: P2pLease,
}

/// Only a group owner has a listening endpoint before negotiation starts.
pub(crate) async fn prepare_group(
    station: &str,
    timeout: Duration,
) -> Result<(P2pAdapterInfo, Option<P2pGoLease>)> {
    #[cfg(target_os = "linux")]
    {
        let _ = timeout;
        Ok((prepare_adapter(station).await?, None))
    }
    #[cfg(target_os = "windows")]
    {
        let group = start_group(station, timeout).await?;
        let info = P2pAdapterInfo {
            station: station.to_owned(),
            device_address: String::new(),
        };
        Ok((info, Some(group)))
    }
}

pub async fn prepare_adapter(adapter_id: &str) -> Result<P2pAdapterInfo> {
    imp::prepare_adapter(adapter_id).await
}

#[cfg(target_os = "linux")]
pub async fn join_group(req: P2pJoinRequest) -> Result<P2pLease> {
    imp::join_group(req).await.map(P2pLease)
}

#[cfg(target_os = "windows")]
pub async fn start_group(adapter_id: &str, timeout: Duration) -> Result<P2pGoLease> {
    imp::start_group(adapter_id, timeout).await
}
