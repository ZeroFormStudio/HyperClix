//! Daemon-side WFD RTSP/RTP receiver forwarding raw compressed streams over a
//! Unix `socketpair` (`OwnedFd` handed to frontends over Session D-Bus).
use super::{
    CameraFeed, Control,
    wfd::{bind_rtp_rtcp_pair, connect_tcp_bound, wfd},
};
use crate::Result;
use anyhow::Context;
use std::{
    io,
    net::Ipv4Addr,
    os::unix::net::UnixStream as StdUnixStream,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::UnixStream as TokioUnixStream,
    sync::{mpsc, watch},
    task::JoinHandle,
};

/// Daemon-side WFD RTSP/RTP receiver that forwards the raw compressed stream
/// (MPEG-TS for screens or elementary H.264/HEVC for camera) into a Unix
/// `socketpair` write half whose peer `OwnedFd` is handed to a UI over D-Bus.
pub struct WfdBridge {
    control: Arc<Control>,
    closed_rx: watch::Receiver<bool>,
    network: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
}

impl WfdBridge {
    pub async fn start_screen(
        local_ip: Ipv4Addr,
        iface: Option<&str>,
        peer: Ipv4Addr,
        port: u16,
        peer_writer: StdUnixStream,
    ) -> Result<Self> {
        Self::start_inner(local_ip, iface, peer, port, None, peer_writer).await
    }

    pub async fn start_camera(
        local_ip: Ipv4Addr,
        iface: Option<&str>,
        feed: CameraFeed,
        peer_writer: StdUnixStream,
    ) -> Result<Self> {
        Self::start_inner(local_ip, iface, feed.ip, feed.port, Some(feed), peer_writer).await
    }

    async fn start_inner(
        local_ip: Ipv4Addr,
        iface: Option<&str>,
        peer: Ipv4Addr,
        port: u16,
        camera: Option<CameraFeed>,
        peer_writer: StdUnixStream,
    ) -> Result<Self> {
        peer_writer
            .set_nonblocking(true)
            .context("failed to set media socketpair non-blocking")?;
        let mut sink = TokioUnixStream::from_std(peer_writer)
            .context("failed to register media socketpair")?;
        let rtsp = connect_tcp_bound(local_ip, peer, port, iface, Duration::from_secs(5)).await?;
        let (rtp, rtcp, rtp_port) = bind_rtp_rtcp_pair(iface).await?;
        let control = Control::new();
        let (closed_tx, closed_rx) = watch::channel(false);
        tracing::info!(
            "[media-bridge={:p}] RTSP={peer}:{port} (local={local_ip}) RTP={}:{rtp_port}",
            Arc::as_ptr(&control),
            Ipv4Addr::UNSPECIFIED
        );
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(256);
        let c = control.clone();
        let closed_net = closed_tx.clone();
        let network = tokio::spawn(async move {
            if let Err(e) = wfd(rtsp, rtp, rtcp, peer, camera, tx, c.clone()).await
                && !c.stopped.load(Ordering::Acquire)
            {
                c.fail(format!("RTSP/RTP: {e:#}"));
            }
            closed_net.send_replace(true);
        });
        let c_writer = control.clone();
        let closed_writer = closed_tx;
        let writer = tokio::spawn(async move {
            let mut probe = [0u8; 1];
            loop {
                let chunk = tokio::select! {
                    _ = c_writer.wait_stopped() => break,
                    maybe_chunk = rx.recv() => match maybe_chunk {
                        Some(chunk) => chunk,
                        None => break,
                    },
                    ready = sink.readable() => match ready {
                        Ok(()) => match sink.try_read(&mut probe) {
                            Ok(0) => {
                                tracing::info!(
                                    "[media-bridge={:p}] downstream fd EOF; stopping WFD",
                                    Arc::as_ptr(&c_writer)
                                );
                                c_writer.stopped.store(true, Ordering::Release);
                                c_writer.wake.notify_waiters();
                                break;
                            }
                            Ok(_) => continue,
                            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                            Err(err) => {
                                tracing::info!(
                                    "[media-bridge={:p}] downstream fd read error ({err}); stopping WFD",
                                    Arc::as_ptr(&c_writer)
                                );
                                c_writer.stopped.store(true, Ordering::Release);
                                c_writer.wake.notify_waiters();
                                break;
                            }
                        },
                        Err(_) => {
                            c_writer.stopped.store(true, Ordering::Release);
                            c_writer.wake.notify_waiters();
                            break;
                        }
                    },
                };
                if c_writer.stopped.load(Ordering::Acquire) {
                    break;
                }
                let write_outcome = tokio::select! {
                    res = sink.write_all(&chunk) => Some(res),
                    _ = c_writer.wait_stopped() => None,
                };
                match write_outcome {
                    Some(Ok(())) => {}
                    Some(Err(err)) => {
                        tracing::info!(
                            "[media-bridge={:p}] downstream fd closed ({err}); stopping WFD",
                            Arc::as_ptr(&c_writer)
                        );
                        c_writer.stopped.store(true, Ordering::Release);
                        c_writer.wake.notify_waiters();
                        break;
                    }
                    None => break,
                }
            }
            let _ = sink.shutdown().await;
            closed_writer.send_replace(true);
        });
        Ok(Self {
            control,
            closed_rx,
            network: Some(network),
            writer: Some(writer),
        })
    }

    /// Request a fresh IDR keyframe from the phone's WFD RTSP encoder.
    pub fn request_keyframe(&self) {
        self.control.request_keyframe();
    }

    /// Returns a latch receiver that transitions to `true` once the bridge ends
    /// (safe against missed notifications even if already closed).
    pub fn closed_watcher(&self) -> watch::Receiver<bool> {
        self.closed_rx.clone()
    }

    pub async fn close(mut self) -> Result<()> {
        self.control.stopped.store(true, Ordering::Release);
        self.control.wake.notify_waiters();
        if let Some(mut task) = self.writer.take()
            && tokio::time::timeout(Duration::from_millis(200), &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
        }
        if let Some(mut task) = self.network.take()
            && tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
        }
        Ok(())
    }
}

impl Drop for WfdBridge {
    fn drop(&mut self) {
        self.control.stopped.store(true, Ordering::Release);
        self.control.wake.notify_waiters();
        if let Some(task) = self.writer.take() {
            task.abort();
        }
        if let Some(task) = self.network.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn close_does_not_deadlock_when_downstream_socket_is_unread() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Keep the RTSP socket open without replying so close() must cancel cleanly.
        let _server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let (peer_writer, _unread_reader) = StdUnixStream::pair().unwrap();
        let bridge = WfdBridge::start_screen(
            Ipv4Addr::LOCALHOST,
            None,
            Ipv4Addr::LOCALHOST,
            port,
            peer_writer,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), bridge.close())
            .await
            .expect("WfdBridge::close() must not deadlock")
            .unwrap();
    }
}
