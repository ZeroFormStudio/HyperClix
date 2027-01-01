//! Control-channel framing, key-value TLV codecs, and receiver notifications for audio handoff.
use anyhow::{Result, ensure};
use bytes::BufMut;

pub const FRAME_MARKER: u8 = b'$';
pub const FRAME_HEADER_LEN: usize = 9;
/// Upper bound covering track metadata frames carrying inline cover artwork.
pub const MAX_FRAME_PAYLOAD_LEN: usize = 2 * 1024 * 1024;

// Control-channel command IDs (big-endian u16 in the 9-byte header).
pub const CMD_OPEN: u16 = 0x0000;
pub const CMD_OPEN_ACK: u16 = 0x0001;
pub const CMD_CLOSE: u16 = 0x0002;
pub const CMD_CLOSE_ACK: u16 = 0x0003;
pub const CMD_PAUSE: u16 = 0x0004;
pub const CMD_PAUSE_ACK: u16 = 0x0005;
pub const CMD_RESUME: u16 = 0x0006;
pub const CMD_RESUME_ACK: u16 = 0x0007;
pub const CMD_SET_VOLUME: u16 = 0x000C;
pub const CMD_SET_VOLUME_ACK: u16 = 0x000D;
pub const CMD_GET_VOLUME: u16 = 0x000E;
pub const CMD_GET_VOLUME_ACK: u16 = 0x000F;
pub const CMD_SET_MEDIA_INFO: u16 = 0x0012;
pub const CMD_SET_MEDIA_INFO_ACK: u16 = 0x0013;
pub const CMD_GET_MEDIA_INFO: u16 = 0x0014;
pub const CMD_HEARTBEAT: u16 = 0x001A;
pub const CMD_HEARTBEAT_ACK: u16 = 0x001B;
pub const CMD_GET_STATE: u16 = 0x001C;
pub const CMD_GET_STATE_ACK: u16 = 0x001D;
pub const CMD_GET_DEVICE_INFO: u16 = 0x001E;
pub const CMD_GET_DEVICE_INFO_ACK: u16 = 0x001F;
pub const CMD_NOTIFY: u16 = 0x0022;
pub const CMD_DEVICE_ID: u16 = 0x0028;
pub const CMD_AUTH_ACK: u16 = 0x0029;
pub const CMD_GET_MIRROR_MODE: u16 = 0x0034;
pub const CMD_GET_MIRROR_MODE_ACK: u16 = 0x0035;
pub const CMD_GET_VERSION: u16 = 0x0036;
pub const CMD_GET_VERSION_ACK: u16 = 0x0037;
pub const CMD_SET_PLAY_SOURCE: u16 = 0x0040;
pub const CMD_SET_PLAY_SOURCE_ACK: u16 = 0x0041;
pub const CMD_SET_POSITION: u16 = 0x0056;
pub const CMD_SET_POSITION_ACK: u16 = 0x0057;
pub const CMD_SET_DEVICE_INFO: u16 = 0x0058;
pub const CMD_SET_DEVICE_INFO_ACK: u16 = 0x0059;
pub const CMD_SET_MEDIA_STATE: u16 = 0x005E;
pub const CMD_SET_MEDIA_STATE_ACK: u16 = 0x005F;
pub const CMD_SET_MIRROR_KEY: u16 = 0x006C;
pub const CMD_SET_MIRROR_KEY_ACK: u16 = 0x006D;
pub const CMD_PLAYER_SET_STATE: u16 = 0x0414;
pub const CMD_PLAYER_SET_STATE_ACK: u16 = 0x0415;
pub const CMD_PLAYER_GET_STATE: u16 = 0x0416;
pub const CMD_PLAYER_GET_STATE_ACK: u16 = 0x0417;
pub const CMD_PLAYER_SET_MEDIA_INFO: u16 = 0x0418;
pub const CMD_PLAYER_SET_MEDIA_INFO_ACK: u16 = 0x0419;

pub const CMD_SAFETY_INFO: u16 = 0x1400;
pub const CMD_SAFETY_INFO_ACK: u16 = 0x1401;
pub const CMD_SAFETY_AUTH: u16 = 0x1402;
pub const CMD_SAFETY_AUTH_ACK: u16 = 0x1403;

pub const MOBILE_AUDIO_MODE: u32 = 1;
pub const SPEAKER_AUDIO_MODE: u32 = 2;
pub const STATE_IDLE: u8 = 0;
pub const STATE_PLAYING: u8 = 2;
pub const STATE_PAUSED: u8 = 3;

// Key-value TLV value type tags.
pub const KV_BOOL: u8 = 0x00;
pub const KV_U8: u8 = 0x03;
pub const KV_STR_U16: u8 = 0x04;
pub const KV_U32: u8 = 0x07;
pub const KV_U64: u8 = 0x09;
pub const KV_ALT_STR_U16: u8 = 0x0C;
pub const KV_STR_U32: u8 = 0x14;
pub const KV_NESTED_U32: u8 = 0x16;

/// Wire frame for the audio handoff TCP control channel:
/// `'$' | cmd(u16 BE) | seq(u16 BE) | payload_len(u32 BE) | payload`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlFrame {
    pub command: u16,
    pub sequence: u16,
    pub payload: Vec<u8>,
}

impl ControlFrame {
    pub fn new(command: u16, sequence: u16, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            command,
            sequence,
            payload: payload.into(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        encode_frame(self.command, self.sequence, &self.payload)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() >= FRAME_HEADER_LEN,
            "control frame shorter than 9-byte header"
        );
        ensure!(bytes[0] == FRAME_MARKER, "invalid control frame marker");
        let command = u16::from_be_bytes([bytes[1], bytes[2]]);
        let sequence = u16::from_be_bytes([bytes[3], bytes[4]]);
        let len = u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]) as usize;
        ensure!(
            len <= MAX_FRAME_PAYLOAD_LEN,
            "control frame payload exceeds limit: {len}"
        );
        ensure!(
            bytes.len() == FRAME_HEADER_LEN + len,
            "control frame length mismatch: header={len}, actual={}",
            bytes.len() - FRAME_HEADER_LEN
        );
        Ok(Self {
            command,
            sequence,
            payload: bytes[FRAME_HEADER_LEN..].to_vec(),
        })
    }

    /// Inspect a 9-byte frame header and return `(command, sequence, payload_len)`.
    pub fn decode_header(header: &[u8; FRAME_HEADER_LEN]) -> Result<(u16, u16, usize)> {
        ensure!(header[0] == FRAME_MARKER, "invalid control frame marker");
        let command = u16::from_be_bytes([header[1], header[2]]);
        let sequence = u16::from_be_bytes([header[3], header[4]]);
        let len = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as usize;
        ensure!(
            len <= MAX_FRAME_PAYLOAD_LEN,
            "control frame payload exceeds limit: {len}"
        );
        Ok((command, sequence, len))
    }
}

pub fn encode_frame(command: u16, sequence: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.put_u8(FRAME_MARKER);
    frame.put_u16(command);
    frame.put_u16(sequence);
    frame.put_u32(payload.len() as u32);
    frame.put_slice(payload);
    frame
}

/// Decoded value from a `[key_len(u8)][key][type(u8)][value]` TLV stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KvValue<'a> {
    Bool(bool),
    U8(u8),
    U32(u32),
    U64(u64),
    Str(&'a str),
    Bytes(&'a [u8]),
    Nested(&'a [u8]),
}

/// Parse sequential key-value TLV records until end-of-buffer or unrecognized tag.
pub fn decode_kv_fields(mut data: &[u8]) -> Vec<(&str, KvValue<'_>)> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let key_len = data[0] as usize;
        if data.len() < 1 + key_len + 1 {
            break;
        }
        let Ok(key) = std::str::from_utf8(&data[1..1 + key_len]) else {
            break;
        };
        let kind = data[1 + key_len];
        let rest = &data[2 + key_len..];
        let (val, consumed) = match kind {
            KV_BOOL if !rest.is_empty() => (KvValue::Bool(rest[0] != 0), 1),
            KV_U8 if !rest.is_empty() => (KvValue::U8(rest[0]), 1),
            KV_U32 if rest.len() >= 4 => (
                KvValue::U32(u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]])),
                4,
            ),
            KV_U64 if rest.len() >= 8 => (
                KvValue::U64(u64::from_be_bytes([
                    rest[0], rest[1], rest[2], rest[3], rest[4], rest[5], rest[6], rest[7],
                ])),
                8,
            ),
            KV_STR_U16 | KV_ALT_STR_U16 if rest.len() >= 2 => {
                let len = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                if rest.len() < 2 + len {
                    break;
                }
                let slice = &rest[2..2 + len];
                let val = std::str::from_utf8(slice)
                    .map(KvValue::Str)
                    .unwrap_or(KvValue::Bytes(slice));
                (val, 2 + len)
            }
            KV_STR_U32 if rest.len() >= 4 => {
                let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
                if rest.len() < 4 + len {
                    break;
                }
                let slice = &rest[4..4 + len];
                let val = std::str::from_utf8(slice)
                    .map(KvValue::Str)
                    .unwrap_or(KvValue::Bytes(slice));
                (val, 4 + len)
            }
            KV_NESTED_U32 if rest.len() >= 4 => {
                let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
                if rest.len() < 4 + len {
                    break;
                }
                (KvValue::Nested(&rest[4..4 + len]), 4 + len)
            }
            _ => break,
        };
        out.push((key, val));
        data = &rest[consumed..];
    }
    out
}

pub fn encode_kv_u8(key: &str, value: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + key.len() + 1);
    out.put_u8(key.len() as u8);
    out.put_slice(key.as_bytes());
    out.put_u8(KV_U8);
    out.put_u8(value);
    out
}

pub fn encode_kv_u32(key: &str, value: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + key.len() + 4);
    out.put_u8(key.len() as u8);
    out.put_slice(key.as_bytes());
    out.put_u8(KV_U32);
    out.put_u32(value);
    out
}

pub fn encode_kv_u64(key: &str, value: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + key.len() + 8);
    out.put_u8(key.len() as u8);
    out.put_slice(key.as_bytes());
    out.put_u8(KV_U64);
    out.put_u64(value);
    out
}

/// Successful scalar query replies carry one status byte and a big-endian value.
pub fn scalar_ack(value: u32) -> [u8; 5] {
    let mut body = [0; 5];
    body[1..].copy_from_slice(&value.to_be_bytes());
    body
}

/// Nested empty `mediaInfoEx` NOTIFY payload (29 bytes).
pub const EMPTY_MEDIA_INFO_EX_NOTIFY: [u8; 29] = [
    0x0B,
    b'm',
    b'e',
    b'd',
    b'i',
    b'a',
    b'I',
    b'n',
    b'f',
    b'o',
    b'E',
    b'x',
    KV_NESTED_U32,
    0x00,
    0x00,
    0x00,
    0x0C,
    0x06,
    b'm',
    b'T',
    b'i',
    b't',
    b'l',
    b'e',
    KV_STR_U32,
    0x00,
    0x00,
    0x00,
    0x00,
];

/// Encode the `0x001F` GetDeviceInfoAck TLV body.
pub fn encode_device_info_ack(device_id: &str, model: &str, rom_version: &str) -> Vec<u8> {
    let fields: [(&str, &str); 13] = [
        ("alonePlayCapacity", "0"),
        ("canAlonePlayCtrl", "0"),
        ("canHeadsetCtrl", "0"),
        ("canRevCtrl", "1"),
        ("channel", "0"),
        ("deviceId", device_id),
        ("deviceType", "3"),
        ("model", model),
        ("needAblum", "1"),
        ("needLrc", "0"),
        ("needPos", "1"),
        ("romVersion", rom_version),
        ("support", "audio"),
    ];
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&[0x00, 0x01, 0x55]);
    for (k, v) in fields {
        out.put_u8(k.len() as u8);
        out.put_slice(k.as_bytes());
        out.put_u8(KV_ALT_STR_U16);
        out.put_u16(v.len() as u16);
        out.put_slice(v.as_bytes());
    }
    out
}

/// Encode `first-audiopcm` NOTIFY payload reporting initial audio buffer duration in microseconds.
pub fn encode_first_audio_pcm_notify(buffer_us: u32) -> Vec<u8> {
    encode_kv_u32("first-audiopcm", buffer_us)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaybackAction {
    Pause,
    Resume,
    Previous,
    Next,
    Volume(u32),
    /// Raw position in the source's wire units.
    Seek(u64),
}

impl PlaybackAction {
    /// Encode the NOTIFY body. The active connection owns sequencing and encryption.
    pub fn notification_payload(self) -> Vec<u8> {
        let key = match self {
            Self::Pause => "key-pause",
            Self::Resume => "key-resume",
            Self::Previous => "key-prev",
            Self::Next => "key-next",
            Self::Seek(position) => return encode_kv_u64("key-seek", position),
            Self::Volume(percent) => return encode_kv_u32("volume", percent.min(100)),
        };
        let mut payload = Vec::with_capacity(key.len() + 3);
        payload.put_u8(key.len() as u8);
        payload.put_slice(key.as_bytes());
        payload.put_u8(KV_BOOL);
        payload.put_u8(1);
        payload
    }

    pub fn encode_notification(self, sequence: u16) -> Vec<u8> {
        encode_frame(CMD_NOTIFY, sequence, &self.notification_payload())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PlaybackAction::*;

    #[test]
    fn transport_controls_send_boolean_notifications() {
        for (action, expected) in [
            (
                Pause,
                b"$\0\x22\x12\x34\0\0\0\x0c\x09key-pause\0\x01".as_slice(),
            ),
            (Resume, b"$\0\x22\x12\x34\0\0\0\x0d\x0akey-resume\0\x01"),
            (Previous, b"$\0\x22\x12\x34\0\0\0\x0b\x08key-prev\0\x01"),
            (Next, b"$\0\x22\x12\x34\0\0\0\x0b\x08key-next\0\x01"),
        ] {
            assert_eq!(action.encode_notification(0x1234), expected);
        }
    }

    #[test]
    fn seek_keeps_all_eight_position_bytes_in_network_order() {
        assert_eq!(
            Seek(0x0102_0304_0506_0708).encode_notification(7),
            b"$\0\x22\0\x07\0\0\0\x12\x08key-seek\x09\x01\x02\x03\x04\x05\x06\x07\x08"
        );
    }

    #[test]
    fn receiver_volume_uses_the_route_volume_notification() {
        assert_eq!(
            Volume(130).notification_payload(),
            b"\x06volume\x07\0\0\0\x64"
        );
        assert_eq!(Volume(0).notification_payload(), b"\x06volume\x07\0\0\0\0");
    }

    #[test]
    fn control_frame_roundtrips_and_rejects_bad_headers() {
        let frame = ControlFrame::new(CMD_GET_VERSION, 9, b"3.2.6051414\0".as_slice());
        let wire = frame.encode();
        assert_eq!(ControlFrame::decode(&wire).unwrap(), frame);
        assert!(ControlFrame::decode(b"short").is_err());
        let mut bad_marker = wire.clone();
        bad_marker[0] = b'!';
        assert!(ControlFrame::decode(&bad_marker).is_err());
        let mut truncated = wire;
        truncated.pop();
        assert!(ControlFrame::decode(&truncated).is_err());
    }

    #[test]
    fn kv_codecs_roundtrip_notify_and_device_info() {
        let mode = encode_kv_u8("mode", 2);
        assert_eq!(mode, b"\x04mode\x03\x02");
        assert_eq!(decode_kv_fields(&mode), vec![("mode", KvValue::U8(2))]);

        let vol = encode_kv_u32("volume", 65);
        assert_eq!(decode_kv_fields(&vol), vec![("volume", KvValue::U32(65))]);

        let media = decode_kv_fields(&EMPTY_MEDIA_INFO_EX_NOTIFY);
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].0, "mediaInfoEx");
        let KvValue::Nested(inner) = media[0].1 else {
            panic!("expected nested mediaInfoEx");
        };
        assert_eq!(decode_kv_fields(inner), vec![("mTitle", KvValue::Str(""))]);

        let dev = encode_device_info_ack("01234567890123", "HyperClix", "2.1.6082018");
        assert_eq!(&dev[..3], &[0x00, 0x01, 0x55]);
        let fields = decode_kv_fields(&dev[3..]);
        assert!(fields.contains(&("deviceId", KvValue::Str("01234567890123"))));
        assert!(fields.contains(&("deviceType", KvValue::Str("3"))));
        assert!(fields.contains(&("canRevCtrl", KvValue::Str("1"))));
        assert!(fields.contains(&("support", KvValue::Str("audio"))));
    }
}
