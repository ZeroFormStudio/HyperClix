//! MiExpress control messages and encrypted TCP streamlets.

use std::collections::BTreeMap;

use anyhow::{Context, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::{BufMut, BytesMut};
use openssl::symm::{Cipher, decrypt_aead, encrypt_aead};

use crate::Result;

const HANDSHAKE: u16 = 1;
const BYTES: u16 = 2;
const STREAM_SEND: u16 = 3;
const STREAM_RECEIVE_BEGIN: u16 = 4;
const STREAM_RECEIVE_END: u16 = 5;
const STREAMLET: u16 = 0x100;
const STRUCT: u16 = 0x100;
const ONE_OF: u16 = 0x101;
const ROOT: u16 = u16::MAX;

pub fn initial_link() -> String {
    let mut fields = Vec::new();
    put(&mut fields, 5, 0, &[]);
    put(&mut fields, 1, 1, &[0]);
    let mut link = STANDARD.encode(frame(1, &fields));
    // Include trailing NUL terminator in the Base64-encoded link descriptor.
    link.push('\0');
    link
}

pub fn handshake(port: u16, lanes: u8, key: &[u8; 16]) -> Vec<u8> {
    let mut fields = Vec::new();
    put_int(&mut fields, 0, 0);
    put_int(&mut fields, 1, 1);
    // Single-link mode: avoids spawning a secondary multi-link channel.
    put_int(&mut fields, 2, 0);
    put_int(&mut fields, 3, port.into());
    put(&mut fields, 5, 4, key);
    put(&mut fields, 1, 5, &[lanes]);
    put(&mut fields, 1, 6, &[0]);
    frame(HANDSHAKE, &fields)
}

pub fn bytes(serial: i32, data: &[u8]) -> Vec<u8> {
    let mut fields = Vec::new();
    put_int(&mut fields, 0, serial);
    put(&mut fields, 5, 1, data);
    put(&mut fields, 1, 2, &[0]);
    frame(BYTES, &fields)
}

pub fn stream_send(serial: i32, id: i32, length: i64, filename: &str, tag: &str) -> Vec<u8> {
    let mut fields = Vec::new();
    put_int(&mut fields, 0, serial);
    put_int(&mut fields, 1, id);
    put(&mut fields, 4, 2, &length.to_be_bytes());
    put(&mut fields, 5, 3, &[]);
    put(&mut fields, 5, 4, filename.as_bytes());
    put(&mut fields, 5, 5, tag.as_bytes());
    frame(STREAM_SEND, &fields)
}

pub fn stream_begin(serial: i32, id: i32, mode: i32) -> Vec<u8> {
    stream_reply(STREAM_RECEIVE_BEGIN, serial, id, mode)
}

pub fn stream_end(serial: i32, id: i32) -> Vec<u8> {
    stream_reply(STREAM_RECEIVE_END, serial, id, 1)
}

fn stream_reply(kind: u16, serial: i32, id: i32, status: i32) -> Vec<u8> {
    let mut fields = Vec::new();
    put_int(&mut fields, 0, serial);
    put_int(&mut fields, 1, id);
    put_int(&mut fields, 2, status);
    frame(kind, &fields)
}

fn streamlet(id: i32, offset: i64, length: i32) -> Vec<u8> {
    let mut fields = Vec::new();
    put(&mut fields, 5, 0, &[]);
    put_int(&mut fields, 1, id);
    put(&mut fields, 4, 2, &offset.to_be_bytes());
    put_int(&mut fields, 3, length);
    frame(STREAMLET, &fields)
}

pub enum Event<'a> {
    Handshake {
        port: u16,
        lanes: u8,
        key: [u8; 16],
    },
    Bytes {
        serial: i32,
        data: &'a [u8],
        finished: bool,
    },
    StreamSend {
        id: i32,
        length: i64,
        tag: &'a str,
    },
    StreamBegin {
        id: i32,
        mode: i32,
    },
    StreamEnd {
        id: i32,
        result: i32,
    },
    Streamlet {
        id: i32,
        offset: u64,
        size: usize,
    },
    Other(u16),
}

impl<'a> Event<'a> {
    pub fn decode(data: &'a [u8]) -> Result<Self> {
        let root = fields(data)?;
        let (root_type, payload) = *root.get(&ROOT).context("MiExpress missing root TLV")?;
        ensure!(
            root_type == ONE_OF && payload.len() >= 2,
            "invalid MiExpress root TLV"
        );
        let kind = u16::from_be_bytes(payload[..2].try_into()?);
        let groups = fields(&payload[2..])?;
        let (group_type, group) = *groups
            .get(&kind)
            .context("MiExpress missing message group")?;
        ensure!(group_type == STRUCT, "invalid MiExpress message group");
        let values = fields(group)?;
        let get = |tag| {
            values
                .get(&tag)
                .map(|(_, data)| *data)
                .with_context(|| format!("MiExpress message {kind} missing field {tag}"))
        };
        let int = |tag| -> Result<i32> {
            let data = get(tag)?;
            if let [byte] = data {
                return Ok(i8::from_be_bytes([*byte]).into());
            }
            Ok(i32::from_be_bytes(
                data.try_into()
                    .context("invalid MiExpress int field length")?,
            ))
        };
        let long = |tag| -> Result<i64> {
            Ok(i64::from_be_bytes(
                get(tag)?
                    .try_into()
                    .context("invalid MiExpress long field length")?,
            ))
        };
        Ok(match kind {
            HANDSHAKE => {
                let port = u16::try_from(int(3)?).context("invalid MiExpress TCP port")?;
                let lanes = u8::try_from(int(5)?).context("invalid MiExpress TCP lane count")?;
                ensure!(
                    port != 0 && (1..=32).contains(&lanes),
                    "invalid MiExpress TCP handshake parameters"
                );
                let key = get(4)?
                    .try_into()
                    .context("invalid MiExpress TCP key length")?;
                Self::Handshake { port, lanes, key }
            }
            BYTES => Self::Bytes {
                serial: int(0)?,
                data: get(1)?,
                finished: int(2)? == 0,
            },
            STREAM_SEND => Self::StreamSend {
                id: int(1)?,
                length: long(2)?,
                tag: std::str::from_utf8(get(5)?)?,
            },
            STREAM_RECEIVE_BEGIN => Self::StreamBegin {
                id: int(1)?,
                mode: int(2)?,
            },
            STREAM_RECEIVE_END => Self::StreamEnd {
                id: int(1)?,
                result: int(2)?,
            },
            STREAMLET => Self::Streamlet {
                id: int(1)?,
                offset: u64::try_from(long(2)?).context("invalid MiExpress file offset")?,
                size: usize::try_from(int(3)?).context("MiExpress file stream ended early")?,
            },
            _ => Self::Other(kind),
        })
    }
}

pub struct FileChunk {
    pub id: i32,
    pub offset: u64,
    pub data: Vec<u8>,
}

pub fn decode_tcp(key: &[u8; 16], body: &[u8]) -> Result<FileChunk> {
    ensure!(
        body.len() >= 30,
        "incomplete MiExpress encrypted TCP packet"
    );
    let mut plaintext = decrypt_aead(
        Cipher::aes_128_gcm(),
        key,
        Some(&body[..12]),
        &[],
        &body[28..],
        &body[12..28],
    )
    .context("MiExpress TCP packet authentication failed")?;
    let tail = plaintext.len() - 2;
    let metadata_size = u16::from_be_bytes(plaintext[tail..].try_into()?) as usize;
    let data_size = tail
        .checked_sub(metadata_size)
        .context("MiExpress chunk metadata exceeds packet length")?;
    let Event::Streamlet { id, offset, size } = Event::decode(&plaintext[data_size..tail])? else {
        bail!("MiExpress TCP packet missing chunk metadata");
    };
    ensure!(size == data_size, "MiExpress chunk size mismatch");
    plaintext.truncate(data_size);
    Ok(FileChunk {
        id,
        offset,
        data: plaintext,
    })
}

/// An empty payload marks EOF at the given stream offset.
pub fn tcp_packet(key: &[u8; 16], id: i32, offset: i64, data: &[u8]) -> Result<Vec<u8>> {
    let metadata = streamlet(id, offset, i32::try_from(data.len())?);
    let metadata_len = u16::try_from(metadata.len())?;
    let mut plaintext = BytesMut::with_capacity(data.len() + metadata.len() + 2);
    plaintext.put_slice(data);
    plaintext.put_slice(&metadata);
    plaintext.put_u16(metadata_len);
    let nonce = rand::random::<[u8; 12]>();
    let mut tag = [0; 16];
    let ciphertext = encrypt_aead(
        Cipher::aes_128_gcm(),
        key,
        Some(&nonce),
        &[],
        &plaintext,
        &mut tag,
    )?;
    let length = u32::try_from(nonce.len() + tag.len() + ciphertext.len())?;
    let mut packet = BytesMut::with_capacity(10 + length as usize);
    packet.put_bytes(0, 6);
    packet.put_u32(length);
    packet.put_slice(&nonce);
    packet.put_slice(&tag);
    packet.put_slice(&ciphertext);
    Ok(packet.to_vec())
}

fn frame(kind: u16, fields: &[u8]) -> Vec<u8> {
    let mut group = BytesMut::with_capacity(10 + fields.len());
    group.put_u16(kind);
    put_buf(&mut group, STRUCT, kind, fields);
    let mut out = BytesMut::with_capacity(8 + group.len());
    put_buf(&mut out, ONE_OF, ROOT, &group);
    out.to_vec()
}

fn put_int(out: &mut Vec<u8>, tag: u16, value: i32) {
    put(out, 3, tag, &value.to_be_bytes());
}

fn put(out: &mut Vec<u8>, kind: u16, tag: u16, value: &[u8]) {
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&tag.to_be_bytes());
    out.extend_from_slice(&(value.len() as u32).to_be_bytes());
    out.extend_from_slice(value);
}

fn put_buf(out: &mut BytesMut, kind: u16, tag: u16, value: &[u8]) {
    out.put_u16(kind);
    out.put_u16(tag);
    out.put_u32(value.len() as u32);
    out.put_slice(value);
}

fn fields(mut data: &[u8]) -> Result<BTreeMap<u16, (u16, &[u8])>> {
    let mut result = BTreeMap::new();
    while !data.is_empty() {
        let Some((header, tail)) = data.split_at_checked(8) else {
            bail!("incomplete MiExpress TLV header");
        };
        let kind = u16::from_be_bytes(header[..2].try_into()?);
        let tag = u16::from_be_bytes(header[2..4].try_into()?);
        let size = u32::from_be_bytes(header[4..8].try_into()?) as usize;
        let Some((value, next)) = tail.split_at_checked(size) else {
            bail!("incomplete MiExpress TLV body");
        };
        result.insert(tag, (kind, value));
        data = next;
    }
    Ok(result)
}
