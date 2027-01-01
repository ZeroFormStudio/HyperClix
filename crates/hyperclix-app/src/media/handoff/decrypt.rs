//! Streaming TS-level PID 4352 PES decryptor (AES-128-CBC over first 256 bytes of each PES).
use crate::media::wfd::stream::{TS_PACKET_LEN, TS_SYNC, feed_ts_packets, parse_ts_packet};
use aes::{
    Aes128,
    cipher::{BlockModeDecrypt, KeyIvInit},
};
use cbc::Decryptor;
use hyperclix_proto::messages::audio_handoff::{AUDIO_TS_PID, PES_ENCRYPTED_PREFIX_BYTES};
use zeroize::Zeroizing;

const AES_BLOCK_LEN: usize = 16;
const AUDIO_PES_STREAM_ID: u8 = 0xC0;

struct PendingSlice {
    packet: [u8; TS_PACKET_LEN],
    start: usize,
    end: usize,
}

enum PesPhase {
    Idle,
    CollectingHeader {
        buf: Vec<u8>,
        expected_len: Option<usize>,
    },
    Decrypting {
        iv: [u8; AES_BLOCK_LEN],
        remaining: usize,
        held: Vec<PendingSlice>,
        held_bytes: usize,
    },
    Passthrough,
}

/// Decrypts audio PES packets on PID 4352 (`0x1100`) in-place inside 188-byte MPEG-TS packets
/// so PAT/PMT and timestamps remain intact for FFmpeg demuxing.
pub(crate) struct AudioTsDecryptor {
    key: Option<Zeroizing<[u8; 16]>>,
    ts_pending: Vec<u8>,
    phase: PesPhase,
}

impl AudioTsDecryptor {
    pub(crate) fn new(key: Option<Zeroizing<[u8; 16]>>) -> Self {
        Self {
            key,
            ts_pending: Vec::new(),
            phase: PesPhase::Idle,
        }
    }

    pub(crate) fn set_key(&mut self, key: Zeroizing<[u8; 16]>) {
        self.key = Some(key);
        self.ts_pending.clear();
        self.phase = PesPhase::Idle;
    }

    /// Feed raw RTP payload bytes containing MPEG-TS packets and return decrypted MPEG-TS bytes.
    pub(crate) fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        if self.key.is_none() {
            return data.to_vec();
        }
        let mut out = Vec::with_capacity(data.len() + TS_PACKET_LEN);
        let mut pending = std::mem::take(&mut self.ts_pending);
        feed_ts_packets(&mut pending, data, |pkt| {
            self.process_packet(pkt, &mut out);
        });
        self.ts_pending = pending;
        out
    }

    fn flush_held(&mut self, out: &mut Vec<u8>) {
        if let PesPhase::Decrypting { held, .. } = &mut self.phase {
            for slice in held.drain(..) {
                out.extend_from_slice(&slice.packet);
            }
        }
    }

    fn process_packet(&mut self, raw: &[u8; TS_PACKET_LEN], out: &mut Vec<u8>) {
        let Ok(Some(ts)) = parse_ts_packet(raw) else {
            if raw[0] == TS_SYNC {
                out.extend_from_slice(raw);
            }
            return;
        };
        if ts.pid != AUDIO_TS_PID {
            out.extend_from_slice(raw);
            return;
        }

        let payload_offset = TS_PACKET_LEN - ts.payload.len();
        let mut pkt = *raw;

        if ts.pusi {
            // Any trailing <16-byte tail from the previous PES is unencrypted.
            self.flush_held(out);
            self.phase = PesPhase::CollectingHeader {
                buf: Vec::with_capacity(64),
                expected_len: None,
            };
        }

        let mut cursor = payload_offset;
        if let PesPhase::CollectingHeader { buf, expected_len } = &mut self.phase {
            while cursor < TS_PACKET_LEN {
                buf.push(pkt[cursor]);
                cursor += 1;
                if expected_len.is_none() && buf.len() >= 9 {
                    if buf[..3] != [0, 0, 1] || (buf[3] & 0xE0) != AUDIO_PES_STREAM_ID {
                        self.phase = PesPhase::Passthrough;
                        break;
                    }
                    *expected_len = Some(9 + buf[8] as usize);
                }
                if let Some(target) = *expected_len
                    && buf.len() >= target
                {
                    if let Some(iv) = extract_pes_private_iv(&buf[..target]) {
                        self.phase = PesPhase::Decrypting {
                            iv,
                            remaining: PES_ENCRYPTED_PREFIX_BYTES,
                            held: Vec::new(),
                            held_bytes: 0,
                        };
                    } else {
                        self.phase = PesPhase::Passthrough;
                    }
                    break;
                }
            }
            if matches!(self.phase, PesPhase::CollectingHeader { .. }) {
                out.extend_from_slice(&pkt);
                return;
            }
        }

        if cursor >= TS_PACKET_LEN {
            out.extend_from_slice(&pkt);
            return;
        }

        let Some(key) = self.key.as_deref() else {
            out.extend_from_slice(&pkt);
            return;
        };
        if let PesPhase::Decrypting {
            iv,
            remaining,
            held,
            held_bytes,
        } = &mut self.phase
        {
            // First finish any 16-byte block straddling previous TS packet(s).
            if *held_bytes > 0 && *remaining >= AES_BLOCK_LEN {
                let need = AES_BLOCK_LEN - *held_bytes;
                let avail = TS_PACKET_LEN - cursor;
                if avail < need {
                    held.push(PendingSlice {
                        packet: pkt,
                        start: cursor,
                        end: TS_PACKET_LEN,
                    });
                    *held_bytes += avail;
                    return;
                }
                let mut block_bytes = [0u8; AES_BLOCK_LEN];
                let mut pos = 0;
                for s in held.iter() {
                    let n = s.end - s.start;
                    block_bytes[pos..pos + n].copy_from_slice(&s.packet[s.start..s.end]);
                    pos += n;
                }
                block_bytes[pos..AES_BLOCK_LEN].copy_from_slice(&pkt[cursor..cursor + need]);
                let next_iv = block_bytes;
                let mut block = aes::Block::from(block_bytes);
                let mut dec = Decryptor::<Aes128>::new(key.into(), (&*iv).into());
                dec.decrypt_block_inout((&mut block).into());
                *iv = next_iv;

                pos = 0;
                for mut s in held.drain(..) {
                    let n = s.end - s.start;
                    s.packet[s.start..s.end].copy_from_slice(&block[pos..pos + n]);
                    pos += n;
                    out.extend_from_slice(&s.packet);
                }
                pkt[cursor..cursor + need].copy_from_slice(&block[pos..AES_BLOCK_LEN]);
                cursor += need;
                *held_bytes = 0;
                *remaining = remaining.saturating_sub(AES_BLOCK_LEN);
            }

            // Decrypt full 16-byte blocks in the current TS packet up to the 256-byte prefix cap.
            let enc_avail = (TS_PACKET_LEN - cursor).min(*remaining);
            let full_bytes = enc_avail & !(AES_BLOCK_LEN - 1);
            if full_bytes > 0 {
                let mut dec = Decryptor::<Aes128>::new(key.into(), (&*iv).into());
                let slice = &mut pkt[cursor..cursor + full_bytes];
                let next_iv: [u8; AES_BLOCK_LEN] = slice[full_bytes - AES_BLOCK_LEN..full_bytes]
                    .try_into()
                    .unwrap();
                for chunk in slice.as_chunks_mut::<AES_BLOCK_LEN>().0 {
                    let mut block = aes::Block::from(*chunk);
                    dec.decrypt_block_inout((&mut block).into());
                    chunk.copy_from_slice(&block);
                }
                *iv = next_iv;
                cursor += full_bytes;
                *remaining = remaining.saturating_sub(full_bytes);
            }

            // If a partial block (<16 bytes) remains at the end of this TS packet within the
            // 256-byte encrypted prefix, hold the packet until the next TS packet completes it.
            if *remaining >= AES_BLOCK_LEN && cursor < TS_PACKET_LEN {
                *held_bytes = TS_PACKET_LEN - cursor;
                held.push(PendingSlice {
                    packet: pkt,
                    start: cursor,
                    end: TS_PACKET_LEN,
                });
                return;
            }
            if *remaining < AES_BLOCK_LEN {
                self.phase = PesPhase::Passthrough;
            }
        }

        out.extend_from_slice(&pkt);
    }
}

/// Extract the 16-byte AES-CBC IV from PES extension private data when present.
fn extract_pes_private_iv(pes_header: &[u8]) -> Option<[u8; AES_BLOCK_LEN]> {
    if pes_header.len() < 9 {
        return None;
    }
    let flags = pes_header[7];
    if flags & 0x01 == 0 {
        return None;
    }
    let mut offset = 9 + match flags >> 6 {
        3 => 10,
        2 => 5,
        _ => 0,
    };
    for (bit, size) in [(5, 6), (4, 3), (3, 1), (2, 1), (1, 2)] {
        if flags & (1 << bit) != 0 {
            offset += size;
        }
    }
    if offset + 1 + AES_BLOCK_LEN > pes_header.len() || (pes_header[offset] & 0x80) == 0 {
        return None;
    }
    pes_header[offset + 1..offset + 1 + AES_BLOCK_LEN]
        .try_into()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockModeEncrypt;
    use cbc::Encryptor;

    fn encrypt_prefix(key: &[u8; 16], iv: &[u8; 16], plain: &[u8], cap: usize) -> Vec<u8> {
        let len = (plain.len() & !15).min(cap);
        let mut out = plain.to_vec();
        let mut enc = Encryptor::<Aes128>::new(key.into(), iv.into());
        for chunk in out[..len].as_chunks_mut::<16>().0 {
            let mut block = aes::Block::from(*chunk);
            enc.encrypt_block_inout((&mut block).into());
            chunk.copy_from_slice(&block);
        }
        out
    }

    fn packetize_audio_pes(iv: &[u8; 16], payload: &[u8]) -> Vec<u8> {
        // PES header: 9 bytes + 1 byte ext flags (0x80) + 16 bytes private IV = 26 bytes.
        let mut pes = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x01, 17, 0x80];
        pes.extend_from_slice(iv);
        pes.extend_from_slice(payload);

        let mut ts_stream = Vec::new();
        let mut cc = 0u8;
        let mut off = 0;
        while off < pes.len() {
            let pusi = off == 0;
            let rem = pes.len() - off;
            let mut pkt = [0xFFu8; TS_PACKET_LEN];
            pkt[0] = TS_SYNC;
            pkt[1] = if pusi { 0x40 } else { 0x00 } | ((AUDIO_TS_PID >> 8) as u8);
            pkt[2] = (AUDIO_TS_PID & 0xFF) as u8;
            if rem >= 184 {
                pkt[3] = 0x10 | (cc & 0x0F);
                pkt[4..188].copy_from_slice(&pes[off..off + 184]);
                off += 184;
            } else {
                let stuff = 184 - rem;
                pkt[3] = 0x30 | (cc & 0x0F);
                pkt[4] = (stuff - 1) as u8;
                if stuff > 1 {
                    pkt[5] = 0x00;
                }
                pkt[4 + stuff..188].copy_from_slice(&pes[off..]);
                off = pes.len();
            }
            cc = (cc + 1) & 0x0F;
            ts_stream.extend_from_slice(&pkt);
        }
        ts_stream
    }

    fn extract_pes_payload(ts_stream: &[u8]) -> Vec<u8> {
        let mut pes = Vec::new();
        for chunk in ts_stream.as_chunks::<TS_PACKET_LEN>().0 {
            if let Ok(Some(ts)) = parse_ts_packet(chunk)
                && ts.pid == AUDIO_TS_PID
            {
                pes.extend_from_slice(ts.payload);
            }
        }
        let hdr_end = 9 + pes[8] as usize;
        pes[hdr_end..].to_vec()
    }

    #[test]
    fn decrypts_256_byte_prefix_across_ts_packet_boundaries_and_preserves_tail() {
        let key = *b"0123456789abcdef";
        let iv = *b"fedcba9876543210";
        // 320 bytes > 256 bytes, spanning two TS packets with a straddling AES block.
        let plain: Vec<u8> = (0..320u32).map(|i| (i * 7 + 3) as u8).collect();
        let encrypted = encrypt_prefix(&key, &iv, &plain, PES_ENCRYPTED_PREFIX_BYTES);
        let ts = packetize_audio_pes(&iv, &encrypted);
        assert_eq!(ts.len(), TS_PACKET_LEN * 2);

        let mut dec = AudioTsDecryptor::new(Some(Zeroizing::new(key)));
        let mut out = Vec::new();
        out.extend_from_slice(&dec.feed(&ts[..TS_PACKET_LEN]));
        out.extend_from_slice(&dec.feed(&ts[TS_PACKET_LEN..]));
        assert_eq!(out.len(), ts.len());
        assert_eq!(extract_pes_payload(&out), plain);
    }

    #[test]
    fn flushes_short_unencrypted_pes_tail_when_next_pes_starts() {
        let key = *b"aaaabbbbccccdddd";
        let iv1 = *b"1111222233334444";
        let iv2 = *b"5555666677778888";
        let plain1: Vec<u8> = (0..37u8).collect(); // 2 full blocks (32B) + 5B clear tail
        let plain2: Vec<u8> = (0..48u8).map(|x| x ^ 0x5A).collect();

        let ts1 = packetize_audio_pes(&iv1, &encrypt_prefix(&key, &iv1, &plain1, 256));
        let ts2 = packetize_audio_pes(&iv2, &encrypt_prefix(&key, &iv2, &plain2, 256));

        let mut dec = AudioTsDecryptor::new(Some(Zeroizing::new(key)));
        let mut out = dec.feed(&ts1);
        out.extend_from_slice(&dec.feed(&ts2));
        assert_eq!(out.len(), ts1.len() + ts2.len());
        assert_eq!(extract_pes_payload(&out[..ts1.len()]), plain1);
        assert_eq!(extract_pes_payload(&out[ts1.len()..]), plain2);
    }
}
