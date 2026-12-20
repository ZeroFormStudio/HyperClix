//! Bidirectional WFD RTSP/RTP + AES-128-ECB call audio endpoints (`CallAudioSink` & `CallAudioSource`).
pub mod codec;
#[cfg(feature = "call-audio")]
mod pw_io;
mod sink;
mod source;

use crate::{
    Result,
    net::bind_tcp_listener,
    rtsp::rtsp_send,
    wfd::{bind_rtp_rtcp_pair, connect_tcp_bound},
};
use anyhow::Context;
use rand::RngCore;
use std::{
    net::Ipv4Addr,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};
use tokio::{net::TcpStream, task::JoinHandle};

struct TaskGuard(Option<JoinHandle<()>>);

impl TaskGuard {
    fn stop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Receives remote caller audio (WFD RTSP/RTP -> AES-128-ECB -> PipeWire playback).
pub struct CallAudioSink(TaskGuard);

impl CallAudioSink {
    pub async fn start(
        local_ip: Ipv4Addr,
        iface: Option<&str>,
        peer_ip: Ipv4Addr,
        peer_port: u16,
        key: [u8; 16],
    ) -> Result<Self> {
        let rtsp =
            connect_tcp_bound(local_ip, peer_ip, peer_port, iface, Duration::from_secs(5)).await?;
        let (rtp, rtcp, _rtp_port) = bind_rtp_rtcp_pair(iface).await?;
        let task = tokio::spawn(async move {
            if let Err(err) = sink::run_sink(rtsp, rtp, rtcp, peer_ip, key).await {
                tracing::warn!("[call-audio] sink ended with error: {err:#}");
            }
        });
        Ok(Self(TaskGuard(Some(task))))
    }

    pub fn stop(&mut self) {
        self.0.stop();
    }
}

/// Captures Linux microphone audio and streams it as a WFD RTSP/RTP Source.
pub struct CallAudioSource {
    pub local_port: u16,
    pub key: [u8; 16],
    task: TaskGuard,
}

impl CallAudioSource {
    pub async fn start(
        local_ip: Ipv4Addr,
        iface: Option<&str>,
        mic_muted: Arc<AtomicBool>,
    ) -> Result<Self> {
        let listener = bind_tcp_listener(local_ip, 0, iface)
            .context("bind WFD call audio source TCP listener")?;
        let local_port = listener.local_addr()?.port();
        let mut key = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut key);
        let iface_owned = iface.map(str::to_owned);
        let task = tokio::spawn(async move {
            if let Err(err) =
                source::run_source(listener, local_ip, iface_owned.as_deref(), key, mic_muted).await
            {
                tracing::warn!("[call-audio] source ended with error: {err:#}");
            }
        });
        Ok(Self {
            local_port,
            key,
            task: TaskGuard(Some(task)),
        })
    }

    pub fn stop(&mut self) {
        self.task.stop();
    }
}

pub(super) async fn rtsp_ok(
    socket: &mut TcpStream,
    cseq: String,
    extra: &[(&str, String)],
    body: &str,
) -> Result<()> {
    let mut headers = Vec::with_capacity(extra.len() + 1);
    headers.push(("CSeq", cseq));
    headers.extend_from_slice(extra);
    rtsp_send(socket, "RTSP/1.0 200 OK", &headers, body).await
}
