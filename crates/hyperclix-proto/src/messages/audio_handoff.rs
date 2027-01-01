//! Wire primitives, SafetyData v1 crypto, and capability definitions for phone-to-PC audio handoff.
use super::audio_control::{KvValue, STATE_PAUSED, STATE_PLAYING, decode_kv_fields};
use aes::{
    Aes128,
    cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit},
};
use anyhow::{Context, Result, ensure};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use cbc::{Decryptor, Encryptor};
use crc::{CRC_32_MPEG_2, Crc};
use hmac::{Hmac, KeyInit as HmacKeyInit, Mac};
use md5::{Digest as _, Md5};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::net::Ipv4Addr;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

pub const SERVICE: &str = crate::service::SMARTPLAY;
pub const CONTROL_PORT: u16 = 8899;
pub const MICONNECT_PORT: u16 = 56666;
pub const LAN_DISCOVERY_PORT: u16 = 5355;
pub const RECEIVER_VERSION: &str = "2.1.6082018";
pub const RTSP_LIB_VERSION: &str = "audio-display-release4.0 2.1.6082018";
pub const RTSP_USER_AGENT: &str = "stagefright/1.1 (Linux;Android 4.1)";
pub const AUDIO_TS_PID: u16 = 0x1100;
pub const PES_ENCRYPTED_PREFIX_BYTES: usize = 256;
pub const TIMER_PACKET_LEN: usize = 40;
const MAX_COVER_BASE64_CHARS: usize = 2 * 1024 * 1024;

const SAFETY_HEADER_LEN: usize = 9;
const SAFETY_VERSION: u8 = 1;
const SAFETY_FLAGS: u8 = 0xE0;
const SAFETY_ENVELOPE_VALUE_TYPE: u32 = 30;
const AES_BLOCK_LEN: usize = 16;

const CRC_MPEG2: Crc<u32> = Crc::<u32>::new(&CRC_32_MPEG_2);

/// Fixed 12-line audio-only RTSP M3 GET_PARAMETER capability response.
pub const RTSP_CAPABILITIES_BODY: &str = "\
wfd_audio_codecs_v2: 15 3 3\r\n\
wfd_video_formats: none\r\n\
wfd_video_enctype: none\r\n\
wfd_video_gamuttype: none\r\n\
wfd_video_bitrate: none\r\n\
wfd_current_video_info: none\r\n\
wfd_client_rtp_ports: RTP/AVP/TCP;interleaved mode=play\r\n\
miplay_support_image: none\r\n\
wfd_standby_resume_capability: supported\r\n\
wfd_content_SP_protection: 4 1 256 3 1 1 0 0\r\n\
wfd_support_secure_win:enable\r\n\
device_info: -1 -1 -1 -1 -1 -1 -1\r\n";

/// SafetyData v1 integrity checksum: byte-swapped CRC-32/MPEG-2 (no final XOR).
pub fn safety_integrity_crc(ciphertext: &[u8]) -> u32 {
    CRC_MPEG2.checksum(ciphertext).swap_bytes()
}

/// Returns true if a control frame payload starts with the SafetyData v1 encrypted prefix.
pub fn is_safety_frame(payload: &[u8]) -> bool {
    payload.len() >= SAFETY_HEADER_LEN
        && payload[0] == 0x00
        && payload[1] == 0x07
        && payload[2] == SAFETY_VERSION
        && (payload[3] & 0x80) != 0
}

/// Stateful per-direction AES-128-CBC cipher with cross-frame IV chaining for SafetyData v1.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SafetyCipher {
    key: [u8; 16],
    iv: [u8; 16],
}

impl SafetyCipher {
    pub fn new(key: [u8; 16], iv: [u8; 16]) -> Self {
        Self { key, iv }
    }

    /// Encrypt plaintext with mandatory 1..=16 zero padding and wrap in a SafetyData v1 container.
    /// Advances the internal CBC IV to the last ciphertext block.
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Vec<u8> {
        let pad_len = AES_BLOCK_LEN - (plaintext.len() % AES_BLOCK_LEN);
        let padded_len = plaintext.len() + pad_len;
        let mut out = vec![0u8; SAFETY_HEADER_LEN + padded_len];
        out[SAFETY_HEADER_LEN..SAFETY_HEADER_LEN + plaintext.len()].copy_from_slice(plaintext);

        let ct = &mut out[SAFETY_HEADER_LEN..];
        let mut enc = Encryptor::<Aes128>::new(&self.key.into(), &self.iv.into());
        for chunk in ct.as_chunks_mut::<AES_BLOCK_LEN>().0 {
            let mut block = aes::Block::from(*chunk);
            enc.encrypt_block_inout((&mut block).into());
            chunk.copy_from_slice(&block);
        }
        self.iv
            .copy_from_slice(&ct[padded_len - AES_BLOCK_LEN..padded_len]);

        let crc = safety_integrity_crc(ct);
        out[0] = 0x00;
        out[1] = 0x07;
        out[2] = SAFETY_VERSION;
        out[3] = SAFETY_FLAGS;
        out[4] = pad_len as u8;
        out[5..9].copy_from_slice(&crc.to_be_bytes());
        out
    }

    /// Verify SafetyData v1 header + CRC, decrypt with chained CBC, verify zero padding,
    /// and advance the internal CBC IV to the last ciphertext block.
    pub fn decrypt(&mut self, frame: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            frame.len() >= SAFETY_HEADER_LEN,
            "SafetyData frame shorter than header"
        );
        ensure!(
            frame[0] == 0x00 && frame[1] == 0x07,
            "invalid SafetyData header length prefix"
        );
        ensure!(
            frame[2] == SAFETY_VERSION,
            "unsupported SafetyData version {}",
            frame[2]
        );
        let flags = frame[3];
        ensure!(flags & 0x80 != 0, "SafetyData frame is not encrypted");
        let pad_len = if flags & 0x40 != 0 {
            frame[4] as usize
        } else {
            0
        };
        let expected_crc = u32::from_be_bytes([frame[5], frame[6], frame[7], frame[8]]);
        let ct = &frame[SAFETY_HEADER_LEN..];
        ensure!(
            !ct.is_empty() && ct.len().is_multiple_of(AES_BLOCK_LEN),
            "SafetyData ciphertext length {} is not block-aligned",
            ct.len()
        );
        ensure!(
            safety_integrity_crc(ct) == expected_crc,
            "SafetyData CRC mismatch"
        );
        ensure!(
            pad_len <= ct.len(),
            "SafetyData padding {pad_len} exceeds ciphertext {}",
            ct.len()
        );

        let mut plain = ct.to_vec();
        let mut dec = Decryptor::<Aes128>::new(&self.key.into(), &self.iv.into());
        for chunk in plain.as_chunks_mut::<AES_BLOCK_LEN>().0 {
            let mut block = aes::Block::from(*chunk);
            dec.decrypt_block_inout((&mut block).into());
            chunk.copy_from_slice(&block);
        }
        // Advance IV before padding check so callers see consistent chain state on valid frames.
        let pt_len = ct.len() - pad_len;
        ensure!(
            plain[pt_len..].iter().all(|&b| b == 0),
            "SafetyData zero-padding verification failed"
        );
        self.iv
            .copy_from_slice(&ct[ct.len() - AES_BLOCK_LEN..ct.len()]);
        plain.truncate(pt_len);
        Ok(plain)
    }
}

/// Encode a `0x14xx` safety command envelope:
/// `[tag_len=3][tag("cmd"|"ack")][value_type=30 u32 LE][data_len u8][data]`.
pub fn encode_safety_envelope(is_ack: bool, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        data.len() <= u8::MAX as usize,
        "safety envelope payload exceeds 255 bytes"
    );
    let tag = if is_ack { b"ack" } else { b"cmd" };
    let mut out = Vec::with_capacity(1 + tag.len() + 4 + 1 + data.len());
    out.push(tag.len() as u8);
    out.extend_from_slice(tag);
    out.extend_from_slice(&SAFETY_ENVELOPE_VALUE_TYPE.to_le_bytes());
    out.push(data.len() as u8);
    out.extend_from_slice(data);
    Ok(out)
}

/// Decode a `0x14xx` safety command envelope, returning `(tag, payload_bytes)`.
pub fn decode_safety_envelope(bytes: &[u8]) -> Result<(&str, &[u8])> {
    ensure!(bytes.len() >= 6, "safety envelope too short");
    let tag_len = bytes[0] as usize;
    ensure!(
        bytes.len() >= 1 + tag_len + 5,
        "safety envelope truncated before data length"
    );
    let tag = std::str::from_utf8(&bytes[1..1 + tag_len]).context("non-UTF-8 envelope tag")?;
    let data_len = bytes[1 + tag_len + 4] as usize;
    let start = 1 + tag_len + 5;
    ensure!(
        bytes.len() >= start + data_len,
        "safety envelope data truncated"
    );
    Ok((tag, &bytes[start..start + data_len]))
}

/// Derive the 32-char lowercase hex control-channel `authKey` from socket endpoints:
/// `MD5(letterize(local_ip + local_port + peer_ip + peer_port))` where `'0'..='9'` -> `'a'..='j'`.
pub fn derive_control_auth_key(
    local_ip: Ipv4Addr,
    local_port: u16,
    peer_ip: Ipv4Addr,
    peer_port: u16,
) -> Zeroizing<String> {
    let raw = format!("{local_ip}{local_port}{peer_ip}{peer_port}");
    let letterized: Vec<u8> = raw
        .bytes()
        .map(|b| {
            if b.is_ascii_digit() {
                b'a' + (b - b'0')
            } else {
                b
            }
        })
        .collect();
    let digest = Md5::digest(&letterized);
    Zeroizing::new(hex::encode(digest))
}

/// Compute lowercase 64-char hex HMAC-SHA256.
pub fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as HmacKeyInit>::new_from_slice(key)
        .expect("HMAC-SHA256 accepts keys of any length");
    mac.update(msg);
    hex::encode(mac.finalize().into_bytes())
}

/// Deterministically derive a stable 14-digit decimal receiver ID from an identity seed.
pub fn derive_receiver_device_id(seed: &str) -> String {
    let digest = Md5::digest(seed.as_bytes());
    let num = u64::from_be_bytes(digest[..8].try_into().unwrap()) % 100_000_000_000_000;
    format!("{num:014}")
}

/// Build the `0x1401` SafetyInfoAck JSON selection from a `0x1400` SafetyInfo offer.
/// Prefers `aesKeyType = "2"` (first 16 ASCII bytes of `authKey`) when offered, falling back to `"1"`.
pub fn build_safety_selection_json(offer_json: &[u8]) -> (String, &'static str) {
    let aes_key_type = if let Ok(v) = serde_json::from_slice::<serde_json::Value>(offer_json) {
        let supports_type_2 = v
            .get("aesKeyType")
            .and_then(|f| match f {
                serde_json::Value::String(s) => Some(s.split(',').any(|t| t.trim() == "2")),
                serde_json::Value::Array(arr) => Some(
                    arr.iter()
                        .any(|x| x.as_str() == Some("2") || x.as_u64() == Some(2)),
                ),
                serde_json::Value::Number(n) => Some(n.as_u64() == Some(2)),
                _ => None,
            })
            .unwrap_or(false);
        if supports_type_2 { "2" } else { "1" }
    } else {
        "1"
    };
    let json = format!(
        r#"{{"aesIvType":"2","aesKeyType":"{aes_key_type}","authAlgorithmType":"4","authKeyType":"1","integrityType":"1","result":"0"}}"#
    );
    (json, aes_key_type)
}

#[derive(Deserialize)]
struct AuthMsgPayload {
    #[serde(rename = "authMsg")]
    auth_msg: String,
}

#[derive(Deserialize)]
struct AuthMsgAckPayload {
    #[serde(rename = "authMsgAck")]
    auth_msg_ack: String,
}

pub fn encode_safety_auth_json(auth_msg: &str) -> String {
    format!("{{\n\t\"authMsg\": \"{auth_msg}\" \n}} \n")
}

pub fn encode_safety_auth_ack_json(auth_msg_ack: &str) -> String {
    format!("{{\n\t\"authMsgAck\": \"{auth_msg_ack}\",\n\t\"result\": \"0\" \n}} \n")
}

pub fn parse_safety_auth_msg(json: &[u8]) -> Result<String> {
    let parsed: AuthMsgPayload =
        serde_json::from_slice(json).context("parse SafetyAuth authMsg JSON")?;
    ensure!(!parsed.auth_msg.is_empty(), "empty authMsg in SafetyAuth");
    Ok(parsed.auth_msg)
}

pub fn parse_safety_auth_ack(json: &[u8]) -> Result<String> {
    let parsed: AuthMsgAckPayload =
        serde_json::from_slice(json).context("parse SafetyAuthAck authMsgAck JSON")?;
    ensure!(
        !parsed.auth_msg_ack.is_empty(),
        "empty authMsgAck in SafetyAuthAck"
    );
    Ok(parsed.auth_msg_ack)
}

/// Stream key material delivered by `0x006C` SetMirrorKey (and pre-delivered on channel A).
#[derive(Clone, Debug, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct MirrorKey {
    #[serde(default)]
    pub wlan0ip: String,
    #[serde(rename = "authKey", default)]
    pub auth_key: String,
    #[serde(rename = "streamKey", default)]
    pub stream_key: String,
    #[serde(rename = "streamIV", default)]
    pub stream_iv: String,
}

impl MirrorKey {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let trimmed = trim_nul_and_space(bytes);
        serde_json::from_slice(trimmed).context("parse SetMirrorKey JSON")
    }

    /// 16-byte ASCII stream decryption key for PID 4352 PES payloads.
    pub fn stream_key_bytes(&self) -> Result<Zeroizing<[u8; 16]>> {
        let raw = self.stream_key.as_bytes();
        ensure!(
            raw.len() == 16,
            "streamKey must be 16 ASCII bytes, got {}",
            raw.len()
        );
        let mut key = Zeroizing::new([0u8; 16]);
        key.copy_from_slice(raw);
        Ok(key)
    }
}

/// Parsed RTSP target from a `0x0000` Open payload (`wfd://<ip>:<port>?mirrorMode=...`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenTarget {
    pub host_ip: Ipv4Addr,
    pub port: u16,
    pub mirror_mode: u8,
}

impl OpenTarget {
    /// Locate `wfd://` inside the payload (skipping any optional prefix bytes) and parse it.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let needle = b"wfd://";
        let pos = bytes
            .windows(needle.len())
            .position(|w| w == needle)
            .context("Open payload missing wfd:// URI")?;
        let slice = trim_nul_and_space(&bytes[pos..]);
        let text = std::str::from_utf8(slice).context("Open URI is not UTF-8")?;
        let rest = &text[needle.len()..];
        let (addr_part, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (ip_str, port_str) = addr_part
            .split_once(':')
            .context("Open URI missing host:port")?;
        let host_ip: Ipv4Addr = ip_str.parse().context("invalid IPv4 in Open URI")?;
        let port: u16 = port_str.parse().context("invalid port in Open URI")?;
        ensure!(port != 0, "Open URI port is zero");
        let mirror_mode = query
            .split('&')
            .find_map(|kv| kv.strip_prefix("mirrorMode="))
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(1);
        Ok(Self {
            host_ip,
            port,
            mirror_mode,
        })
    }
}

fn json_number(value: &serde_json::Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

/// State snapshots use a scalar on the stream connection or JSON on the player connection.
pub fn parse_playback_state(payload: &[u8]) -> Option<u8> {
    let state = match payload {
        [state] | [0, state] | [0, 0, 0, state] | [0, 0, 0, 0, state] => *state,
        _ => {
            let json: serde_json::Value =
                serde_json::from_slice(trim_nul_and_space(payload)).ok()?;
            let state = ["setState", "state", "mediaState", "playState"]
                .iter()
                .find_map(|key| json_number(&json[key]))?;
            u8::try_from(state).ok()?
        }
    };
    matches!(state, STATE_PLAYING | STATE_PAUSED).then_some(state)
}

/// Track information shared by the stream and player control connections.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AudioMediaMetadata {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_art: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
}

/// Inspect image magic bytes and return a standard file extension when recognized.
pub fn cover_image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 12 {
        return None;
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("png")
    } else if &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else {
        None
    }
}

fn decode_inline_cover(raw: &str) -> Option<Vec<u8>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_COVER_BASE64_CHARS {
        return None;
    }
    let payload = trimmed
        .split_once("base64,")
        .map_or(trimmed, |(_, rest)| rest);
    let compact: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() < 16 {
        return None;
    }
    let bytes = STANDARD
        .decode(&compact)
        .or_else(|_| STANDARD_NO_PAD.decode(&compact))
        .or_else(|_| URL_SAFE.decode(&compact))
        .or_else(|_| URL_SAFE_NO_PAD.decode(&compact))
        .ok()?;
    cover_image_extension(&bytes).map(|_| bytes)
}

fn parse_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

impl AudioMediaMetadata {
    /// Ignore unrelated notifications and empty capability probes.
    pub fn parse(payload: &[u8]) -> Option<Self> {
        let text = trim_nul_and_space(payload);
        let meta = if matches!(text.first(), Some(b'{' | b'[')) {
            let mut meta = Self::default();
            meta.read_json(&serde_json::from_slice(text).ok()?, 0);
            meta
        } else {
            // Binary values may end in zero bytes, including the duration.
            Self::parse_tlv(payload)
        };
        (!meta.title.is_empty()
            || !meta.artist.is_empty()
            || !meta.album.is_empty()
            || meta.cover_art.is_some()
            || meta.cover_url.is_some())
        .then_some(meta)
    }

    /// Merge an incoming metadata update into the active track, preserving cover art across
    /// same-track updates and allowing standalone artwork updates without wiping track fields.
    /// Returns `true` when the active track identity changed.
    pub fn merge_from(&mut self, next: Self) -> bool {
        let has_track = !next.title.is_empty() || !next.artist.is_empty() || !next.album.is_empty();
        if !has_track {
            if next.cover_art.is_some() {
                self.cover_art = next.cover_art;
            }
            if next.cover_url.is_some() {
                self.cover_url = next.cover_url;
            }
            if next.duration_ms > 0 {
                self.duration_ms = next.duration_ms;
            }
            return false;
        }
        let changed =
            self.title != next.title || self.artist != next.artist || self.album != next.album;
        let cover_art = next
            .cover_art
            .or_else(|| (!changed).then(|| self.cover_art.take()).flatten());
        let cover_url = next
            .cover_url
            .or_else(|| (!changed).then(|| self.cover_url.take()).flatten());
        let duration_ms = if next.duration_ms > 0 || changed {
            next.duration_ms
        } else {
            self.duration_ms
        };
        self.title = next.title;
        self.artist = next.artist;
        self.album = next.album;
        self.duration_ms = duration_ms;
        self.cover_art = cover_art;
        self.cover_url = cover_url;
        changed
    }

    pub fn parse_tlv(payload: &[u8]) -> Self {
        let mut meta = Self::default();
        for (key, value) in decode_kv_fields(payload) {
            match value {
                KvValue::Nested(inner) => {
                    for (key, field) in decode_kv_fields(inner) {
                        meta.read_field(key, field);
                    }
                }
                KvValue::Str(s) if Self::is_container(key) => {
                    if let Ok(json) = serde_json::from_str(s) {
                        meta.read_json(&json, 0);
                    }
                }
                field => meta.read_field(key, field),
            }
        }
        meta
    }

    fn is_container(key: &str) -> bool {
        matches!(key, "mediaInfo" | "media_info" | "mediaInfoEx" | "metadata")
    }

    fn read_json(&mut self, value: &serde_json::Value, depth: u8) {
        let value = value.get(0).unwrap_or(value);
        let Some(fields) = value.as_object() else {
            return;
        };
        for (key, value) in fields {
            // The envelopes can contain objects or JSON encoded as text.
            if Self::is_container(key) && depth < 3 {
                if let Some(s) = value.as_str() {
                    if let Ok(nested) = serde_json::from_str(s) {
                        self.read_json(&nested, depth + 1);
                    }
                } else {
                    self.read_json(value, depth + 1);
                }
            } else if let Some(s) = value.as_str() {
                self.read_field(key, KvValue::Str(s));
            } else if let Some(n) = value.as_u64() {
                self.read_field(key, KvValue::U64(n));
            }
        }
    }

    fn read_field(&mut self, key: &str, value: KvValue<'_>) {
        match (key, value) {
            ("mTitle" | "title" | "songName", KvValue::Str(s)) => self.title = s.trim().to_owned(),
            ("mArtist" | "artist" | "singer", KvValue::Str(s)) => self.artist = s.trim().to_owned(),
            ("mAlbum" | "album", KvValue::Str(s)) => self.album = s.trim().to_owned(),
            ("mDuration" | "duration" | "durationMs" | "duration_ms", v) => {
                self.duration_ms = match v {
                    KvValue::U64(ms) => ms,
                    KvValue::U32(ms) => u64::from(ms),
                    KvValue::Str(s) => s.parse().unwrap_or_default(),
                    _ => return,
                }
            }
            (
                "mArt" | "artwork" | "mCover" | "cover" | "mAlbumArt" | "albumArt" | "mBitmap",
                KvValue::Bytes(bytes),
            ) => {
                if cover_image_extension(bytes).is_some() {
                    self.cover_art = Some(bytes.to_vec());
                }
            }
            (
                "mArt" | "artwork" | "mCover" | "cover" | "mAlbumArt" | "albumArt" | "mBitmap",
                KvValue::Str(s),
            ) => {
                if let Some(url) = parse_http_url(s) {
                    self.cover_url = Some(url);
                } else if let Some(bytes) = decode_inline_cover(s) {
                    self.cover_art = Some(bytes);
                }
            }
            (
                "mCoverUrl" | "coverUrl" | "artworkUrl" | "albumArtUrl" | "picUrl",
                KvValue::Str(s),
            ) => {
                if let Some(url) = parse_http_url(s) {
                    self.cover_url = Some(url);
                } else if let Some(bytes) = decode_inline_cover(s) {
                    self.cover_art = Some(bytes);
                }
            }
            _ => {}
        }
    }
}

/// Parse the RTSP `wfd_timer_server_port` header (`<ipv4_u32>:<port>`, `<a.b.c.d>:<port>`, or
/// `<port>`), accepting only endpoints matching the authenticated `peer_ip`.
pub fn parse_timer_server_port(value: &str, peer_ip: Ipv4Addr) -> Option<u16> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (host_opt, port_str) = match trimmed.rsplit_once(':') {
        Some((host, port)) => (Some(host.trim()), port.trim()),
        None => (None, trimmed),
    };
    let port: u16 = port_str.parse().ok()?;
    if port == 0 {
        return None;
    }
    if let Some(host) = host_opt
        && !host.is_empty()
    {
        let matched = if let Ok(ip) = host.parse::<Ipv4Addr>() {
            ip == peer_ip
        } else if let Ok(raw) = host.parse::<u32>() {
            Ipv4Addr::from(raw) == peer_ip || Ipv4Addr::from(raw.swap_bytes()) == peer_ip
        } else {
            false
        };
        if !matched {
            return None;
        }
    }
    Some(port)
}

/// Encode a 40-byte little-endian UDP clock-sync probe packet:
/// `[0..8) client_send_us | [8..16) 0 | [16..24) 0 | [24..32) 0 | [32..36) seq | [36..40) 0`.
pub fn encode_timer_request(client_send_us: i64, sequence: u32) -> [u8; TIMER_PACKET_LEN] {
    let mut pkt = [0u8; TIMER_PACKET_LEN];
    pkt[0..8].copy_from_slice(&client_send_us.to_le_bytes());
    pkt[32..36].copy_from_slice(&sequence.to_le_bytes());
    pkt
}

/// Decode a 40-byte UDP clock-sync response and compute `(offset_us, rtt_us)`, where
/// `source_now_us ~= local_now_us + offset_us`.
pub fn decode_timer_response(
    packet: &[u8; TIMER_PACKET_LEN],
    expected_seq: u32,
    client_recv_us: i64,
) -> Option<(i64, i64)> {
    let seq = u32::from_le_bytes(packet[32..36].try_into().ok()?);
    if seq != expected_seq {
        return None;
    }
    let t1 = i128::from(i64::from_le_bytes(packet[0..8].try_into().ok()?));
    let t2 = i128::from(i64::from_le_bytes(packet[16..24].try_into().ok()?));
    let t3 = i128::from(i64::from_le_bytes(packet[24..32].try_into().ok()?));
    let t4 = i128::from(client_recv_us);
    if t2 <= 0 || t3 < t2 || t4 < t1 {
        return None;
    }
    let server_proc = t3 - t2;
    let rtt = (t4 - t1) - server_proc;
    if rtt < 0 {
        return None;
    }
    let offset = ((t2 - t1) + (t3 - t4)) / 2;
    Some((i64::try_from(offset).ok()?, i64::try_from(rtt).ok()?))
}

/// Consistent receiver identity shared across `_lyra-mdns._udp`, `_mi-connect._udp`,
/// and UDP 5355 `_miplay_lan._tcp` announcements so the phone correlates all three records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioDiscoveryIdentity {
    /// 8-char uppercase hex identifier (matches `mac[2..6]`).
    pub device_id: String,
    /// DNS-safe display label (no `.`, <= 27 UTF-8 bytes).
    pub display_name: String,
    /// Single-label DNS instance name `<display_name>(<10-char hash suffix>)`.
    pub instance_name: String,
    /// 4-char standard base64 of the 3-char base64url(SHA256(device_id)) prefix.
    pub id_hash: String,
    /// Stable locally-administered 6-byte MAC (`02:48:<device_id bytes>`).
    pub mac: [u8; 6],
    /// Standard base64 of `mac` (8 chars).
    pub mac_b64: String,
    /// Positive 31-bit integer ID derived from `mac[2..6]`.
    pub stable_id: u32,
}

impl AudioDiscoveryIdentity {
    pub fn new(short_id: &str, name: &str) -> Self {
        let mut id_bytes = [0u8; 4];
        if let Ok(parsed) = u32::from_str_radix(short_id.trim(), 16) {
            id_bytes = parsed.to_be_bytes();
        } else {
            let digest = Sha256::digest(short_id.as_bytes());
            id_bytes.copy_from_slice(&digest[..4]);
        }
        let device_id = format!(
            "{:02X}{:02X}{:02X}{:02X}",
            id_bytes[0], id_bytes[1], id_bytes[2], id_bytes[3]
        );
        let mac = [
            0x02,
            0x48,
            id_bytes[0],
            id_bytes[1],
            id_bytes[2],
            id_bytes[3],
        ];
        let mac_b64 = STANDARD.encode(mac);
        let stable_id = u32::from_be_bytes(id_bytes) & 0x7FFF_FFFF;

        let hash = Sha256::digest(device_id.as_bytes());
        let b64url = URL_SAFE_NO_PAD.encode(hash);
        let id_hash = STANDARD.encode(&b64url.as_bytes()[..3]);
        let suffix = &b64url[..10];

        let sanitized: String = name
            .trim()
            .chars()
            .map(|c| if c == '.' || c.is_control() { ' ' } else { c })
            .collect();
        let trimmed = sanitized.trim();
        let display_name = if trimmed.is_empty() {
            "HyperClix".to_owned()
        } else {
            std::str::from_utf8(truncate_utf8_bytes(trimmed, 27))
                .unwrap_or("HyperClix")
                .trim()
                .to_owned()
        };
        let instance_name = format!("{display_name}({suffix})");

        Self {
            device_id,
            display_name,
            instance_name,
            id_hash,
            mac,
            mac_b64,
            stable_id,
        }
    }

    pub fn mac_colon_upper(&self) -> String {
        format!(
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            self.mac[0], self.mac[1], self.mac[2], self.mac[3], self.mac[4], self.mac[5]
        )
    }

    /// Binary `_lyra-mdns._udp` `AppData` payload for audio receiver discovery.
    pub fn lyra_app_data(&self, port: u16) -> Vec<u8> {
        let name_bytes = self.display_name.as_bytes();
        let mut out = Vec::with_capacity(32 + name_bytes.len());
        out.extend_from_slice(&[0x00, 0x40, 0x03]);
        out.extend_from_slice(&self.mac[2..6]);
        out.extend_from_slice(&[0x00, 0x05, 0x19, 0x24, 0x10, 0x01, 0x03]);
        out.extend_from_slice(&[0x0A, 0x03, 0x01]);
        out.extend_from_slice(&port.to_be_bytes());
        out.extend_from_slice(&[0x01, 0x01, 0x80, 0x02, name_bytes.len() as u8]);
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&[0x25, 0x01, 0x03]);
        out
    }

    /// TXT key-value pairs for `_mi-connect._udp.local.` (capability descriptor advertises TCP 8899).
    pub fn miconnect_txt(&self) -> Vec<Vec<u8>> {
        [
            ("version", "196608"),
            ("apps", "[5]"),
            ("flags", "CgE="),
            ("name", self.display_name.as_str()),
            ("idHash", self.id_hash.as_str()),
            ("dev", "4"),
            ("sec", "4"),
            ("appsData", "gQAEBIMiww=="),
            ("mac", self.mac_b64.as_str()),
        ]
        .into_iter()
        .map(|(k, v)| format!("{k}={v}").into_bytes())
        .collect()
    }

    /// TXT `appdata=...` JSON string for UDP 5355 `_miplay_lan._tcp.local.`.
    pub fn lan_discovery_txt(&self) -> String {
        format!(
            "appdata={{\"supportLyra\":true,\"mac\":\"{}\",\"ID\":{},\"type\":3,\"idhash\":\"{}\",\"extraAbility\":0}}",
            self.mac_colon_upper(),
            self.stable_id,
            self.id_hash,
        )
    }
}

/// Mask middle two IPv4 octets in the receiver DebugInfo TXT format.
pub fn encode_debug_ip(ip: Ipv4Addr) -> String {
    let [a, b, c, d] = ip.octets();
    let mask = |octet: u8| -> String {
        octet
            .to_string()
            .bytes()
            .map(|ch| (b'#' + (ch - b'0')) as char)
            .collect()
    };
    format!("{a}.{}.{}.{d}", mask(b), mask(c))
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &[u8] {
    let mut end = s.len().min(max_bytes);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s.as_bytes()[..end]
}

fn trim_nul_and_space(bytes: &[u8]) -> &[u8] {
    let mut s = bytes;
    while let Some(&last) = s.last() {
        if last == 0 || last.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    while let Some(&first) = s.first() {
        if first == 0 || first.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_swapped_mpeg2_crc(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            let idx = (crc as u8) ^ b;
            let mut val = u32::from(idx) << 24;
            for _ in 0..8 {
                val = if val & 0x8000_0000 != 0 {
                    (val << 1) ^ 0x04C1_1DB7
                } else {
                    val << 1
                };
            }
            crc = val.swap_bytes() ^ (crc >> 8);
        }
        crc
    }

    #[test]
    fn crc_matches_byte_swapped_mpeg2_variant() {
        for input in [
            b"".as_slice(),
            b"123456789",
            b"hyperclix-audio-safety-frame-test-vector",
        ] {
            assert_eq!(
                safety_integrity_crc(input),
                reference_swapped_mpeg2_crc(input)
            );
        }
    }

    #[test]
    fn safety_cipher_chains_iv_across_frames_and_rejects_tampering() {
        let key = *b"0123456789abcdef";
        let iv = *b"0123456789abcdef";
        let mut enc = SafetyCipher::new(key, iv);
        let mut dec = SafetyCipher::new(key, iv);

        for msg in [
            b"".as_slice(),
            b"hello",
            b"0123456789abcdef", // exact 16-byte block must still append 16 zero pad bytes
            b"{\"authMsg\":\"0123456789abcdef0123456789abcdef\"}",
        ] {
            let wire = enc.encrypt(msg);
            assert!(is_safety_frame(&wire));
            assert_eq!(wire[4] as usize, 16 - (msg.len() % 16));
            let plain = dec.decrypt(&wire).unwrap();
            assert_eq!(plain, msg);
        }

        // Tampered ciphertext must fail CRC before touching IV.
        let mut bad = enc.encrypt(b"integrity-check");
        let last = bad.len() - 1;
        bad[last] ^= 0x01;
        assert!(dec.decrypt(&bad).is_err());
    }

    #[test]
    fn safety_envelope_auth_key_hmac_and_selection_work() {
        let env = encode_safety_envelope(false, br#"{"authMsg":"abcd"}"#).unwrap();
        let (tag, body) = decode_safety_envelope(&env).unwrap();
        assert_eq!(tag, "cmd");
        assert_eq!(body, br#"{"authMsg":"abcd"}"#);

        let key = derive_control_auth_key(
            Ipv4Addr::new(192, 168, 1, 10),
            8899,
            Ipv4Addr::new(192, 168, 1, 20),
            54321,
        );
        assert_eq!(key.len(), 32);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));

        let mac = hmac_sha256_hex(key.as_bytes(), b"0123456789abcdef0123456789abcdef");
        assert_eq!(mac.len(), 64);

        let (sel2, kind2) = build_safety_selection_json(br#"{"aesKeyType":"1,2"}"#);
        assert_eq!(kind2, "2");
        assert!(sel2.contains(r#""aesKeyType":"2""#));

        let (sel1, kind1) = build_safety_selection_json(br#"{"aesKeyType":"1"}"#);
        assert_eq!(kind1, "1");
        assert!(sel1.contains(r#""aesKeyType":"1""#));

        let did = derive_receiver_device_id("account-seed");
        assert_eq!(did.len(), 14);
        assert!(did.bytes().all(|b| b.is_ascii_digit()));
    }

    #[test]
    fn parses_mirror_key_and_open_target_with_optional_prefix() {
        let raw_key = br#"{"wlan0ip":"192.168.1.20","authKey":"0123456789abcdef","streamKey":"fedcba9876543210","streamIV":"aaaaaaaaaaaaaaaa"}"#;
        let mk = MirrorKey::parse(raw_key).unwrap();
        assert_eq!(mk.auth_key, "0123456789abcdef");
        assert_eq!(&*mk.stream_key_bytes().unwrap(), b"fedcba9876543210");

        let mut open = vec![0x00, 0x01, 0x02, 0x03];
        open.extend_from_slice(b"wfd://192.168.1.20:7236?mirrorMode=1\0");
        let target = OpenTarget::parse(&open).unwrap();
        assert_eq!(
            target,
            OpenTarget {
                host_ip: Ipv4Addr::new(192, 168, 1, 20),
                port: 7236,
                mirror_mode: 1,
            }
        );
    }

    #[test]
    fn parses_player_state_without_treating_idle_as_pause() {
        assert_eq!(parse_playback_state(&[0, 0, 0, 2]), Some(STATE_PLAYING));
        assert_eq!(
            parse_playback_state(br#"{"setState":"3"}"#),
            Some(STATE_PAUSED)
        );
        assert_eq!(parse_playback_state(br#"{"state":0}"#), None);
        assert_eq!(parse_playback_state(&[0xff, 3]), None);
    }

    #[test]
    fn reads_track_json_from_both_control_envelopes() {
        let track = serde_json::json!({
            "mTitle": "片段，\"一\"",
            "mArtist": "合奏",
            "mAlbum": "现场",
            "mDuration": "125000",
            "volume": 0
        });
        for body in [
            track.clone(),
            serde_json::json!({"mediaInfo": track}),
            serde_json::json!({"mediaInfoEx": {"metadata": track.to_string()}}),
        ] {
            let bytes = format!("{body}\0");
            let meta = AudioMediaMetadata::parse(bytes.as_bytes()).unwrap();
            assert_eq!(meta.title, "片段，\"一\"");
            assert_eq!(meta.artist, "合奏");
            assert_eq!(meta.album, "现场");
            assert_eq!(meta.duration_ms, 125_000);
        }
        assert!(AudioMediaMetadata::parse(br#"{"state":2}"#).is_none());
        assert!(AudioMediaMetadata::parse(br#"{"mTitle":"unfinished"#).is_none());
        assert!(
            AudioMediaMetadata::parse(&crate::messages::audio_control::EMPTY_MEDIA_INFO_EX_NOTIFY)
                .is_none()
        );
    }

    #[test]
    fn parses_media_metadata_from_tlv() {
        let mut payload = Vec::new();
        for (k, v) in [
            ("mTitle", "Song"),
            ("mArtist", "Artist"),
            ("mAlbum", "Album"),
        ] {
            payload.push(k.len() as u8);
            payload.extend_from_slice(k.as_bytes());
            payload.push(0x04);
            payload.extend_from_slice(&(v.len() as u16).to_be_bytes());
            payload.extend_from_slice(v.as_bytes());
        }
        payload.push(9);
        payload.extend_from_slice(b"mDuration");
        payload.push(0x09);
        payload.extend_from_slice(&215_000u64.to_be_bytes());

        let meta = AudioMediaMetadata::parse(&payload).unwrap();
        let mut wrapped = b"\x0bmediaInfoEx\x16".to_vec();
        wrapped.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        wrapped.extend_from_slice(&payload);
        assert_eq!(AudioMediaMetadata::parse(&wrapped).as_ref(), Some(&meta));
        assert_eq!(
            meta,
            AudioMediaMetadata {
                title: "Song".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                duration_ms: 215_000,
                cover_art: None,
                cover_url: None,
            }
        );
    }

    #[test]
    fn parses_inline_and_url_cover_art_and_merges_updates() {
        let png = [
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
        ];
        let b64 = STANDARD.encode(png);
        let body = serde_json::json!({
            "mTitle": "Track A",
            "mArtist": "Artist",
            "mArt": format!("data:image/png;base64,{b64}"),
            "mCoverUrl": "https://example.invalid/cover.png"
        });
        let mut meta = AudioMediaMetadata::parse(body.to_string().as_bytes()).unwrap();
        assert_eq!(meta.cover_art.as_deref(), Some(png.as_slice()));
        assert_eq!(
            meta.cover_url.as_deref(),
            Some("https://example.invalid/cover.png")
        );
        assert_eq!(cover_image_extension(&png), Some("png"));

        // Same track without artwork keeps the existing cover.
        let same =
            AudioMediaMetadata::parse(br#"{"mTitle":"Track A","mArtist":"Artist"}"#).unwrap();
        assert!(!meta.merge_from(same));
        assert_eq!(meta.cover_art.as_deref(), Some(png.as_slice()));

        // Track change clears stale cover art when the new track omits it.
        let next =
            AudioMediaMetadata::parse(br#"{"mTitle":"Track B","mArtist":"Artist"}"#).unwrap();
        assert!(meta.merge_from(next));
        assert!(meta.cover_art.is_none());
        assert!(meta.cover_url.is_none());

        // Reject non-image base64 payloads.
        let bogus = serde_json::json!({"mArt": STANDARD.encode(b"not-an-image-at-all")});
        assert!(AudioMediaMetadata::parse(bogus.to_string().as_bytes()).is_none());
    }

    #[test]
    fn parses_timer_server_port_and_computes_clock_offset_and_rtt() {
        let peer = Ipv4Addr::new(192, 168, 1, 2);
        let ip_u32 = u32::from(peer);
        assert_eq!(
            parse_timer_server_port(&format!("{ip_u32}:40000"), peer),
            Some(40000)
        );
        assert_eq!(
            parse_timer_server_port(&format!("{}:40001", ip_u32.swap_bytes()), peer),
            Some(40001)
        );
        assert_eq!(
            parse_timer_server_port("192.168.1.2:40002", peer),
            Some(40002)
        );
        assert_eq!(parse_timer_server_port("40003", peer), Some(40003));
        assert_eq!(parse_timer_server_port("192.168.1.99:40002", peer), None);
        assert_eq!(parse_timer_server_port("192.168.1.2:0", peer), None);

        let mut pkt = encode_timer_request(5_000, 7);
        // Source clock is +1000 us ahead, one-way network delay 100 us, server proc 10 us.
        pkt[16..24].copy_from_slice(&(6_100i64).to_le_bytes());
        pkt[24..32].copy_from_slice(&(6_110i64).to_le_bytes());
        assert_eq!(decode_timer_response(&pkt, 7, 5_210), Some((1_000, 200)));
        assert_eq!(decode_timer_response(&pkt, 8, 5_210), None);
    }
}
