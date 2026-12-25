//! WFD RTSP/RTP Sink loop receiving remote caller audio.
use super::codec::{AudioTsDemuxer, aes_ecb_decrypt};
#[cfg(feature = "call-audio")]
use super::pw_io::CallAudioOutput;
use crate::{
    Result,
    rtsp::{RtspMessage, parse_rtsp, rtsp_ok, rtsp_request},
    wfd::rtp_payload,
};
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr},
};
use tokio::{
    io::AsyncReadExt,
    net::{TcpStream, UdpSocket},
};

pub(super) async fn run_sink(
    mut socket: TcpStream,
    rtp: UdpSocket,
    _rtcp: UdpSocket,
    peer: Ipv4Addr,
    key: [u8; 16],
) -> Result<()> {
    let rtp_port = rtp.local_addr()?.port();
    #[cfg(feature = "call-audio")]
    let output = CallAudioOutput::start().await?;
    let mut demuxer = AudioTsDemuxer::default();
    let url = format!(
        "rtsp://{peer}:{}/wfd1.0/streamid=0",
        socket.peer_addr()?.port()
    );
    let caps = BTreeMap::from([
        ("wfd_audio_codecs", "LPCM 00000002 00".to_owned()),
        // Bit 4 (1 << 4 = 16) advertises 16 kHz / 16-bit mono PCM for LPCM (index 0) and RAW (index 4),
        // matching our mono voice pipeline so the peer does not select 2-channel stereo.
        ("wfd_audio_codecs_v2", "16 0 0 0 16".to_owned()),
        ("wfd_video_formats", "none".to_owned()),
        (
            "wfd_client_rtp_ports",
            format!("RTP/AVP/UDP;unicast {rtp_port} 0 mode=play"),
        ),
        ("wfd_content_protection", "none".to_owned()),
        ("wfd_content_SP_protection", "0 0 0 0 0 0 0 0".to_owned()),
        ("wfd_coupled_sink", "00 none".to_owned()),
        ("wfd_connector_type", "05".to_owned()),
    ]);
    let mut buf = Vec::new();
    let mut tcp_chunk = [0u8; 4096];
    let mut udp_chunk = [0u8; 4096];
    let mut rtsp_state = SinkRtspState {
        caps,
        rtp_port,
        seq: 0,
        sent: BTreeMap::new(),
        session_id: None,
        presentation_url: url,
    };
    let mut logged_first_rtp = false;
    let mut logged_first = false;
    let mut decrypt_errs = 0u32;

    loop {
        tokio::select! {
            n = socket.read(&mut tcp_chunk) => {
                let n = n?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tcp_chunk[..n]);
                while let Some(msg) = parse_rtsp(&mut buf)? {
                    rtsp_state.handle(&mut socket, &msg).await?;
                }
            }
            pkt = rtp.recv_from(&mut udp_chunk) => {
                let (n, from) = pkt?;
                if from.ip() != IpAddr::V4(peer) || n < 12 {
                    continue;
                }
                if !logged_first_rtp {
                    logged_first_rtp = true;
                    tracing::info!(
                        "[call-audio] first speaker RTP packet: len={n} from={from} pt={} head={:02x?}",
                        udp_chunk[1] & 0x7f,
                        &udp_chunk[..n.min(20)]
                    );
                }
                let Ok(payload) = rtp_payload(&udp_chunk[..n]) else {
                    continue;
                };
                for enc_frame in demuxer.feed_rtp_payload(payload) {
                    match aes_ecb_decrypt(&enc_frame, &key) {
                        Ok(pcm) => {
                            if !logged_first {
                                logged_first = true;
                                tracing::info!("[call-audio] first speaker PCM frame ({} B)", pcm.len());
                            }
                            #[cfg(feature = "call-audio")]
                            output.push_pcm(&pcm);
                        }
                        Err(err) => {
                            decrypt_errs += 1;
                            if decrypt_errs <= 3 {
                                tracing::warn!(
                                    "[call-audio] decrypt speaker frame failed (len={}): {err:#}",
                                    enc_frame.len()
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

struct SinkRtspState {
    caps: BTreeMap<&'static str, String>,
    rtp_port: u16,
    seq: u32,
    sent: BTreeMap<u32, String>,
    session_id: Option<String>,
    presentation_url: String,
}

impl SinkRtspState {
    async fn handle(&mut self, socket: &mut TcpStream, msg: &RtspMessage) -> Result<()> {
        let cseq = msg
            .headers
            .get("cseq")
            .cloned()
            .unwrap_or_else(|| "1".into());
        if msg.start.starts_with("RTSP/") {
            let id: u32 = cseq.parse().unwrap_or(0);
            if let Some(method) = self.sent.remove(&id) {
                if method == "SETUP" {
                    if let Some(sess) = msg.headers.get("session") {
                        self.session_id =
                            Some(sess.split(';').next().unwrap_or(sess).trim().to_owned());
                    }
                    let mut extra = vec![("Range", "npt=now-".to_owned())];
                    if let Some(sess) = self.session_id.clone() {
                        extra.push(("Session", sess));
                    }
                    rtsp_request(
                        socket,
                        &mut self.seq,
                        &mut self.sent,
                        "PLAY",
                        &self.presentation_url,
                        extra,
                    )
                    .await?;
                    tracing::info!(
                        "[call-audio] speaker sink RTSP PLAY sent (rtp_port={})",
                        self.rtp_port
                    );
                } else if method == "PLAY" {
                    tracing::info!(
                        "[call-audio] speaker sink RTSP PLAY response: {}",
                        msg.start
                    );
                }
            }
            return Ok(());
        }
        let method = msg.start.split_whitespace().next().unwrap_or("");
        match method {
            "OPTIONS" => {
                rtsp_ok(
                    socket,
                    cseq,
                    &[(
                        "Public",
                        "org.wfa.wfd1.0, GET_PARAMETER, SET_PARAMETER".into(),
                    )],
                    "",
                )
                .await?;
                rtsp_request(
                    socket,
                    &mut self.seq,
                    &mut self.sent,
                    "OPTIONS",
                    "*",
                    vec![("Require", "org.wfa.wfd1.0".into())],
                )
                .await?;
            }
            "GET_PARAMETER" => {
                let mut body = String::new();
                for line in msg.body.lines() {
                    let key = line.split(':').next().unwrap_or("").trim();
                    if let Some(val) = self.caps.get(key) {
                        body.push_str(&format!("{key}: {val}\r\n"));
                    }
                }
                tracing::info!(
                    "[call-audio] sink M3 GET_PARAMETER reply ({} B)",
                    body.len()
                );
                rtsp_ok(socket, cseq, &[], &body).await?;
            }
            "SET_PARAMETER" => {
                let mut trigger_setup = false;
                for line in msg.body.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        let k = k.trim();
                        let v = v.trim();
                        if k == "wfd_presentation_URL"
                            && let Some(u) = v.split_whitespace().next()
                            && u.starts_with("rtsp://")
                        {
                            self.presentation_url = u.to_owned();
                        } else if k == "wfd_trigger_method" && v.eq_ignore_ascii_case("SETUP") {
                            trigger_setup = true;
                        }
                    }
                }
                rtsp_ok(socket, cseq, &[], "").await?;
                if trigger_setup {
                    tracing::info!(
                        "[call-audio] sink M5 trigger SETUP url={} rtp_port={}",
                        self.presentation_url,
                        self.rtp_port
                    );
                    rtsp_request(
                        socket,
                        &mut self.seq,
                        &mut self.sent,
                        "SETUP",
                        &self.presentation_url,
                        vec![(
                            "Transport",
                            format!(
                                "RTP/AVP/UDP;unicast;client_port={}-{}",
                                self.rtp_port,
                                self.rtp_port + 1
                            ),
                        )],
                    )
                    .await?;
                }
            }
            _ => rtsp_ok(socket, cseq, &[], "").await?,
        }
        Ok(())
    }
}
