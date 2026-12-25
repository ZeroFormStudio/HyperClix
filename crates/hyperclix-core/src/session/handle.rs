//! Session lifecycle, logical channel requests and CAST ownership.
use super::actor::PhysicalActor;
use super::{
    CastLease, CastPool, CastShared, Channel, Command, ConnectOptions, INCOMING, SdkPlatform,
    Session, SessionEvent, SessionInner, wait_cancelled,
};
use crate::transport::{
    link::{self, Link},
    upgrade::{DirectGroup, UpgradeClient, UpgradeTarget},
};
use crate::{
    DeviceProfile, Result, discovery::DeviceEndpoint, identity::Account, proximity::BleDevice,
};
use anyhow::{Context, ensure};
use std::{
    any::{Any, TypeId},
    collections::{BTreeMap, HashMap},
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{broadcast, mpsc, oneshot};

impl Session {
    /// Succeeds only after authenticated Networking Reply.status=0.
    /// Cancellation runs the normal Logical/Physical close before returning.
    pub async fn connect(
        account: &Account,
        endpoint: &DeviceEndpoint,
        options: ConnectOptions,
        mut cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Self> {
        ensure!(!*cancelled.borrow(), "connection cancelled");
        let link = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => anyhow::bail!("connection cancelled"),
            result = link::open_lan(endpoint) => result.context("bind local LAN interface")?,
        };
        let timeout = options.timeout;
        let (session, waiting) = Self::start_link(account, endpoint, options, Box::new(link))?;
        tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => {
                let _ = session.close().await;
                anyhow::bail!("connection cancelled");
            }
            result = tokio::time::timeout(timeout, waiting) => match result {
                Ok(Ok(result)) => {
                    result?;
                    if let Err(error) = session.publish_camera_services().await {
                        tracing::warn!(
                            target: "session",
                            "[session] publish camera services failed: {error:#}"
                        );
                    }
                    if *cancelled.borrow() {
                        let _ = session.close().await;
                        anyhow::bail!("connection cancelled");
                    }
                    Ok(session)
                }
                Ok(Err(_)) => anyhow::bail!("connection ended before Networking came online"),
                Err(_) => {
                    let _ = session.close().await;
                    anyhow::bail!("connection timed out: no Networking success response received");
                }
            },
        }
    }

    pub(crate) fn start_link(
        account: &Account,
        endpoint: &DeviceEndpoint,
        options: ConnectOptions,
        link: Box<dyn Link>,
    ) -> Result<(Self, oneshot::Receiver<Result<()>>)> {
        let (commands, receiver) = mpsc::channel(64);
        let (events, _) = broadcast::channel(256);
        let log_id = format!("{:08x}", rand::random::<u32>());
        let lifecycle = crate::session::Lifecycle::new(events.clone(), log_id.clone());
        let kind = link.kind();
        let link_id = link.id();
        tracing::info!(
            target: "session",
            "[session] session={} link={} id={} local={} peer={}",
            log_id,
            kind,
            link_id,
            endpoint.local_ip,
            endpoint.ip
        );
        let region = options.build_region.clone().unwrap_or_default();
        let calling_enabled = AtomicBool::new(options.publish_calling);
        let session = Self {
            inner: Arc::new(SessionInner {
                log_id,
                account: account.clone(),
                endpoint: endpoint.clone(),
                route: Mutex::new((endpoint.local_ip, endpoint.ip)),
                p2p_link: Mutex::new(None),
                lifecycle,
                close: tokio::sync::Mutex::new(()),
                options,
                commands,
                events,
                peer_short: Mutex::new(String::new()),
                peer_name: Mutex::new(endpoint.name.trim().to_owned()),
                peer_device_type: AtomicU32::new(endpoint.device_type),
                peer_lan: Mutex::new(None),
                peer_lan_port: Mutex::new(None),
                peer_services: Mutex::new(BTreeMap::new()),
                region: Mutex::new(region),
                cast: Arc::new(CastPool::default()),
                calling_enabled,
                extensions: Mutex::new(HashMap::new()),
            }),
        };
        session
            .lifecycle()
            .transition(crate::session::SessionState::Linking { kind });
        let (ready, waiting) = oneshot::channel();
        let actor = PhysicalActor::new(session.clone(), link, receiver, ready)?;
        tokio::spawn(async move {
            // `PhysicalActor::run` unconditionally broadcasts `SessionEvent::Disconnected`
            // before returning, so do not emit a duplicate event here.
            if let Err(error) = actor.run().await {
                tracing::debug!(target: "session", "[session] actor exited with error: {error:#}");
            }
        });
        Ok((session, waiting))
    }

    /// Authenticates Networking over the phone's actual Lyra BLE GATT transport.
    /// Wi-Fi routes remain unset until an authenticated link upgrade supplies them.
    pub async fn connect_ble(
        account: &Account,
        device: &BleDevice,
        options: ConnectOptions,
        mut cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Self> {
        ensure!(!*cancelled.borrow(), "connection cancelled");
        let link = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => anyhow::bail!("connection cancelled"),
            result = link::open_ble(device, options.timeout) => result?,
        };
        if *cancelled.borrow() {
            let _ = link.close().await;
            anyhow::bail!("connection cancelled");
        }
        let endpoint = DeviceEndpoint {
            local_ip: Ipv4Addr::UNSPECIFIED,
            ip: Ipv4Addr::UNSPECIFIED,
            port: 0,
            name: device.name.clone(),
            device_type: device.advertisement.device_type as u32,
            instance: String::new(),
        };
        let timeout = options.timeout;
        let (session, waiting) = Self::start_link(account, &endpoint, options, Box::new(link))?;
        tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => {
                let _ = session.close().await;
                anyhow::bail!("connection cancelled")
            }
            result = tokio::time::timeout(timeout, waiting) => match result {
                Ok(Ok(Ok(()))) => {
                    if *cancelled.borrow() {
                        let _ = session.close().await;
                        anyhow::bail!("connection cancelled");
                    }
                    Ok(session)
                }
                Ok(Ok(Err(error))) => Err(error),
                Ok(Err(_)) => anyhow::bail!("BLE connection ended before Networking came online"),
                Err(_) => {
                    let _ = session.close().await;
                    anyhow::bail!("BLE same-account auth timed out: no Networking success response received")
                }
            },
        }
    }

    async fn wait_ble_lan_info(
        ble_session: &Self,
        cancelled: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<(Option<crate::session::PeerLanInfo>, Option<String>)> {
        let mut events = ble_session.events();
        let mut lan_info = ble_session.peer_lan_info();
        let mut disconnected_reason = None;
        if lan_info.is_none() {
            let wait = tokio::time::sleep(Duration::from_secs(3));
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    biased;
                    _ = wait_cancelled(cancelled) => {
                        let _ = ble_session.close().await;
                        anyhow::bail!("connection cancelled");
                    }
                    _ = &mut wait => break,
                    event = events.recv() => match event {
                        Ok(SessionEvent::Networking { .. }) => {
                            lan_info = ble_session.peer_lan_info();
                            if lan_info.is_some() {
                                break;
                            }
                        }
                        Ok(SessionEvent::Disconnected(reason)) => {
                            disconnected_reason = Some(reason);
                            break;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                        _ => {}
                    }
                }
            }
        }
        Ok((lan_info, disconnected_reason))
    }

    /// BLE → LAN flow: authenticates over unencrypted BLE L2CAP ATT, reads the
    /// phone's LAN KCP endpoint from `Networking` (fields 25/35/36), closes the
    /// bootstrap BLE link, resolves the same-subnet local NIC, and establishes
    /// a primary LAN KCP session.
    pub async fn connect_ble_to_lan(
        account: &Account,
        device: &BleDevice,
        local_ip: Ipv4Addr,
        options: ConnectOptions,
        mut cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Self> {
        ensure!(!*cancelled.borrow(), "connection cancelled");
        let ble_options = ConnectOptions {
            wifi_capabilities: None,
            p2p_device_address: None,
            ..options.clone()
        };
        let ble_session =
            Self::connect_ble(account, device, ble_options, cancelled.clone()).await?;
        let (lan_info, _) = Self::wait_ble_lan_info(&ble_session, &mut cancelled).await?;
        let endpoint_name = ble_session.inner.endpoint.name.clone();
        let endpoint_device_type = ble_session.inner.endpoint.device_type;
        if let Err(error) = ble_session.close().await {
            tracing::debug!("[session] close bootstrap BLE session after LAN resolve: {error:#}");
        }
        ensure!(!*cancelled.borrow(), "connection cancelled");
        let info = lan_info.context(
            "phone did not report LAN IP and KCP port over BLE Networking (ensure phone is connected to Wi-Fi)",
        )?;
        let preferred = (!local_ip.is_unspecified()).then_some(local_ip);
        let resolved_local = match crate::discovery::find_local_ip_in_subnet(info.ip, preferred) {
            Ok(Some(matched)) => {
                if preferred.is_some_and(|p| p != matched) {
                    tracing::info!(
                        target: "session",
                        "[session] BLE -> LAN switching local_ip {} -> {} to match peer subnet {}",
                        local_ip,
                        matched,
                        info.ip,
                    );
                }
                matched
            }
            Ok(None) => match preferred {
                Some(p) => {
                    tracing::warn!(
                        target: "session",
                        "[session] BLE -> LAN no local interface matches peer {} subnet; trying requested local_ip={p}",
                        info.ip,
                    );
                    p
                }
                None => anyhow::bail!(
                    "phone reported LAN address {}, but no local LAN interface in the same subnet was found (ensure phone and PC are on the same Wi-Fi)",
                    info.ip
                ),
            },
            Err(error) => match preferred {
                Some(p) => {
                    tracing::warn!(
                        target: "session",
                        "[session] BLE -> LAN failed to enumerate local interfaces ({error:#}); trying requested local_ip={p}"
                    );
                    p
                }
                None => return Err(error).context("failed to read local LAN interfaces"),
            },
        };
        let endpoint = DeviceEndpoint {
            local_ip: resolved_local,
            ip: info.ip,
            port: info.port,
            name: endpoint_name,
            device_type: endpoint_device_type,
            instance: String::new(),
        };
        tracing::info!(
            target: "session",
            "[session] BLE -> LAN resolved endpoint: local={} peer={}:{} ssid={:?}",
            endpoint.local_ip,
            endpoint.ip,
            endpoint.port,
            info.ssid.as_deref(),
        );
        Self::connect(account, &endpoint, options, cancelled).await
    }

    /// Smart BLE connection: performs a single unencrypted BLE handshake and inspects
    /// the phone's `NetworkingSync` LAN info (fields 25/35/36).
    /// - If the phone reports a LAN IP in the same IPv4 subnet as any local non-loopback
    ///   interface (preferring `preferred_local_ip` if it matches), closes BLE and connects
    ///   over LAN KCP.
    /// - On Linux, a port without an IP allows a short gateway probe over LAN
    ///   while keeping the authenticated BLE session available for fallback.
    /// - Otherwise, for `DeviceProfile::Pc` with an `UpgradeClient`, immediately upgrades
    ///   the already-authenticated BLE session to Wi-Fi Direct (P2P).
    pub async fn connect_ble_smart(
        account: &Account,
        device: &BleDevice,
        preferred_local_ip: Option<Ipv4Addr>,
        upgrader: Option<UpgradeClient>,
        options: ConnectOptions,
        mut cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Self> {
        ensure!(!*cancelled.borrow(), "connection cancelled");
        let is_pc = account.profile() == DeviceProfile::Pc;
        let ble_options = if is_pc && let Some(ref u) = upgrader {
            ConnectOptions {
                wifi_capabilities: Some(u.capabilities()),
                p2p_device_address: Some(u.address().to_owned()),
                ..options.clone()
            }
        } else {
            ConnectOptions {
                wifi_capabilities: None,
                p2p_device_address: None,
                ..options.clone()
            }
        };

        let ble_session =
            Self::connect_ble(account, device, ble_options, cancelled.clone()).await?;
        let (lan_info, disconnected_reason) =
            Self::wait_ble_lan_info(&ble_session, &mut cancelled).await?;

        if *cancelled.borrow() {
            let _ = ble_session.close().await;
            anyhow::bail!("connection cancelled");
        }

        let matched_lan = if let Some(ref info) = lan_info {
            match crate::discovery::find_local_ip_in_subnet(info.ip, preferred_local_ip) {
                Ok(Some(local_ip)) => Some((local_ip, info.clone())),
                Ok(None) => {
                    tracing::info!(
                        target: "session",
                        "[session] smart BLE: phone LAN {}:{} (ssid={:?}) does not match any local subnet; falling back to P2P",
                        info.ip,
                        info.port,
                        info.ssid.as_deref(),
                    );
                    None
                }
                Err(error) => {
                    tracing::warn!(
                        target: "session",
                        "[session] smart BLE: failed to inspect local interfaces: {error:#}"
                    );
                    None
                }
            }
        } else {
            None
        };

        // Without an upgrader, PC LAN connections keep the caller's Wi-Fi settings.
        let lan_options = if is_pc && upgrader.is_none() {
            options
        } else {
            ble_session.inner.options.clone()
        };
        if let Some((local_ip, info)) = matched_lan {
            let endpoint = DeviceEndpoint {
                local_ip,
                ip: info.ip,
                port: info.port,
                ..ble_session.inner.endpoint.clone()
            };
            if let Err(error) = ble_session.close().await {
                tracing::debug!(
                    "[session] close bootstrap BLE session after smart LAN match: {error:#}"
                );
            }
            ensure!(!*cancelled.borrow(), "connection cancelled");
            tracing::info!(
                target: "session",
                "[session] smart BLE -> LAN matched subnet: local={local_ip} peer={}:{} ssid={:?}",
                endpoint.ip,
                endpoint.port,
                info.ssid.as_deref(),
            );
            return Self::connect(account, &endpoint, lan_options, cancelled).await;
        }

        if lan_info.is_none()
            && let Some(reason) = disconnected_reason
        {
            let _ = ble_session.close().await;
            anyhow::bail!("BLE connection disconnected while waiting for network info: {reason}");
        }

        #[cfg(target_os = "linux")]
        if lan_info.is_none()
            && let Some(endpoint) = ble_session.hotspot_endpoint(preferred_local_ip)
        {
            let lan = Self::probe_hotspot(account, &endpoint, lan_options, &mut cancelled).await;
            if let Some(lan) = lan {
                let _ = ble_session.close().await;
                if *cancelled.borrow() {
                    let _ = lan.close().await;
                    anyhow::bail!("connection cancelled");
                }
                return Ok(lan);
            }
            if *cancelled.borrow() {
                let _ = ble_session.close().await;
                anyhow::bail!("connection cancelled");
            }
        }

        if !is_pc {
            let _ = ble_session.close().await;
            anyhow::bail!(
                "OTHER_PC only supports same-LAN connections; ensure phone and PC are on the same Wi-Fi"
            );
        }

        let Some(upgrader) = upgrader else {
            let _ = ble_session.close().await;
            anyhow::bail!(
                "phone and PC are not on the same LAN, and no wireless adapter supporting Wi-Fi Direct was detected"
            );
        };

        tracing::info!(
            target: "session",
            "[session] smart BLE -> P2P upgrading authenticated BLE session={}",
            ble_session.log_id(),
        );
        if let Err(error) = upgrader
            .upgrade_to(
                &ble_session,
                UpgradeTarget::P2p,
                Duration::from_secs(30),
                cancelled,
            )
            .await
        {
            let _ = ble_session.close().await;
            return Err(error);
        }
        Ok(ble_session)
    }

    #[cfg(target_os = "linux")]
    fn hotspot_endpoint(&self, preferred_local_ip: Option<Ipv4Addr>) -> Option<DeviceEndpoint> {
        if self.state().kind() != Some(super::LinkKind::Ble) {
            return None;
        }
        let port = (*self.inner.peer_lan_port.lock().unwrap())?;
        let (local_ip, ip) =
            crate::discovery::find_default_gateway_for_lan(preferred_local_ip).ok()??;
        Some(DeviceEndpoint {
            local_ip,
            ip,
            port,
            ..self.inner.endpoint.clone()
        })
    }

    #[cfg(target_os = "linux")]
    async fn probe_hotspot(
        account: &Account,
        endpoint: &DeviceEndpoint,
        options: ConnectOptions,
        cancelled: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Option<Self> {
        let DeviceEndpoint {
            local_ip, ip, port, ..
        } = endpoint;
        tracing::info!(
            target: "session",
            "[session] smart BLE -> probing hotspot gateway LAN: local={local_ip} peer={ip}:{port}",
        );
        // Cancel the LAN actor explicitly without shortening subsequent channel timeouts.
        let (stop, rx) = tokio::sync::watch::channel(false);
        let probe = Self::connect(account, endpoint, options, rx);
        tokio::pin!(probe);
        tokio::select! {
            biased;
            reason = tokio::time::timeout(Duration::from_secs(2), wait_cancelled(cancelled)) => {
                stop.send_replace(true);
                let _ = probe.await;
                if reason.is_err() {
                    tracing::info!(target: "session",
                        "[session] smart BLE -> hotspot gateway {ip}:{port} timed out; falling back to P2P");
                }
                None
            }
            result = &mut probe => match result {
                Ok(lan) => {
                    tracing::info!(target: "session",
                        "[session] smart BLE -> hotspot gateway LAN connected: local={local_ip} peer={ip}:{port}");
                    Some(lan)
                }
                Err(error) => {
                    tracing::info!(target: "session",
                        "[session] smart BLE -> hotspot gateway {ip}:{port} failed ({error:#}); falling back to P2P");
                    None
                }
            },
        }
    }

    pub fn account(&self) -> &Account {
        &self.inner.account
    }
    /// Lifecycle state is written only by `session::lifecycle`.
    pub fn state(&self) -> crate::session::SessionState {
        self.inner.lifecycle.state()
    }
    /// Stable short id attached to every log line of this session.
    pub fn log_id(&self) -> &str {
        &self.inner.log_id
    }
    /// Active physical medium, derived from the lifecycle single source of truth.
    pub fn link_kind(&self) -> Option<crate::session::LinkKind> {
        self.inner.lifecycle.link_kind()
    }
    pub(crate) fn lifecycle(&self) -> &crate::session::Lifecycle {
        &self.inner.lifecycle
    }
    /// PC and OTHER_PC identities use Windows-compatible SDK channels.
    pub(crate) fn sdk_platform(&self) -> SdkPlatform {
        SdkPlatform::Windows
    }
    pub fn local_ip(&self) -> Ipv4Addr {
        self.inner.route.lock().unwrap().0
    }
    pub fn peer_ip(&self) -> Ipv4Addr {
        self.inner.route.lock().unwrap().1
    }
    pub fn peer_port(&self) -> Option<u16> {
        (self.inner.endpoint.port != 0).then_some(self.inner.endpoint.port)
    }
    pub(crate) fn primary_peer_ip(&self) -> Ipv4Addr {
        self.inner.endpoint.ip
    }
    pub(crate) fn set_link_route(&self, local: Ipv4Addr, remote: Ipv4Addr) {
        *self.inner.route.lock().unwrap() = (local, remote);
    }
    pub(crate) fn local_ip_for_peer(&self, peer_ip: Ipv4Addr) -> Ipv4Addr {
        let (route_local, route_peer) = *self.inner.route.lock().unwrap();
        if route_peer == peer_ip && !route_local.is_unspecified() {
            return route_local;
        }
        if self.inner.endpoint.ip == peer_ip && !self.inner.endpoint.local_ip.is_unspecified() {
            return self.inner.endpoint.local_ip;
        }
        Ipv4Addr::UNSPECIFIED
    }
    pub(crate) fn retain_p2p_link(&self, link: DirectGroup) {
        if let Some(previous) = self.inner.p2p_link.lock().unwrap().replace(link) {
            tokio::spawn(async move {
                let _ = previous.close().await;
            });
        }
    }
    pub(crate) fn release_p2p_link(&self) {
        if let Some(link) = self.inner.p2p_link.lock().unwrap().take() {
            tokio::spawn(async move {
                let _ = link.close().await;
            });
        }
    }
    pub fn peer_short_id(&self) -> String {
        self.inner.peer_short.lock().unwrap().clone()
    }
    /// Stable unique peer device identifier across LAN / BLE / P2P reconnects.
    pub fn peer_device_id(&self) -> String {
        let short = self.peer_short_id();
        if !short.is_empty() {
            return short;
        }
        let instance = self.inner.endpoint.instance.trim();
        if !instance.is_empty() {
            return instance.to_owned();
        }
        let ip = self.peer_ip();
        if !ip.is_unspecified() {
            return ip.to_string();
        }
        self.log_id().to_owned()
    }
    /// Human-readable peer device name learned from protocol handshake or discovery.
    pub fn peer_display_name(&self) -> String {
        let learned = self.inner.peer_name.lock().unwrap().clone();
        if !learned.trim().is_empty() {
            return learned;
        }
        let endpoint = self.inner.endpoint.name.trim();
        if !endpoint.is_empty() {
            return endpoint.to_owned();
        }
        self.peer_device_id()
    }
    /// Peer device type code (e.g. `1` = phone, `3` = tablet, `0` = unknown).
    pub fn peer_device_type(&self) -> u32 {
        self.inner.peer_device_type.load(Ordering::Acquire)
    }
    /// Whether the peer advertises cross-device calling support (phones default to supported;
    /// non-phone devices like Wi-Fi tablets only if they publish calling services).
    pub fn peer_supports_calling(&self) -> bool {
        let services = self.inner.peer_services.lock().unwrap();
        let has_service = services
            .keys()
            .any(|k| k.ends_with(":relayCall") || k.ends_with(":DistAudioService"));
        if has_service {
            return true;
        }
        let dtype = self.peer_device_type();
        dtype == 0 || dtype == 1
    }
    /// Explicit Linux network interface name for a specific link kind (`Some("hcp2pN")` for P2P, `None` for LAN).
    pub fn bind_iface_for_link(&self, kind: crate::session::LinkKind) -> Option<String> {
        (kind == crate::session::LinkKind::Direct)
            .then(|| self.p2p_iface())
            .flatten()
    }
    /// Explicit Linux network interface name for the active P2P link (e.g. `hcp2p0`),
    /// avoiding subnet collisions when multiple concurrent P2P groups share `192.168.49.0/24`.
    pub fn bind_iface(&self) -> Option<String> {
        self.link_kind()
            .and_then(|kind| self.bind_iface_for_link(kind))
    }
    pub(crate) fn p2p_iface(&self) -> Option<String> {
        self.inner
            .p2p_link
            .lock()
            .unwrap()
            .as_ref()
            .map(|g| g.interface().to_owned())
    }
    pub(crate) fn update_peer_identity(&self, name: Option<&str>, device_type: Option<u32>) {
        if let Some(raw) = name {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                *self.inner.peer_name.lock().unwrap() = trimmed.to_owned();
            }
        }
        if let Some(dtype) = device_type
            && dtype != 0
        {
            self.inner.peer_device_type.store(dtype, Ordering::Release);
        }
    }
    fn peer_lan_info(&self) -> Option<crate::session::PeerLanInfo> {
        self.inner.peer_lan.lock().unwrap().clone()
    }
    pub(crate) fn peer_service_data(&self, unique_name: &str) -> Option<Vec<u8>> {
        self.inner
            .peer_services
            .lock()
            .unwrap()
            .get(unique_name)
            .cloned()
    }
    pub fn events(&self) -> broadcast::Receiver<SessionEvent> {
        self.inner.events.subscribe()
    }
    /// Lazily created per-session state owned by a feature module.
    pub(crate) fn extension<T>(&self) -> Arc<T>
    where
        T: Any + Send + Sync + Default + 'static,
    {
        let mut extensions = self.inner.extensions.lock().unwrap();
        extensions
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Arc::new(T::default()))
            .clone()
            .downcast::<T>()
            .unwrap_or_else(|_| unreachable!("session extension type id mismatch"))
    }
    pub(crate) fn report_phase(&self, phase: impl Into<String>) {
        let _ = self.inner.events.send(SessionEvent::Phase(phase.into()));
    }
    pub(crate) fn report_failure(&self, stage: impl Into<String>, reason: impl Into<String>) {
        let stage = stage.into();
        let reason = reason.into();
        let _ = self.inner.events.send(SessionEvent::Failed {
            stage: stage.clone(),
            reason: reason.clone(),
        });
        tracing::warn!(
            target: "session",
            "[session] failed stage={stage} reason={reason}"
        );
    }
    pub(crate) async fn open_channel(
        &self,
        service: &str,
        trust: u32,
        platform: SdkPlatform,
    ) -> Result<Channel> {
        self.open_channel_with_data(service, trust, platform, "")
            .await
    }
    /// One CAST SDK connection per session, with an independent lease for each
    /// screen owner. Near-field upgrades retain it until the session closes.
    /// Cloning a Channel preserves its existing lease.
    pub(crate) async fn open_cast(&self) -> Result<Channel> {
        let pool = self.inner.cast.clone();
        let mut current = pool.current.lock().await;
        let active_kind = self.link_kind();
        let shared = match current.as_ref().filter(|shared| {
            !shared.channel.inner.closed.load(Ordering::Acquire)
                && !shared.channel.inner.commands.is_closed()
                && (shared.users.load(Ordering::Acquire) > 0
                    || active_kind.is_none_or(|kind| shared.channel.link_kind() == kind))
        }) {
            Some(shared) => shared.clone(),
            None => {
                if let Some(previous) = current.take() {
                    let _ = previous.channel.close_transport().await;
                }
                let channel = self
                    .open_channel(super::CAST_SERVICE, super::TRUST_PAIR, self.sdk_platform())
                    .await?;
                let shared = Arc::new(CastShared {
                    channel,
                    users: AtomicUsize::new(0),
                });
                *current = Some(shared.clone());
                shared
            }
        };
        shared.users.fetch_add(1, Ordering::AcqRel);
        let initial = shared.channel.subscribe();
        let inner = shared.channel.inner.clone();
        drop(current);
        Ok(Channel {
            inner,
            lease: Some(Arc::new(CastLease {
                shared,
                released: AtomicBool::new(false),
                initial: Mutex::new(Some(initial)),
            })),
        })
    }
    /// Close the cached shared CAST transport so the peer clears mirror-active state
    /// (such as incoming call relay suppression after a desktop mirror closes).
    pub(crate) async fn close_cast_transport(&self) {
        let shared = self.inner.cast.current.lock().await.take();
        if let Some(shared) = shared {
            tracing::info!(
                "[cast={}] closing shared CAST transport to clear peer mirror state",
                shared.channel.id()
            );
            let _ = shared.channel.close_transport().await;
        }
    }
    /// Ask the actor to resend the SDK port request for a channel that the
    /// phone confirmed only after our first attempt.
    pub(crate) async fn retry_sdk(&self, full: u32) {
        let _ = self.inner.commands.send(Command::RetrySdk { full }).await;
    }
    pub(crate) async fn open_channel_with_data(
        &self,
        service: &str,
        trust: u32,
        platform: SdkPlatform,
        user_data: &str,
    ) -> Result<Channel> {
        if let Some(kind) = self.link_kind()
            && let Err(error) = crate::session::policy::check(service, kind)
        {
            self.report_failure("policy", format!("{error:#}"));
            return Err(error);
        }
        let (reply, wait) = oneshot::channel();
        self.inner
            .commands
            .send(Command::Open {
                service: service.into(),
                trust,
                platform,
                user_data: user_data.into(),
                reply,
            })
            .await
            .context("connection is closed")?;
        tokio::time::timeout(self.inner.options.timeout, wait)
            .await
            .context("timed out establishing service channel")?
            .context("service channel setup interrupted")?
    }
    /// Wait for one reverse SDK channel. Ready channels are retained until claimed.
    pub(crate) async fn accept_channel(&self, service: &str) -> Result<Channel> {
        ensure!(
            INCOMING.contains(&service),
            "unregistered inbound service {service}"
        );
        let (reply, wait) = oneshot::channel();
        self.inner
            .commands
            .send(Command::Accept {
                service: service.into(),
                reply,
            })
            .await
            .context("connection is closed")?;
        let channel = wait.await.context("inbound channel wait interrupted")??;
        if let Err(error) = crate::session::policy::check(service, channel.link_kind()) {
            self.report_failure("policy", format!("{error:#}"));
            let _ = channel.close().await;
            return Err(error);
        }
        Ok(channel)
    }
    pub(crate) async fn send_networking(&self, module: u8, data: &[u8]) -> Result<()> {
        let (reply, wait) = oneshot::channel();
        self.inner
            .commands
            .send(Command::Networking {
                module,
                data: data.to_vec(),
                reply,
            })
            .await
            .context("connection is closed")?;
        wait.await?
    }
    pub(crate) async fn begin_link_upgrade(&self, query: &[u8], timeout: Duration) -> Result<u32> {
        let (reply, wait) = oneshot::channel();
        self.inner
            .commands
            .send(Command::BeginLinkUpgrade {
                query: query.to_vec(),
                timeout,
                reply,
            })
            .await?;
        wait.await?
    }
    pub(crate) async fn cancel_link_upgrade(&self, full: u32) -> Result<()> {
        let (reply, wait) = oneshot::channel();
        self.inner
            .commands
            .send(Command::CancelLinkUpgrade { full, reply })
            .await?;
        wait.await?
    }
    pub(crate) async fn cancel_active_link_upgrade(&self) -> Result<()> {
        let (reply, wait) = oneshot::channel();
        self.inner
            .commands
            .send(Command::CancelActiveLinkUpgrade { reply })
            .await?;
        wait.await?
    }
    pub(crate) async fn upgrade_physical(
        &self,
        params: crate::session::UpgradePhysicalParams,
    ) -> Result<()> {
        params.io.socket.connect(params.io.peer).await?;
        let (reply, wait) = oneshot::channel();
        self.inner
            .commands
            .send(Command::UpgradePhysical {
                params: Box::new(params),
                reply,
            })
            .await?;
        wait.await?
    }
    /// Add/update an active business service, or withdraw it with None.
    pub(crate) async fn set_service(
        &self,
        app_name: &str,
        service_name: &str,
        data: Option<&[u8]>,
    ) -> Result<()> {
        let (reply, wait) = oneshot::channel();
        self.inner
            .commands
            .send(Command::SetService {
                app: app_name.to_owned(),
                name: service_name.to_owned(),
                data: data.map(<[u8]>::to_vec),
                reply,
            })
            .await
            .context("Networking is closed; cannot update service registration")?;
        wait.await?
    }
    /// Toggle local acceptance of inbound UniversalClipboard channels without
    /// withdrawing `pcmanager:universalClipboard` from Networking discovery.
    pub(crate) async fn set_clipboard_active(&self, active: bool) -> Result<()> {
        let (reply, wait) = oneshot::channel();
        self.inner
            .commands
            .send(Command::SetClipboardActive { active, reply })
            .await
            .context("Networking is closed; cannot update clipboard state")?;
        wait.await
            .context("Networking closed before clipboard state updated")
    }
    /// Publish the PC-side hardware service after Networking is up. Doing it
    /// in the initial NetworkDevice makes the phone open a reverse logical
    /// while the Physical/auth handshake is still in flight.
    pub(crate) async fn publish_camera_services(&self) -> Result<()> {
        self.set_service("com.milink.service", "distributedHardware", Some(&[]))
            .await?;
        self.set_service("com.milink.service", "cameraCommand", Some(&[1, 1, 1, 1]))
            .await?;
        Ok(())
    }
    pub(crate) fn calling_enabled(&self) -> bool {
        self.inner.calling_enabled.load(Ordering::Acquire)
    }
    pub(crate) fn device_name(&self) -> &str {
        &self.inner.options.device_name
    }
    /// Publish or withdraw the Lyra services required for cross-device calling.
    pub async fn set_calling_services(&self, enabled: bool) -> Result<()> {
        self.inner.calling_enabled.store(enabled, Ordering::Release);
        let ver = crate::protocol::messages::calling::RELAY_SERVICE_VERSION;
        let relay_data = enabled.then_some(ver.as_slice());
        let empty = enabled.then_some(&[][..]);
        self.set_service("com.windows.phone", "relayCall", relay_data)
            .await?;
        self.set_service("com.miui.audiomonitor", "DistAudioService", empty)
            .await?;
        let meta_ver = if enabled { [1u8, 0u8] } else { [0u8, 0u8] };
        self.set_service(
            "com.milink.service",
            "publicMetadataVersion",
            Some(&meta_ver),
        )
        .await?;
        Ok(())
    }
    pub async fn close(&self) -> Result<()> {
        let _closing = self.inner.close.lock().await;
        let (reply, wait) = oneshot::channel();
        let result = if self
            .inner
            .commands
            .send(Command::Close(reply))
            .await
            .is_err()
        {
            Ok(())
        } else {
            wait.await
                .context("session close acknowledgement interrupted")
                .and_then(|result| result)
        };
        let link = self.inner.p2p_link.lock().unwrap().take();
        let released = if let Some(link) = link {
            link.close().await
        } else {
            Ok(())
        };
        result.and(released)
    }
}
