//! Audio handoff RTSP client (phone sends M1 OPTIONS first) with interleaved RTP and MultiPort.
use super::decrypt::AudioTsDecryptor;
use crate::media::wfd::{
    ByteQueueWriter, QueuePush,
    rtsp::{RtspMessage, parse_rtsp},
    stream::rtp_payload,
};
use anyhow::{Context, Result};
use hyperclix_core::net::{self, NetBindTarget};
use hyperclix_proto::messages::audio_handoff::{
    RTSP_CAPABILITIES_BODY, RTSP_LIB_VERSION, RTSP_USER_AGENT, hmac_sha256_hex,
};
use rand::RngCore;
use std::{
    collections::BTreeMap,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::watch,
};
use zeroize::Zeroizing;

const RTSP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RTSP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);

pub(super) struct HandoffRtspParams {
    pub local_ip: Ipv4Addr,
    pub bind_target: NetBindTarget,
    pub peer_ip: Ipv4Addr,
    pub port: u16,
    pub stream_key: Arc<Mutex<Option<Zeroizing<[u8; 16]>>>>,
    pub rtsp_auth_key: Zeroizing<String>,
    pub fallback_auth_key: Zeroizing<String>,
}

enum StreamItem {
    Interleaved { channel: u8, payload: Vec<u8> },
    Rtsp(RtspMessage),
}

fn parse_stream_item(buf: &mut Vec<u8>) -> Result<Option<StreamItem>> {
    while matches!(buf.first(), Some(b'\r' | b'\n')) {
        buf.remove(0);
    }
    if buf.is_empty() {
        return Ok(None);
    }
    if buf[0] == b'$' {
        if buf.len() < 4 {
            return Ok(None);
        }
        let channel = buf[1];
        let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        if buf.len() < 4 + len {
            return Ok(None);
        }
        let payload = buf[4..4 + len].to_vec();
        buf.drain(..4 + len);
        return Ok(Some(StreamItem::Interleaved { channel, payload }));
    }
    Ok(parse_rtsp(buf)?.map(StreamItem::Rtsp))
}

async fn send_rtsp(
    socket: &mut TcpStream,
    start: &str,
    headers: &[(&str, String)],
    body: &str,
) -> Result<()> {
    let mut message = format!("{start}\r\nUser-Agent: {RTSP_USER_AGENT}\r\n");
    for (key, value) in headers {
        message.push_str(&format!("{key}: {value}\r\n"));
    }
    if !body.is_empty() {
        message.push_str("Content-Type: text/parameters\r\n");
        message.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    message.push_str("\r\n");
    message.push_str(body);
    socket.write_all(message.as_bytes()).await?;
    Ok(())
}

/// Run the audio handoff RTSP + RTP loop on a single task. Retries once with the fallback auth key
/// if the peer rejects authentication during handshake.
pub(super) async fn run_handoff_rtsp(
    params: HandoffRtspParams,
    writer: ByteQueueWriter,
    stop: watch::Receiver<bool>,
) -> Result<()> {
    let res = run_once(&params, &params.rtsp_auth_key, &writer, stop.clone()).await;
    match res {
        Err(HandoffRtspError::AuthRejected)
            if !*stop.borrow()
                && !params.fallback_auth_key.is_empty()
                && *params.fallback_auth_key != *params.rtsp_auth_key =>
        {
            tracing::info!("RTSP auth rejected with stream authKey, retrying with control authKey");
            run_once(&params, &params.fallback_auth_key, &writer, stop)
                .await
                .map_err(|e| e.into_anyhow())
        }
        other => other.map_err(|e| e.into_anyhow()),
    }
}

enum HandoffRtspError {
    AuthRejected,
    Other(anyhow::Error),
}

impl HandoffRtspError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::AuthRejected => anyhow::anyhow!("RTSP authentication rejected by peer"),
            Self::Other(err) => err,
        }
    }
}

impl From<anyhow::Error> for HandoffRtspError {
    fn from(value: anyhow::Error) -> Self {
        Self::Other(value)
    }
}

impl From<std::io::Error> for HandoffRtspError {
    fn from(value: std::io::Error) -> Self {
        Self::Other(value.into())
    }
}

struct RtspClientState {
    pres_url: String,
    session_id: Option<String>,
    cseq: u32,
    sent: BTreeMap<u32, String>,
    options_sent: bool,
    setup_sent: bool,
    playing: bool,
    local_auth_msg: String,
    image_port: u16,
    multi_port: u16,
}

impl RtspClientState {
    fn new(peer_ip: Ipv4Addr) -> Self {
        let mut rnd = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut rnd);
        Self {
            pres_url: format!("rtsp://{peer_ip}/wfd1.0/streamid=0"),
            session_id: None,
            cseq: 0,
            sent: BTreeMap::new(),
            options_sent: false,
            setup_sent: false,
            playing: false,
            local_auth_msg: hex::encode(rnd),
            image_port: 0,
            multi_port: 0,
        }
    }

    async fn send_req(
        &mut self,
        socket: &mut TcpStream,
        method: &str,
        url: &str,
        extra: &[(&str, String)],
    ) -> Result<()> {
        self.cseq += 1;
        self.sent.insert(self.cseq, method.to_owned());
        let mut headers = Vec::with_capacity(extra.len() + 1);
        headers.push(("CSeq", self.cseq.to_string()));
        headers.extend_from_slice(extra);
        send_rtsp(socket, &format!("{method} {url} RTSP/1.0"), &headers, "").await
    }
}

async fn connect_pinned(
    local_ip: Ipv4Addr,
    bind_target: &NetBindTarget,
    peer_ip: Ipv4Addr,
    port: u16,
) -> std::io::Result<TcpStream> {
    let bind_opt = bind_target.name.as_ref().map(|_| bind_target);
    let stream =
        net::connect_tcp_timeout(local_ip, peer_ip, port, bind_opt, RTSP_CONNECT_TIMEOUT).await?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

async fn run_once(
    params: &HandoffRtspParams,
    auth_key: &str,
    writer: &ByteQueueWriter,
    mut stop: watch::Receiver<bool>,
) -> std::result::Result<(), HandoffRtspError> {
    let mut rtsp_sock = connect_pinned(
        params.local_ip,
        &params.bind_target,
        params.peer_ip,
        params.port,
    )
    .await?;
    tracing::info!(
        peer = %params.peer_ip,
        port = params.port,
        "audio handoff RTSP connected"
    );

    let mut state = RtspClientState::new(params.peer_ip);
    let initial_key = params
        .stream_key
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let mut active_key_present = initial_key.is_some();
    let mut decryptor = AudioTsDecryptor::new(initial_key);
    let mut rtsp_buf = Vec::with_capacity(16 * 1024);
    let mut multi_buf = Vec::with_capacity(16 * 1024);
    let mut rtsp_chunk = [0u8; 8192];
    let mut multi_chunk = [0u8; 8192];
    let mut image_chunk = [0u8; 4096];

    let mut image_sock: Option<TcpStream> = None;
    let mut multi_sock: Option<TcpStream> = None;
    let mut audio_on_multi = false;
    let mut keepalive = tokio::time::interval_at(
        tokio::time::Instant::now() + RTSP_KEEPALIVE_INTERVAL,
        RTSP_KEEPALIVE_INTERVAL,
    );
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let result: std::result::Result<(), HandoffRtspError> = async {
        loop {
            if *stop.borrow() {
                break;
            }
            tokio::select! {
                biased;
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break;
                    }
                }
                _ = keepalive.tick(), if state.playing => {
                    if let Some(session) = state.session_id.clone() {
                        let _ = state.send_req(
                            &mut rtsp_sock,
                            "GET_PARAMETER",
                            "rtsp://localhost/wfd1.0",
                            &[("Session", session)],
                        ).await;
                    }
                }
                n = rtsp_sock.read(&mut rtsp_chunk) => {
                    let n = n?;
                    if n == 0 {
                        if !state.playing && state.options_sent {
                            return Err(HandoffRtspError::AuthRejected);
                        }
                        tracing::info!("peer closed audio handoff RTSP connection");
                        break;
                    }
                    rtsp_buf.extend_from_slice(&rtsp_chunk[..n]);
                    let mut teardown = false;
                    while let Some(item) = parse_stream_item(&mut rtsp_buf)? {
                        match item {
                            StreamItem::Interleaved { channel, payload } => {
                                if !active_key_present
                                    && let Some(k) = params
                                        .stream_key
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .clone()
                                {
                                    decryptor.set_key(k);
                                    active_key_present = true;
                                }
                                if channel == 0 {
                                    audio_on_multi = false;
                                    if !push_rtp_packet(&payload, &mut decryptor, writer) {
                                        teardown = true;
                                        break;
                                    }
                                }
                            }
                            StreamItem::Rtsp(msg) => {
                                if handle_rtsp_msg(
                                    &mut rtsp_sock,
                                    &mut state,
                                    &msg,
                                    auth_key,
                                    params,
                                    &mut image_sock,
                                    &mut multi_sock,
                                )
                                .await?
                                {
                                    teardown = true;
                                    break;
                                }
                            }
                        }
                    }
                    if teardown {
                        break;
                    }
                }
                n = async { multi_sock.as_mut().unwrap().read(&mut multi_chunk).await }, if multi_sock.is_some() => {
                    match n {
                        // Only the socket carrying RTP determines the stream lifetime.
                        Ok(0) | Err(_) if audio_on_multi => break,
                        Ok(0) | Err(_) => {
                            multi_sock = None;
                        }
                        Ok(n) => {
                            multi_buf.extend_from_slice(&multi_chunk[..n]);
                            let mut closed = false;
                            while let Some(item) = parse_multi_item(&mut multi_buf) {
                                audio_on_multi = true;
                                if !active_key_present
                                    && let Some(k) = params
                                        .stream_key
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .clone()
                                {
                                    decryptor.set_key(k);
                                    active_key_present = true;
                                }
                                if !push_rtp_packet(&item, &mut decryptor, writer) {
                                    closed = true;
                                    break;
                                }
                            }
                            if closed {
                                break;
                            }
                        }
                    }
                }
                n = async { image_sock.as_mut().unwrap().read(&mut image_chunk).await }, if image_sock.is_some() => {
                    if !matches!(n, Ok(1..)) {
                        image_sock = None;
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    if let Some(session) = state.session_id.take() {
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            state.send_req(
                &mut rtsp_sock,
                "TEARDOWN",
                &state.pres_url.clone(),
                &[("Session", session)],
            ),
        )
        .await;
    }
    result
}

fn parse_multi_item(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    if buf.len() < 4 {
        return None;
    }
    if buf[0] == b'$' {
        let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        if buf.len() < 4 + len {
            return None;
        }
        let payload = buf[4..4 + len].to_vec();
        buf.drain(..4 + len);
        return Some(payload);
    }
    // Some senders frame multi_port packets with a 2-byte big-endian length prefix.
    let len = u16::from_be_bytes([buf[0], buf[1]]) as usize;
    if len >= 12 && buf.len() >= 2 + len && (buf[2] >> 6) == 2 {
        let payload = buf[2..2 + len].to_vec();
        buf.drain(..2 + len);
        return Some(payload);
    }
    // Avoid stalling on unrecognized data on the auxiliary port.
    buf.clear();
    None
}

fn push_rtp_packet(
    packet: &[u8],
    decryptor: &mut AudioTsDecryptor,
    writer: &ByteQueueWriter,
) -> bool {
    let Ok(payload) = rtp_payload(packet) else {
        return true;
    };
    let ts = decryptor.feed(payload);
    if ts.is_empty() {
        return true;
    }
    !matches!(writer.push(ts), QueuePush::Closed)
}

async fn handle_rtsp_msg(
    socket: &mut TcpStream,
    state: &mut RtspClientState,
    msg: &RtspMessage,
    auth_key: &str,
    params: &HandoffRtspParams,
    image_sock: &mut Option<TcpStream>,
    multi_sock: &mut Option<TcpStream>,
) -> std::result::Result<bool, HandoffRtspError> {
    if msg.start.starts_with("RTSP/") {
        let status = msg.start.split_whitespace().nth(1).unwrap_or("");
        let cseq = msg
            .headers
            .get("cseq")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        let method = state.sent.remove(&cseq);
        if method.as_deref() == Some("TEARDOWN") {
            return Ok(true);
        }
        if status == "401" || status == "403" {
            return Err(HandoffRtspError::AuthRejected);
        }
        if status != "200" {
            return Err(HandoffRtspError::Other(anyhow::anyhow!(
                "RTSP rejected {method:?}: {}",
                msg.start
            )));
        }
        match method.as_deref() {
            Some("SETUP") => {
                let session = msg
                    .headers
                    .get("session")
                    .context("RTSP SETUP missing Session")?
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if session.is_empty() {
                    return Err(HandoffRtspError::Other(anyhow::anyhow!(
                        "empty RTSP Session"
                    )));
                }
                state.session_id = Some(session.clone());
                let url = state.pres_url.clone();
                state
                    .send_req(socket, "PLAY", &url, &[("Session", session)])
                    .await?;
            }
            Some("PLAY") => {
                state.playing = true;
                tracing::info!("audio handoff RTSP PLAY started");
            }
            _ => {}
        }
        return Ok(false);
    }

    let method = msg.start.split_whitespace().next().unwrap_or("");
    let cseq = msg
        .headers
        .get("cseq")
        .cloned()
        .unwrap_or_else(|| "1".into());
    match method {
        "OPTIONS" => {
            let mut headers = vec![
                ("CSeq", cseq),
                (
                    "Public",
                    "org.wfa.wfd1.0, GET_PARAMETER, SET_PARAMETER".to_owned(),
                ),
            ];
            if let Some(phone_auth) = msg.headers.get("authmsg").filter(|s| !s.is_empty())
                && !auth_key.is_empty()
            {
                let ack = hmac_sha256_hex(auth_key.as_bytes(), phone_auth.as_bytes());
                headers.push(("authKeyType", "2".to_owned()));
                headers.push(("authAlgorithmVal", "4".to_owned()));
                headers.push(("authMsgAck", ack));
            }
            send_rtsp(socket, "RTSP/1.0 200 OK", &headers, "").await?;
            if !state.options_sent {
                state.options_sent = true;
                let local_auth = state.local_auth_msg.clone();
                state
                    .send_req(
                        socket,
                        "OPTIONS",
                        "*",
                        &[
                            ("Require", "org.wfa.wfd1.0".to_owned()),
                            ("lib_version", RTSP_LIB_VERSION.to_owned()),
                            ("authMsg", local_auth),
                        ],
                    )
                    .await?;
            }
        }
        "GET_PARAMETER" => {
            if msg.body.trim().is_empty() {
                // Keepalive GET_PARAMETER from peer.
                send_rtsp(socket, "RTSP/1.0 200 OK", &[("CSeq", cseq)], "").await?;
            } else {
                // Open image_port and multi_port data sockets BEFORE sending M3 capability response.
                if image_sock.is_none() {
                    match connect_pinned(
                        params.local_ip,
                        &params.bind_target,
                        params.peer_ip,
                        params.port,
                    )
                    .await
                    {
                        Ok(s) => {
                            state.image_port = s.local_addr().map_or(0, |a| a.port());
                            *image_sock = Some(s);
                        }
                        Err(err) => {
                            tracing::debug!("audio image_port TCP connect skipped: {err}");
                        }
                    }
                }
                if multi_sock.is_none() {
                    match connect_pinned(
                        params.local_ip,
                        &params.bind_target,
                        params.peer_ip,
                        params.port,
                    )
                    .await
                    {
                        Ok(s) => {
                            state.multi_port = s.local_addr().map_or(0, |a| a.port());
                            *multi_sock = Some(s);
                        }
                        Err(err) => {
                            tracing::debug!("audio multi_port TCP connect skipped: {err}");
                        }
                    }
                }
                send_rtsp(
                    socket,
                    "RTSP/1.0 200 OK",
                    &[("CSeq", cseq)],
                    RTSP_CAPABILITIES_BODY,
                )
                .await?;
            }
        }
        "SET_PARAMETER" => {
            let mut trigger_setup = false;
            let mut trigger_teardown = false;
            for line in msg.body.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let k = k.trim();
                    let v = v.trim();
                    if k == "wfd_type_encryp" || k == "wfd_audio_codecs_v2" {
                        tracing::info!(
                            field = k,
                            value = v,
                            "audio handoff RTSP selected parameter"
                        );
                    } else if k == "wfd_presentation_URL"
                        && let Some(url) = v.split_whitespace().next()
                        && url.starts_with("rtsp://")
                    {
                        state.pres_url = url.to_owned();
                    } else if k == "wfd_trigger_method" {
                        if v.eq_ignore_ascii_case("SETUP") {
                            trigger_setup = true;
                        } else if v.eq_ignore_ascii_case("TEARDOWN") {
                            trigger_teardown = true;
                        }
                    }
                }
            }
            send_rtsp(socket, "RTSP/1.0 200 OK", &[("CSeq", cseq)], "").await?;
            if trigger_setup && !state.setup_sent {
                state.setup_sent = true;
                let mut extra = vec![("Transport", "RTP/AVP/TCP;interleaved=0-1".to_owned())];
                if state.image_port != 0 || state.multi_port != 0 {
                    extra.push((
                        "MultiPort",
                        format!(
                            "image_port={};multi_port={}",
                            state.image_port, state.multi_port
                        ),
                    ));
                }
                let url = state.pres_url.clone();
                state.send_req(socket, "SETUP", &url, &extra).await?;
            } else if trigger_teardown {
                return Ok(true);
            }
        }
        "TEARDOWN" => {
            let _ = send_rtsp(socket, "RTSP/1.0 200 OK", &[("CSeq", cseq)], "").await;
            state.session_id = None;
            return Ok(true);
        }
        _ => {
            send_rtsp(socket, "RTSP/1.0 200 OK", &[("CSeq", cseq)], "").await?;
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::wfd::byte_queue;
    use std::io::Read;

    #[tokio::test]
    async fn handoff_rtsp_handshake_opens_multiport_and_delivers_interleaved_ts() -> Result<()> {
        let listener = net::bind_tcp_listener(Ipv4Addr::LOCALHOST, 0, None)?;
        let port = listener.local_addr()?.port();
        let (writer, mut reader) = byte_queue(64 * 1024);
        let closer = reader.closer();
        let (stop_tx, stop_rx) = watch::channel(false);
        let auth_key = "1111222233334444";

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            // M1: Phone speaks OPTIONS first with authMsg.
            let phone_chal = "abcdef0123456789abcdef0123456789";
            send_rtsp(
                &mut sock,
                "OPTIONS * RTSP/1.0",
                &[
                    ("CSeq", "1".into()),
                    ("Require", "org.wfa.wfd1.0".into()),
                    ("authMsg", phone_chal.into()),
                ],
                "",
            )
            .await
            .unwrap();

            let mut m3_sent = false;
            let mut _aux_socks = Vec::new();
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                while let Some(msg) = parse_rtsp(&mut buf).unwrap() {
                    let cseq = msg.headers.get("cseq").cloned().unwrap_or_default();
                    if msg.start.starts_with("RTSP/1.0 200") {
                        if let Some(ack) = msg.headers.get("authmsgack") {
                            assert_eq!(
                                ack,
                                &hmac_sha256_hex(auth_key.as_bytes(), phone_chal.as_bytes())
                            );
                        }
                        if msg.body.contains("wfd_audio_codecs_v2: 15 3 3") {
                            // Accept the two auxiliary data connections opened before M3 200 OK.
                            for _ in 0..2 {
                                let (s, _) = listener.accept().await.unwrap();
                                _aux_socks.push(s);
                            }
                            send_rtsp(
                                &mut sock,
                                "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0",
                                &[("CSeq", "3".into())],
                                "wfd_presentation_URL: rtsp://127.0.0.1/wfd1.0/streamid=0 none\r\n\
                                 wfd_trigger_method: SETUP\r\n",
                            )
                            .await
                            .unwrap();
                        }
                    } else if msg.start.starts_with("OPTIONS") {
                        let peer_chal = msg.headers.get("authmsg").unwrap();
                        let ack = hmac_sha256_hex(auth_key.as_bytes(), peer_chal.as_bytes());
                        send_rtsp(
                            &mut sock,
                            "RTSP/1.0 200 OK",
                            &[("CSeq", cseq), ("authMsgAck", ack)],
                            "",
                        )
                        .await
                        .unwrap();
                        if !m3_sent {
                            m3_sent = true;
                            send_rtsp(
                                &mut sock,
                                "GET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0",
                                &[("CSeq", "2".into())],
                                "wfd_audio_codecs_v2\r\nwfd_client_rtp_ports\r\n",
                            )
                            .await
                            .unwrap();
                        }
                    } else if msg.start.starts_with("SETUP") {
                        assert!(msg.headers.contains_key("multiport"));
                        send_rtsp(
                            &mut sock,
                            "RTSP/1.0 200 OK",
                            &[
                                ("CSeq", cseq),
                                ("Session", "99;timeout=20".into()),
                                ("Transport", "RTP/AVP/TCP;interleaved=0-1".into()),
                            ],
                            "",
                        )
                        .await
                        .unwrap();
                    } else if msg.start.starts_with("PLAY") {
                        send_rtsp(
                            &mut sock,
                            "RTSP/1.0 200 OK",
                            &[("CSeq", cseq), ("Session", "99".into())],
                            "",
                        )
                        .await
                        .unwrap();
                        // Send one interleaved RTP packet carrying a PAT-like TS packet (PID 0).
                        let mut rtp = vec![0u8; 12 + 188];
                        rtp[0] = 0x80;
                        rtp[1] = 33;
                        rtp[12] = 0x47;
                        rtp[13] = 0x40;
                        rtp[14] = 0x00;
                        let mut framed = Vec::with_capacity(4 + rtp.len());
                        framed.push(b'$');
                        framed.push(0);
                        framed.extend_from_slice(&(rtp.len() as u16).to_be_bytes());
                        framed.extend_from_slice(&rtp);
                        sock.write_all(&framed).await.unwrap();
                    } else if msg.start.starts_with("TEARDOWN") {
                        let _ =
                            send_rtsp(&mut sock, "RTSP/1.0 200 OK", &[("CSeq", cseq)], "").await;
                        return;
                    }
                }
            }
        });

        let client = tokio::spawn(run_handoff_rtsp(
            HandoffRtspParams {
                local_ip: Ipv4Addr::LOCALHOST,
                bind_target: NetBindTarget::default(),
                peer_ip: Ipv4Addr::LOCALHOST,
                port,
                stream_key: Arc::new(Mutex::new(Some(Zeroizing::new(*b"0123456789abcdef")))),
                rtsp_auth_key: Zeroizing::new(auth_key.into()),
                fallback_auth_key: Zeroizing::new(String::new()),
            },
            writer,
            stop_rx,
        ));

        let ts = tokio::task::spawn_blocking(move || {
            let mut out = [0u8; 188];
            reader.read_exact(&mut out).unwrap();
            out
        })
        .await?;
        assert_eq!(ts[0], 0x47);
        assert_eq!(ts[1], 0x40);

        closer.close();
        let _ = stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), client).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
        Ok(())
    }
}
