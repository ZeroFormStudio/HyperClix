//! WFD RTSP/RTP message handling and capability advertisement.
use super::super::rtsp::{rtsp_ok, rtsp_request};
use super::BridgeControl;
use crate::Result;
use anyhow::{Context, ensure};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, sync::mpsc};

fn camera_wfd_video_formats(width: u32, height: u32) -> &'static str {
    // Match the negotiated camera preview resolution strictly in `wfd_video_formats`:
    // the phone WFD source selects the highest advertised mode, and choosing a different
    // resolution than `camera/configure` (e.g. 1080p WFD over a 720p camera surface)
    // causes the phone encoder to emit zero RTP packets.
    match (width, height) {
        // CEA bit 5 (1280x720p30, native=0x28) + bit 6 (1280x720p60)
        (1280, 720) => "28 00 03 1f 00000060 00000000 00000000 00 0000 0000 00 none none",
        // CEA bit 7 (1920x1080p30) + bit 8 (1920x1080p60, native=0x40)
        (1920, 1080) => "40 00 03 1f 00000180 00000000 00000000 00 0000 0000 00 none none",
        // CEA bit 0 (640x480p60, native=0x00)
        (640, 480) => "00 00 03 1f 00000001 00000000 00000000 00 0000 0000 00 none none",
        _ => "40 00 03 1f 0001ffff 1fffffff 00000fff 00 0000 0000 00 none none",
    }
}

pub(super) fn wfd_capabilities(
    port: u16,
    camera: Option<crate::CameraFeed>,
) -> BTreeMap<&'static str, String> {
    let video_formats = match camera {
        Some(feed) => camera_wfd_video_formats(feed.width, feed.height),
        // Advertise 720p30/720p60/1080p30/1080p60 (CEA bits 5..=8 = 0x1e0) with
        // native 1080p60 (0x40) so mirror/app sessions are not capped at 30 FPS.
        None => "40 00 03 1f 000001e0 00000000 00000000 00 0000 0000 00 none none",
    };
    let mirror_lpcm =
        camera.is_none() && std::env::var_os("HYPERCLIX_MIRROR_LPCM").is_none_or(|v| v != "0");
    let (audio_codecs, audio_codecs_v2) = if mirror_lpcm {
        (
            "LPCM 00000002 00, AAC 00000001 00".to_string(),
            "2 2 0 0".into(),
        )
    } else {
        ("AAC 00000001 00".to_string(), "0 2 0 0".into())
    };
    let mut caps = BTreeMap::from([
        ("wfd_audio_codecs", audio_codecs),
        ("wfd_audio_codecs_v2", audio_codecs_v2),
        ("wfd_video_formats", video_formats.into()),
        (
            "wfd_client_rtp_ports",
            format!("RTP/AVP/UDP;unicast {port} 0 mode=play"),
        ),
        ("wfd_content_protection", "none".into()),
        ("wfd_display_edid", "none".into()),
        ("wfd_coupled_sink", "00 none".into()),
        ("wfd_connector_type", "05".into()),
        ("wfd_uibc_capability", "none".into()),
        ("wfd_uibc_setting", "disable".into()),
        ("wfd_standby_resume_capability", "none".into()),
        ("wfd_3d_video_formats", "none".into()),
    ]);
    if camera.is_some() {
        caps.insert(
            "wfd_content_SP_protection",
            crate::camera_ts::WFD_PROTECTION.into(),
        );
    }
    caps
}

pub(super) fn has_video_parameter_set(es: &[u8], codec: crate::CameraCodec) -> bool {
    let mut i = 0usize;
    while i + 3 < es.len() {
        let code_len = if es[i] == 0 && es[i + 1] == 0 {
            if es[i + 2] == 1 {
                3
            } else if i + 4 < es.len() && es[i + 2] == 0 && es[i + 3] == 1 {
                4
            } else {
                0
            }
        } else {
            0
        };
        if code_len != 0 {
            if let Some(&h) = es.get(i + code_len) {
                let matched = match codec {
                    crate::CameraCodec::H264 => (h & 0x1f) == 7,
                    crate::CameraCodec::H265 => matches!((h >> 1) & 0x3f, 32 | 33),
                };
                if matched {
                    return true;
                }
            }
            i += code_len + 1;
        } else {
            i += 1;
        }
    }
    false
}

const RTP_IDR_COOLDOWN: Duration = Duration::from_millis(600);

pub(super) struct RtpState {
    camera: Option<crate::camera_ts::PreviewTsDecoder>,
    camera_codec: crate::CameraCodec,
    camera_primed: bool,
    camera_started_at: Instant,
    camera_skipped_chunks: u32,
    first_rtp_logged: bool,
    dropped_non_ts_logged: bool,
    control: Arc<BridgeControl>,
    tx: mpsc::Sender<Vec<u8>>,
    sequence: RtpSequence,
    last_idr_request: Option<Instant>,
}

impl RtpState {
    pub(super) fn new(
        camera: Option<crate::CameraFeed>,
        control: Arc<BridgeControl>,
        tx: mpsc::Sender<Vec<u8>>,
    ) -> Self {
        Self {
            camera: camera.map(|feed| crate::camera_ts::PreviewTsDecoder::new(feed.key, 0)),
            camera_codec: camera.map_or(crate::CameraCodec::H264, |feed| feed.codec),
            camera_primed: camera.is_none(),
            camera_started_at: Instant::now(),
            camera_skipped_chunks: 0,
            first_rtp_logged: false,
            dropped_non_ts_logged: false,
            control,
            tx,
            sequence: RtpSequence::default(),
            last_idr_request: None,
        }
    }

    fn request_recovery_keyframe(&mut self, reason: &str) {
        if self
            .last_idr_request
            .is_some_and(|prev| prev.elapsed() < RTP_IDR_COOLDOWN)
        {
            return;
        }
        self.last_idr_request = Some(Instant::now());
        tracing::info!(
            "[media={:p}] requesting video keyframe: {reason}",
            Arc::as_ptr(&self.control)
        );
        self.control.request_keyframe();
    }

    pub(super) async fn handle_packet(&mut self, packet: &[u8], payload: &[u8]) -> Result<()> {
        let gap = self.sequence.observe(packet);
        if gap > 0 {
            self.request_recovery_keyframe(&format!(
                "RTP sequence gap ({gap} packets lost); requesting IDR refresh"
            ));
        }
        if !self.first_rtp_logged {
            self.first_rtp_logged = true;
            tracing::info!(
                "[media={:p}] first RTP packet: len={} payload_len={} pt={} head={:02x?}",
                Arc::as_ptr(&self.control),
                packet.len(),
                payload.len(),
                packet.get(1).map_or(0, |b| b & 0x7f),
                &payload[..payload.len().min(8)],
            );
        }
        if payload.first() != Some(&0x47) || !payload.len().is_multiple_of(188) {
            if !self.dropped_non_ts_logged {
                self.dropped_non_ts_logged = true;
                tracing::warn!(
                    "[media={:p}] ignoring non-MPEG-TS RTP payload: len={} head={:02x?}",
                    Arc::as_ptr(&self.control),
                    payload.len(),
                    &payload[..payload.len().min(8)],
                );
            }
            return Ok(());
        }
        if let Some(decoder) = self.camera.as_mut() {
            let chunks = match decoder.feed(payload) {
                Ok(chunks) => chunks,
                Err(err) => {
                    tracing::warn!(
                        "[media={:p}] ignoring damaged camera TS payload: {err:#}",
                        Arc::as_ptr(&self.control)
                    );
                    self.request_recovery_keyframe("camera TS payload damaged");
                    return Ok(());
                }
            };
            for es in chunks {
                if !self.camera_primed {
                    if has_video_parameter_set(&es, self.camera_codec) {
                        self.camera_primed = true;
                        tracing::info!(
                            "[media={:p}] camera ES primed: bytes={} skipped_pre_sps={}",
                            Arc::as_ptr(&self.control),
                            es.len(),
                            self.camera_skipped_chunks,
                        );
                    } else if self.camera_started_at.elapsed() >= Duration::from_millis(2500) {
                        self.camera_primed = true;
                        tracing::warn!(
                            "[media={:p}] camera ES prime fallback after {} skipped chunks: bytes={} head={:02x?}",
                            Arc::as_ptr(&self.control),
                            self.camera_skipped_chunks,
                            es.len(),
                            &es[..es.len().min(16)]
                        );
                    } else {
                        self.camera_skipped_chunks += 1;
                        if self.camera_skipped_chunks == 1 {
                            self.request_recovery_keyframe(
                                "camera stream started without SPS/PPS; waiting for IDR",
                            );
                        }
                        continue;
                    }
                }
                tokio::select! {
                    result = self.tx.send(es) => { result.context("camera decoder stopped")?; }
                    _ = self.control.wait_stopped() => return Ok(()),
                }
            }
        } else {
            tokio::select! {
                result = self.tx.send(payload.to_vec()) => { result.context("video decoder stopped")?; }
                _ = self.control.wait_stopped() => return Ok(()),
            }
        }
        Ok(())
    }
}

pub(super) struct RtspState {
    caps: BTreeMap<&'static str, String>,
    port: u16,
    rtcp_port: u16,
    pub(super) url: String,
    pub(super) sequence: u32,
    pub(super) sent: BTreeMap<u32, String>,
    pub(super) session: Option<String>,
    options_sent: bool,
    setup_sent: bool,
    control: Arc<BridgeControl>,
}

impl RtspState {
    pub(super) fn new(
        caps: BTreeMap<&'static str, String>,
        port: u16,
        rtcp_port: u16,
        url: String,
        control: Arc<BridgeControl>,
    ) -> Self {
        Self {
            caps,
            port,
            rtcp_port,
            url,
            sequence: 0,
            sent: BTreeMap::new(),
            session: None,
            options_sent: false,
            setup_sent: false,
            control,
        }
    }

    pub(super) async fn handle(
        &mut self,
        socket: &mut TcpStream,
        message: crate::rtsp::RtspMessage,
    ) -> Result<()> {
        if message.start.starts_with("RTSP/") {
            let status = message.start.split_whitespace().nth(1).unwrap_or("");
            let cseq = message
                .headers
                .get("cseq")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
            let method = self.sent.remove(&cseq);
            if method.as_deref() == Some("SET_PARAMETER") {
                tracing::info!(
                    "[media={:p}] RTSP keyframe response: cseq={cseq} status={status}",
                    Arc::as_ptr(&self.control)
                );
                return Ok(()); // Optional IDR rejection does not close a playing stream.
            }
            ensure!(status == "200", "RTSP rejected: {}", message.start);
            match method.as_deref() {
                Some("SETUP") => {
                    self.session = Some(
                        message
                            .headers
                            .get("session")
                            .context("RTSP SETUP omitted Session")?
                            .split(';')
                            .next()
                            .unwrap()
                            .to_string(),
                    );
                    rtsp_request(
                        socket,
                        &mut self.sequence,
                        &mut self.sent,
                        "PLAY",
                        &self.url,
                        vec![("Session", self.session.clone().unwrap())],
                    )
                    .await?;
                }
                Some("PLAY") => {
                    tracing::info!(
                        "[media={:p}] RTSP PLAY started; requesting initial IDR keyframe",
                        Arc::as_ptr(&self.control)
                    );
                    self.control.request_keyframe();
                }
                _ => {}
            }
            return Ok(());
        }
        let method = message.start.split_whitespace().next().unwrap_or("");
        let cseq = message
            .headers
            .get("cseq")
            .cloned()
            .unwrap_or_else(|| "0".into());
        match method {
            "OPTIONS" => {
                rtsp_ok(
                    socket,
                    cseq,
                    &[(
                        "Public",
                        "org.wfa.wfd1.0, OPTIONS, GET_PARAMETER, SET_PARAMETER".into(),
                    )],
                    "",
                )
                .await?;
                if !self.options_sent {
                    rtsp_request(
                        socket,
                        &mut self.sequence,
                        &mut self.sent,
                        "OPTIONS",
                        "*",
                        vec![("Require", "org.wfa.wfd1.0".into())],
                    )
                    .await?;
                    self.options_sent = true;
                }
            }
            "GET_PARAMETER" => {
                let mut body = String::new();
                for line in message.body.lines() {
                    let name = line.split(':').next().unwrap_or("").trim();
                    if let Some(value) = self.caps.get(name) {
                        if matches!(
                            name,
                            "wfd_video_formats" | "wfd_audio_codecs" | "wfd_audio_codecs_v2"
                        ) {
                            tracing::info!(
                                "[media={:p}] RTSP GET_PARAMETER reply {name}={value}",
                                Arc::as_ptr(&self.control)
                            );
                        }
                        body.push_str(&format!("{name}: {value}\r\n"));
                    }
                }
                rtsp_ok(socket, cseq, &[], &body).await?;
            }
            "SET_PARAMETER" => {
                let values: BTreeMap<_, _> = message
                    .body
                    .lines()
                    .filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim(), v.trim())))
                    .collect();
                if let Some(fmt) = values.get("wfd_video_formats") {
                    tracing::info!(
                        "[media={:p}] RTSP SET_PARAMETER wfd_video_formats={fmt}",
                        Arc::as_ptr(&self.control)
                    );
                }
                if let Some(ac) = values.get("wfd_audio_codecs") {
                    tracing::info!(
                        "[media={:p}] RTSP SET_PARAMETER wfd_audio_codecs={ac}",
                        Arc::as_ptr(&self.control)
                    );
                }
                if let Some(ac2) = values.get("wfd_audio_codecs_v2") {
                    tracing::info!(
                        "[media={:p}] RTSP SET_PARAMETER wfd_audio_codecs_v2={ac2}",
                        Arc::as_ptr(&self.control)
                    );
                }
                if let Some(value) = values.get("wfd_presentation_URL") {
                    self.url = value
                        .split_whitespace()
                        .next()
                        .context("empty presentation URL")?
                        .into();
                }
                rtsp_ok(socket, cseq, &[], "").await?;
                if values.get("wfd_trigger_method") == Some(&"SETUP") && !self.setup_sent {
                    rtsp_request(
                        socket,
                        &mut self.sequence,
                        &mut self.sent,
                        "SETUP",
                        &self.url,
                        vec![(
                            "Transport",
                            format!(
                                "RTP/AVP/UDP;unicast;client_port={}-{}",
                                self.port, self.rtcp_port
                            ),
                        )],
                    )
                    .await?;
                    self.setup_sent = true;
                }
            }
            _ => rtsp_ok(socket, cseq, &[], "").await?,
        }
        Ok(())
    }
}

pub(crate) fn rtp_payload(packet: &[u8]) -> Result<&[u8]> {
    ensure!(
        packet.len() >= 12 && packet[0] >> 6 == 2,
        "invalid RTP header"
    );
    let mut offset = 12 + (packet[0] & 15) as usize * 4;
    if packet[0] & 16 != 0 {
        ensure!(packet.len() >= offset + 4, "truncated RTP extension");
        offset += 4 + u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize * 4;
    }
    let padding = if packet[0] & 32 != 0 {
        *packet.last().unwrap() as usize
    } else {
        0
    };
    ensure!(
        offset + padding <= packet.len(),
        "invalid RTP payload length"
    );
    Ok(&packet[offset..packet.len() - padding])
}

#[derive(Default)]
pub(super) struct RtpSequence {
    source: Option<(u32, u16)>,
}

impl RtpSequence {
    /// Called after validating the RTP header. Returns observed forward sequence gap count.
    pub(super) fn observe(&mut self, packet: &[u8]) -> u64 {
        let ssrc = u32::from_be_bytes(packet[8..12].try_into().unwrap());
        let sequence = u16::from_be_bytes([packet[2], packet[3]]);
        if let Some((previous_source, next)) = self.source
            && previous_source == ssrc
        {
            let gap = sequence.wrapping_sub(next);
            if gap >= 0x8000 {
                return 0;
            }
            self.source = Some((ssrc, sequence.wrapping_add(1)));
            return u64::from(gap);
        }
        self.source = Some((ssrc, sequence.wrapping_add(1)));
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_annex_b_h264_sps_and_hevc_vps_sps() {
        use crate::CameraCodec;

        // 4-byte start code H.264 SPS (0x67) + PPS (0x68) + IDR (0x65)
        let h264_idr = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0x00, 0x00, 0x00, 0x01, 0x68, 0xee,
            0x00, 0x00, 0x01, 0x65, 0x88,
        ];
        assert!(has_video_parameter_set(&h264_idr, CameraCodec::H264));

        // 3-byte start code H.264 SPS (0x27)
        let h264_3byte = [0x00, 0x00, 0x01, 0x27, 0x42, 0x00, 0x1f];
        assert!(has_video_parameter_set(&h264_3byte, CameraCodec::H264));

        // P-frame only (H.264 non-IDR slice 0x41) must NOT falsely match as SPS/VPS
        let p_only = [0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x22, 0x10];
        assert!(!has_video_parameter_set(&p_only, CameraCodec::H264));

        // HEVC VPS (type=32 -> header byte 0x40) / SPS (type=33 -> header byte 0x42)
        let hevc_vps = [0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c];
        assert!(has_video_parameter_set(&hevc_vps, CameraCodec::H265));
        let hevc_sps = [0x00, 0x00, 0x01, 0x42, 0x01, 0x01];
        assert!(has_video_parameter_set(&hevc_sps, CameraCodec::H265));

        // Empty or garbage input
        assert!(!has_video_parameter_set(&[], CameraCodec::H264));
        assert!(!has_video_parameter_set(
            &[0xff, 0x00, 0x11, 0x22],
            CameraCodec::H265
        ));
    }

    #[test]
    fn camera_wfd_formats_match_requested_resolution() {
        let f720 = camera_wfd_video_formats(1280, 720);
        assert!(f720.starts_with("28 00 03 1f 00000060 "));
        let f1080 = camera_wfd_video_formats(1920, 1080);
        assert!(f1080.starts_with("40 00 03 1f 00000180 "));
        let f480 = camera_wfd_video_formats(640, 480);
        assert!(f480.starts_with("00 00 03 1f 00000001 "));
    }

    #[test]
    fn mirror_wfd_formats_advertise_60fps_modes() {
        let caps = wfd_capabilities(7236, None);
        let fmt = caps.get("wfd_video_formats").unwrap();
        assert_eq!(
            fmt,
            "40 00 03 1f 000001e0 00000000 00000000 00 0000 0000 00 none none"
        );
    }
}
