//! WFD RTSP/RTP Source loop streaming local microphone audio.
use super::codec::{AudioTsMuxer, aes_ecb_encrypt};
#[cfg(feature = "call-audio")]
use super::pw_io::CallAudioInput;
use crate::{
    Result,
    rtsp::{RtspMessage, parse_rtsp, rtsp_ok, rtsp_request, rtsp_send},
    wfd::bind_rtp_rtcp_pair,
};
use anyhow::{Context, ensure};
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream, UdpSocket},
};

const SOURCE_SESSION_ID: &str = "10001";

pub(super) async fn run_source(
    listener: TcpListener,
    local_ip: Ipv4Addr,
    iface: Option<&str>,
    key: [u8; 16],
    mic_muted: Arc<AtomicBool>,
) -> Result<()> {
    let (mut socket, peer_addr) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
        .await
        .context("timed out waiting for peer call audio RTSP client")??;
    let IpAddr::V4(peer_ip) = peer_addr.ip() else {
        return Ok(());
    };
    let (udp, _rtcp, server_rtp_port) = bind_rtp_rtcp_pair(local_ip, iface, true).await?;
    let mut rtsp = SourceRtspState::new(local_ip, server_rtp_port);
    let mut buf = Vec::new();
    let Some(client_rtp_port) = negotiate_source_rtsp(&mut socket, &mut rtsp, &mut buf).await?
    else {
        return Ok(());
    };
    let dst = SocketAddr::from((peer_ip, client_rtp_port));
    tracing::info!("[call-audio] mic source streaming to {dst}");
    stream_mic_audio(
        &mut socket,
        &udp,
        dst,
        key,
        mic_muted,
        &mut rtsp.seq,
        &mut buf,
    )
    .await
}

struct SourceRtspState {
    pres_url: String,
    server_rtp_port: u16,
    client_rtp_port: u16,
    seq: u32,
    sent: BTreeMap<u32, String>,
}

enum SourceStep {
    Continue,
    Playing,
    Teardown,
}

impl SourceRtspState {
    fn new(local_ip: Ipv4Addr, server_rtp_port: u16) -> Self {
        Self {
            pres_url: format!("rtsp://{local_ip}/wfd1.0/streamid=0"),
            server_rtp_port,
            client_rtp_port: 0,
            seq: 0,
            sent: BTreeMap::new(),
        }
    }

    async fn handle(&mut self, socket: &mut TcpStream, msg: &RtspMessage) -> Result<SourceStep> {
        if msg.start.starts_with("RTSP/") {
            let cseq: u32 = msg
                .headers
                .get("cseq")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            match self.sent.remove(&cseq).as_deref() {
                Some("OPTIONS") => {
                    self.send_param(
                        socket,
                        "GET_PARAMETER",
                        "GET_PARAMETER",
                        "wfd_audio_codecs\r\nwfd_audio_codecs_v2\r\nwfd_client_rtp_ports\r\n",
                    )
                    .await?;
                }
                Some("GET_PARAMETER") => {
                    let raw_rtp_ports = parse_m3_rtp_ports(&msg.body, &mut self.client_rtp_port);
                    let audio_v2 = pick_source_audio_v2(&msg.body);
                    tracing::info!(
                        "[call-audio] source M3 rtp_ports='{raw_rtp_ports}' port={} audio_v2={audio_v2}",
                        self.client_rtp_port
                    );
                    let body = format!(
                        "wfd_audio_codecs_v2: {audio_v2}\r\n\
                         wfd_presentation_URL: {} none\r\n\
                         wfd_client_rtp_ports: RTP/AVP/UDP;unicast {} 0 mode=play\r\n",
                        self.pres_url, self.client_rtp_port
                    );
                    self.send_param(socket, "SET_PARAMETER", "SET_PARAMETER_CAPS", &body)
                        .await?;
                }
                Some("SET_PARAMETER_CAPS") => {
                    self.send_param(
                        socket,
                        "SET_PARAMETER",
                        "SET_PARAMETER_TRIGGER",
                        "wfd_trigger_method: SETUP\r\n",
                    )
                    .await?;
                }
                _ => {}
            }
            return Ok(SourceStep::Continue);
        }

        let method = msg.start.split_whitespace().next().unwrap_or("");
        let cseq = msg
            .headers
            .get("cseq")
            .cloned()
            .unwrap_or_else(|| "1".into());
        match method {
            "OPTIONS" => {
                rtsp_ok(
                    socket,
                    cseq,
                    &[(
                        "Public",
                        "org.wfa.wfd1.0, SETUP, TEARDOWN, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER"
                            .into(),
                    )],
                    "",
                )
                .await?;
            }
            "SETUP" => {
                if let Some(transport) = msg.headers.get("transport")
                    && let Some(p) = parse_client_port(transport)
                {
                    self.client_rtp_port = p;
                }
                rtsp_ok(
                    socket,
                    cseq,
                    &[
                        ("Session", SOURCE_SESSION_ID.into()),
                        (
                            "Transport",
                            format!(
                                "RTP/AVP/UDP;unicast;client_port={}-{};server_port={}-{}",
                                self.client_rtp_port,
                                self.client_rtp_port.saturating_add(1),
                                self.server_rtp_port,
                                self.server_rtp_port + 1
                            ),
                        ),
                    ],
                    "",
                )
                .await?;
            }
            "PLAY" => {
                rtsp_ok(socket, cseq, &[("Session", SOURCE_SESSION_ID.into())], "").await?;
                return Ok(SourceStep::Playing);
            }
            "TEARDOWN" => {
                let _ = rtsp_ok(socket, cseq, &[], "").await;
                return Ok(SourceStep::Teardown);
            }
            _ => rtsp_ok(socket, cseq, &[], "").await?,
        }
        Ok(SourceStep::Continue)
    }

    async fn send_param(
        &mut self,
        socket: &mut TcpStream,
        method: &str,
        tag: &str,
        body: &str,
    ) -> Result<()> {
        self.seq += 1;
        self.sent.insert(self.seq, tag.into());
        rtsp_send(
            socket,
            &format!("{method} rtsp://localhost/wfd1.0 RTSP/1.0"),
            &[("CSeq", self.seq.to_string())],
            body,
        )
        .await
    }
}

async fn negotiate_source_rtsp(
    socket: &mut TcpStream,
    state: &mut SourceRtspState,
    buf: &mut Vec<u8>,
) -> Result<Option<u16>> {
    // WFD M1: Source initiates OPTIONS to Sink.
    rtsp_request(
        socket,
        &mut state.seq,
        &mut state.sent,
        "OPTIONS",
        "*",
        vec![("Require", "org.wfa.wfd1.0".into())],
    )
    .await?;

    let mut tcp_chunk = [0u8; 4096];
    loop {
        let n = socket.read(&mut tcp_chunk).await?;
        ensure!(n > 0, "phone closed source RTSP connection before PLAY");
        buf.extend_from_slice(&tcp_chunk[..n]);
        while let Some(msg) = parse_rtsp(buf)? {
            match state.handle(socket, &msg).await? {
                SourceStep::Continue => {}
                SourceStep::Teardown => return Ok(None),
                SourceStep::Playing => {
                    ensure!(
                        state.client_rtp_port != 0,
                        "phone did not negotiate client RTP port"
                    );
                    return Ok(Some(state.client_rtp_port));
                }
            }
        }
    }
}

async fn stream_mic_audio(
    socket: &mut TcpStream,
    udp: &UdpSocket,
    dst: SocketAddr,
    key: [u8; 16],
    mic_muted: Arc<AtomicBool>,
    seq: &mut u32,
    buf: &mut Vec<u8>,
) -> Result<()> {
    #[cfg(feature = "call-audio")]
    let (_input, mut pcm_rx) = CallAudioInput::start(mic_muted).await?;
    #[cfg(not(feature = "call-audio"))]
    let (_tx, mut pcm_rx) = {
        let _ = mic_muted;
        tokio::sync::mpsc::channel::<Vec<u8>>(1)
    };

    let mut muxer = AudioTsMuxer::new(rand::random());
    let started_at = Instant::now();
    let mut frames_sent = 0u64;
    let mut logged_send_err = false;
    let mut tcp_chunk = [0u8; 4096];
    let mut keepalive = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(10),
        Duration::from_secs(10),
    );
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = keepalive.tick() => {
                *seq += 1;
                let _ = rtsp_send(
                    socket,
                    "GET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0",
                    &[("CSeq", seq.to_string()), ("Session", SOURCE_SESSION_ID.into())],
                    "",
                ).await;
            }
            n = socket.read(&mut tcp_chunk) => {
                let n = n?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tcp_chunk[..n]);
                while let Some(msg) = parse_rtsp(buf)? {
                    if msg.start.starts_with("TEARDOWN") {
                        let cseq = msg.headers.get("cseq").cloned().unwrap_or_else(|| "1".into());
                        let _ = rtsp_ok(socket, cseq, &[], "").await;
                        tracing::info!("[call-audio] mic source teardown after {frames_sent} frames");
                        return Ok(());
                    }
                }
            }
            maybe_pcm = pcm_rx.recv() => {
                let Some(pcm) = maybe_pcm else { break; };
                frames_sent += 1;
                if frames_sent == 1 {
                    tracing::info!("[call-audio] first mic PCM frame ({} B) -> {dst}", pcm.len());
                }
                let encrypted = aes_ecb_encrypt(&pcm, &key)?;
                let pts_us = started_at.elapsed().as_micros() as u64;
                for pkt in muxer.packetize(&encrypted, pts_us) {
                    if let Err(err) = udp.send_to(&pkt, dst).await
                        && !logged_send_err
                    {
                        logged_send_err = true;
                        tracing::warn!("[call-audio] mic RTP send to {dst} failed: {err}");
                    }
                }
            }
        }
    }
    tracing::info!("[call-audio] mic source stopped after {frames_sent} frames");
    Ok(())
}

fn parse_m3_rtp_ports<'a>(body: &'a str, client_rtp_port: &mut u16) -> &'a str {
    for line in body.lines() {
        if let Some(rest) = line.trim().strip_prefix("wfd_client_rtp_ports:") {
            let raw = rest.trim();
            if let Some(p) = raw
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
            {
                *client_rtp_port = p;
            }
            return raw;
        }
    }
    ""
}

fn pick_source_audio_v2(m3_body: &str) -> &'static str {
    // Mode index 4 (bitmask 1 << 4 = 16) selects 16-bit 16 kHz mono PCM
    // for codec type 0 (LPCM) or type 4 (RAW). Match whichever type the peer Sink advertises.
    for line in m3_body.lines() {
        if let Some(rest) = line.trim().strip_prefix("wfd_audio_codecs_v2:") {
            let masks: Vec<u32> = rest
                .split_whitespace()
                .filter_map(|t| t.parse::<u32>().ok())
                .collect();
            if masks.get(4).is_some_and(|m| m & 16 != 0) {
                return "4 4";
            }
            if masks.first().is_some_and(|m| m & 16 != 0) {
                return "0 4";
            }
        }
    }
    "4 4"
}

fn parse_client_port(transport: &str) -> Option<u16> {
    for part in transport.split(';') {
        if let Some(val) = part.trim().strip_prefix("client_port=") {
            return val.split('-').next()?.trim().parse().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::pick_source_audio_v2;

    #[test]
    fn picks_raw_or_lpcm_16khz_mono_from_m3_bitmasks() {
        assert_eq!(
            pick_source_audio_v2("wfd_audio_codecs_v2: 0 0 0 0 16\r\n"),
            "4 4"
        );
        assert_eq!(
            pick_source_audio_v2("wfd_audio_codecs_v2: 16 0 0 0 0\r\n"),
            "0 4"
        );
        assert_eq!(
            pick_source_audio_v2("wfd_audio_codecs_v2: 63 2 0 0 63\r\n"),
            "4 4"
        );
    }
}
