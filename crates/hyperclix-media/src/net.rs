//! Interface-bound LAN/Direct socket helpers.
//!
//! Binding sockets with `SO_BINDTODEVICE` on Linux ensures LAN and Wi-Fi Direct
//! traffic bypasses policy-routing TUN proxies that otherwise hijack replies to
//! private LAN peers.
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::fd::AsFd,
};
use tokio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};

/// Resolve the local network interface name that owns `local_ip`.
pub fn iface_for_ip(local_ip: Ipv4Addr) -> Option<String> {
    if local_ip.is_unspecified() {
        return None;
    }
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find(|iface| iface.ip() == IpAddr::V4(local_ip))
        .map(|iface| iface.name)
}

/// Best-effort `SO_BINDTODEVICE` pinning `socket` to an explicit interface (when provided)
/// or to the interface owning `local_ip`.
pub fn bind_device<S: AsFd>(socket: &S, iface: Option<&str>, local_ip: Ipv4Addr) {
    #[cfg(target_os = "linux")]
    {
        let resolved = iface
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .or_else(|| iface_for_ip(local_ip));
        if let Some(name) = resolved
            && let Err(err) = socket2::SockRef::from(socket).bind_device(Some(name.as_bytes()))
        {
            tracing::debug!("[net] SO_BINDTODEVICE({name}) for {local_ip} skipped: {err}");
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (socket, iface, local_ip);
}

/// Bind a UDP socket on `(local_ip, port)` and pin it to `iface` (or `local_ip`'s interface).
pub async fn bind_udp(local_ip: Ipv4Addr, port: u16, iface: Option<&str>) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind((local_ip, port)).await?;
    bind_device(&socket, iface, local_ip);
    Ok(socket)
}

/// Bind a TCP listener on `(local_ip, port)` pinned to `iface` (or `local_ip`'s interface).
pub fn bind_tcp_listener(
    local_ip: Ipv4Addr,
    port: u16,
    iface: Option<&str>,
) -> io::Result<TcpListener> {
    let socket = TcpSocket::new_v4()?;
    socket.set_reuseaddr(true)?;
    bind_device(&socket, iface, local_ip);
    socket.bind(SocketAddr::from((local_ip, port)))?;
    socket.listen(128)
}

/// Connect an outbound TCP stream bound to `local_ip` (when specified) and pinned to `iface`.
pub async fn connect_tcp(
    local_ip: Ipv4Addr,
    peer: Ipv4Addr,
    port: u16,
    iface: Option<&str>,
) -> io::Result<TcpStream> {
    let socket = TcpSocket::new_v4()?;
    if !local_ip.is_unspecified() || iface.is_some_and(|s| !s.trim().is_empty()) {
        bind_device(&socket, iface, local_ip);
    }
    if !local_ip.is_unspecified() {
        socket.bind(SocketAddr::from((local_ip, 0)))?;
    }
    socket.connect(SocketAddr::from((peer, port))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bind_helpers_pin_loopback_and_accept_unspecified() {
        assert!(iface_for_ip(Ipv4Addr::UNSPECIFIED).is_none());
        assert!(iface_for_ip(Ipv4Addr::LOCALHOST).is_some());

        let udp = bind_udp(Ipv4Addr::LOCALHOST, 0, None).await.unwrap();
        assert_eq!(
            udp.local_addr().unwrap().ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );

        let listener = bind_tcp_listener(Ipv4Addr::LOCALHOST, 0, None).unwrap();
        assert_eq!(
            listener.local_addr().unwrap().ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
    }
}
