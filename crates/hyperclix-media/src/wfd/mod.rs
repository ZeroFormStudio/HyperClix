//! WFD RTSP/RTP client and RTP sequence diagnostics.
use super::{
    BridgeControl,
    rtsp::{parse_rtsp, rtsp_request, rtsp_send},
};
use crate::Result;
use anyhow::Context;
use std::{
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    net::{TcpStream, UdpSocket},
    sync::mpsc,
};

mod handlers;
pub(crate) use handlers::rtp_payload;
use handlers::{RtpState, RtspState, wfd_capabilities};

/// Connect an RTSP TCP stream bound to `local_ip` (when specified) and pinned to `iface`
/// so traffic always traverses the intended P2P / station interface even with overlapping subnets.
pub(crate) async fn connect_tcp_bound(
    local_ip: Ipv4Addr,
    peer: Ipv4Addr,
    port: u16,
    iface: Option<&str>,
    timeout: Duration,
) -> Result<TcpStream> {
    let stream = tokio::time::timeout(
        timeout,
        crate::net::connect_tcp(local_ip, peer, port, iface),
    )
    .await
    .context("RTSP connection timed out")??;
    Ok(stream)
}

/// Bind an RFC 3550 adjacent `(even RTP, odd RTCP = RTP + 1)` UDP socket pair, retrying
/// if the companion port happens to be in use.
///
/// Receive-only sinks (`bind_rtp_local = false`) keep `rtp` wildcard-bound on LAN
/// (`iface = None`) for multi-NIC hosts and pin to `iface` on concurrent Wi-Fi Direct
/// (`hcp2pN`). Outbound sources (`bind_rtp_local = true`) bind both sockets to `local_ip`
/// and pin both via `SO_BINDTODEVICE` so TUN proxies never hijack peer media packets.
pub(super) async fn bind_rtp_rtcp_pair(
    local_ip: Ipv4Addr,
    iface: Option<&str>,
    bind_rtp_local: bool,
) -> Result<(UdpSocket, UdpSocket, u16)> {
    let bind_ip = if bind_rtp_local {
        local_ip
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    let mut last_err = None;
    for _ in 0..16 {
        let first = UdpSocket::bind((bind_ip, 0)).await?;
        let first_port = first.local_addr()?.port();
        let pair = if first_port % 2 == 0 {
            UdpSocket::bind((bind_ip, first_port + 1))
                .await
                .map(|rtcp| (first, rtcp, first_port))
        } else if first_port > 1 {
            let even_port = first_port - 1;
            UdpSocket::bind((bind_ip, even_port))
                .await
                .map(|rtp| (rtp, first, even_port))
        } else {
            continue;
        };
        match pair {
            Ok((rtp, rtcp, rtp_port)) => {
                let rtp_pin_ip = if bind_rtp_local {
                    local_ip
                } else {
                    Ipv4Addr::UNSPECIFIED
                };
                crate::net::bind_device(&rtp, iface, rtp_pin_ip);
                crate::net::bind_device(&rtcp, iface, local_ip);
                socket2::SockRef::from(&rtp).set_recv_buffer_size(2 * 1024 * 1024)?;
                return Ok((rtp, rtcp, rtp_port));
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.map(anyhow::Error::from).unwrap_or_else(|| {
        anyhow::anyhow!("failed to bind adjacent even/odd RTP/RTCP UDP port pair")
    }))
}

pub(super) async fn wfd(
    mut socket: TcpStream,
    rtp: UdpSocket,
    rtcp: UdpSocket,
    peer: Ipv4Addr,
    camera: Option<crate::CameraFeed>,
    tx: mpsc::Sender<Vec<u8>>,
    control: Arc<BridgeControl>,
) -> Result<()> {
    let port = rtp.local_addr()?.port();
    let rtcp_port = rtcp.local_addr()?.port();
    let mut rtp_state = RtpState::new(camera, control.clone(), tx);
    let mut rtsp_state = RtspState::new(
        wfd_capabilities(port, camera),
        port,
        rtcp_port,
        format!(
            "rtsp://{}:{}/wfd1.0/streamid=0",
            peer,
            socket.peer_addr()?.port()
        ),
        control.clone(),
    );
    let mut buffer = Vec::new();
    let mut tcp_buf = vec![0; 65536];
    let mut udp_buf = vec![0; 65536];
    let mut rtcp_buf = vec![0; 2048];
    let result = async {
    loop {
        if control.stopped.load(Ordering::Acquire) {
            break;
        }
        if let Some(session) = &rtsp_state.session
            && control.keyframe_requested.swap(false, Ordering::AcqRel)
        {
            rtsp_state.sequence += 1;
            rtsp_state
                .sent
                .insert(rtsp_state.sequence, "SET_PARAMETER".to_string());
            rtsp_send(
                &mut socket,
                &format!("SET_PARAMETER {} RTSP/1.0", rtsp_state.url),
                &[
                    ("CSeq", rtsp_state.sequence.to_string()),
                    ("Session", session.clone()),
                ],
                "wfd_idr_request\r\n",
            )
            .await?;
            tracing::info!(
                "[media={:p}] RTSP keyframe requested: cseq={} session={session}",
                Arc::as_ptr(&control),
                rtsp_state.sequence
            );
        }
        tokio::select! {
            _ = control.wait_stopped() => { break; }
            _ = control.keyframe_wake.notified() => { continue; }
            n = socket.read(&mut tcp_buf) => {
                let n = n?;
                if n == 0 {
                    tracing::info!("[media={:p}] phone closed RTSP session", Arc::as_ptr(&control));
                    break;
                }
                buffer.extend_from_slice(&tcp_buf[..n]);
            }
            packet = rtp.recv_from(&mut udp_buf) => {
                let (n, sender) = match packet {
                    Ok(v) => v,
                    Err(err) => {
                        tracing::warn!(
                            "[media={:p}] RTP recv_from error (ignoring): {err}",
                            Arc::as_ptr(&control)
                        );
                        continue;
                    }
                };
                if sender.ip() != IpAddr::V4(peer) {
                    continue;
                }
                let payload = match rtp_payload(&udp_buf[..n]) {
                    Ok(payload) => payload,
                    Err(err) => {
                        tracing::warn!(
                            "[media={:p}] ignoring damaged RTP packet ({n} bytes): {err:#}",
                            Arc::as_ptr(&control)
                        );
                        continue;
                    }
                };
                rtp_state.handle_packet(&udp_buf[..n], payload).await?;
            }
            packet = rtcp.recv_from(&mut rtcp_buf) => {
                let (_, sender) = match packet {
                    Ok(v) => v,
                    Err(err) => {
                        tracing::warn!(
                            "[media={:p}] RTCP recv_from error (ignoring): {err}",
                            Arc::as_ptr(&control)
                        );
                        continue;
                    }
                };
                if sender.ip() != IpAddr::V4(peer) {
                    continue;
                }
                if let Err(err) = rtcp.send_to(&[0x80, 201, 0, 1, 0x58, 0x43, 0x4c, 0x42], sender).await {
                    tracing::warn!(
                        "[media={:p}] RTCP send_to {sender} failed (ignoring): {err}",
                        Arc::as_ptr(&control)
                    );
                }
            }
        }
        while let Some(message) = parse_rtsp(&mut buffer)? {
            rtsp_state.handle(&mut socket, message).await?;
        }
    }
    Ok::<(), anyhow::Error>(())
    }.await;
    if let Some(session) = rtsp_state.session {
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            if rtsp_request(
                &mut socket,
                &mut rtsp_state.sequence,
                &mut rtsp_state.sent,
                "TEARDOWN",
                &rtsp_state.url,
                vec![("Session", session)],
            )
            .await
            .is_ok()
            {
                let _ = socket.read(&mut tcp_buf).await;
            }
        })
        .await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn connect_tcp_bound_supports_explicit_and_unspecified_local_ip() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move {
            let _ = listener.accept().await.unwrap();
            let _ = listener.accept().await.unwrap();
        });

        let bound = connect_tcp_bound(
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::LOCALHOST,
            port,
            None,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(
            bound.local_addr().unwrap().ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );

        let unbound = connect_tcp_bound(
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::LOCALHOST,
            port,
            None,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(unbound.peer_addr().unwrap().port(), port);
        accept_task.await.unwrap();
    }

    #[tokio::test]
    async fn bind_rtp_rtcp_pair_binds_adjacent_even_odd_ports() {
        let (rtp, rtcp, rtp_port) = bind_rtp_rtcp_pair(Ipv4Addr::UNSPECIFIED, None, false)
            .await
            .unwrap();
        let rtp_addr = rtp.local_addr().unwrap();
        let rtcp_addr = rtcp.local_addr().unwrap();
        assert_eq!(rtp_addr.ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(rtcp_addr.ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(rtp_port % 2, 0);
        assert_eq!(rtp_addr.port(), rtp_port);
        assert_eq!(rtcp_addr.port(), rtp_port + 1);

        let (src_rtp, src_rtcp, src_port) = bind_rtp_rtcp_pair(Ipv4Addr::LOCALHOST, None, true)
            .await
            .unwrap();
        assert_eq!(
            src_rtp.local_addr().unwrap().ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            src_rtcp.local_addr().unwrap().ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(src_port % 2, 0);
        assert_eq!(src_rtp.local_addr().unwrap().port(), src_port);
        assert_eq!(src_rtcp.local_addr().unwrap().port(), src_port + 1);
    }
}
