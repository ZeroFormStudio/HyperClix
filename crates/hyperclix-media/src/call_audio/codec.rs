//! Pure framing and encryption codecs for WFD PCM-in-MPEG-TS call audio.
use crate::Result;
use anyhow::{Context, ensure};
use openssl::symm::{Cipher, decrypt, encrypt};

pub const CALL_SAMPLE_RATE: u32 = 16_000;
pub const CALL_CHANNELS: u32 = 1;
pub const CALL_BITS_PER_SAMPLE: u32 = 16;
pub const CALL_FRAME_BYTES: usize = 640; // 20 ms @ 16 kHz, 16-bit mono

const PCM_SYNC: u8 = 0xFF;
const PCM_FLAG_FORMAT: u8 = 0x01;
const PCM_FLAG_FRAME: u8 = 0x02;
const PCM_FLAG_EXTRA: u8 = 0x04;

const TS_SYNC: u8 = 0x47;
const TS_PACKET_LEN: usize = 188;
const PID_PAT: u16 = 0x0000;
const PID_PMT: u16 = 0x0100;
const PID_AUDIO: u16 = 0x1100;
const STREAM_TYPE_RAW_PCM: u8 = 0x83;
const PES_STREAM_ID_PRIVATE1: u8 = 0xBD;
const RTP_PT_MP2T: u8 = 33;

pub fn aes_ecb_encrypt(plain: &[u8], key: &[u8; 16]) -> Result<Vec<u8>> {
    encrypt(Cipher::aes_128_ecb(), key, None, plain).context("AES-128-ECB encrypt failed")
}

pub fn aes_ecb_decrypt(cipher: &[u8], key: &[u8; 16]) -> Result<Vec<u8>> {
    decrypt(Cipher::aes_128_ecb(), key, None, cipher).context("AES-128-ECB decrypt failed")
}

/// Encode a length-prefixed PCM elementary stream unit with optional format header.
pub fn encode_pcm_unit(
    payload: &[u8],
    pts_us: u64,
    include_format: bool,
    sample_rate: u32,
    channels: u8,
    bits_per_sample: u8,
) -> Vec<u8> {
    let flags = PCM_FLAG_FRAME | if include_format { PCM_FLAG_FORMAT } else { 0 };
    let header_len = 2 + if include_format { 14 } else { 0 } + 16;
    let mut out = Vec::with_capacity(header_len + payload.len());
    out.push(PCM_SYNC);
    out.push(flags);
    if include_format {
        let samples_per_frame = (CALL_FRAME_BYTES
            / ((channels as usize) * (bits_per_sample as usize / 8)).max(1))
            as u32;
        out.extend_from_slice(&14u32.to_be_bytes());
        out.push(channels);
        out.push(bits_per_sample);
        out.extend_from_slice(&sample_rate.to_be_bytes());
        out.extend_from_slice(&samples_per_frame.to_be_bytes());
    }
    out.extend_from_slice(&16u32.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&pts_us.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Decode one length-prefixed PCM elementary stream unit from a PES payload.
pub fn decode_pcm_unit(buf: &[u8]) -> Result<Option<(Vec<u8>, usize)>> {
    if buf.len() < 18 || buf[0] != PCM_SYNC {
        return Ok(None);
    }
    let flags = buf[1];
    let mut off = 2usize;
    if flags & PCM_FLAG_FORMAT != 0 {
        if buf.len() < off + 14 {
            return Ok(None);
        }
        let fmt_len = u32::from_be_bytes(buf[off..off + 4].try_into()?) as usize;
        ensure!(fmt_len >= 14, "invalid PCM format header length {fmt_len}");
        off += fmt_len;
    }
    ensure!(flags & PCM_FLAG_FRAME != 0, "PCM unit missing frame header");
    if buf.len() < off + 16 {
        return Ok(None);
    }
    let frame_len = u32::from_be_bytes(buf[off..off + 4].try_into()?) as usize;
    ensure!(
        frame_len >= 16,
        "invalid PCM frame header length {frame_len}"
    );
    let data_len = u32::from_be_bytes(buf[off + 4..off + 8].try_into()?) as usize;
    off += frame_len;
    if flags & PCM_FLAG_EXTRA != 0 {
        if buf.len() < off + 4 {
            return Ok(None);
        }
        let extra_len = u32::from_be_bytes(buf[off..off + 4].try_into()?) as usize;
        ensure!(
            extra_len >= 4,
            "invalid PCM extra header length {extra_len}"
        );
        off += extra_len;
    }
    if buf.len() < off + data_len {
        return Ok(None);
    }
    Ok(Some((buf[off..off + data_len].to_vec(), off + data_len)))
}

/// Minimal single-track MPEG-TS + RTP/MP2T muxer for `audio/raw` (`stream_type = 0x83`).
pub struct AudioTsMuxer {
    pat_cc: u8,
    pmt_cc: u8,
    audio_cc: u8,
    rtp_seq: u16,
    rtp_ssrc: u32,
    frames_sent: u64,
}

impl AudioTsMuxer {
    pub fn new(ssrc: u32) -> Self {
        Self {
            pat_cc: 0,
            pmt_cc: 0,
            audio_cc: 0,
            rtp_seq: 1,
            rtp_ssrc: ssrc,
            frames_sent: 0,
        }
    }

    /// Mux one encrypted PCM frame into one or more RTP packets (max 7 TS packets = 1316 B/packet).
    pub fn packetize(&mut self, encrypted_pcm: &[u8], pts_us: u64) -> Vec<Vec<u8>> {
        let include_format = self.frames_sent.is_multiple_of(50);
        self.frames_sent += 1;
        let unit = encode_pcm_unit(
            encrypted_pcm,
            pts_us,
            include_format,
            CALL_SAMPLE_RATE,
            CALL_CHANNELS as u8,
            CALL_BITS_PER_SAMPLE as u8,
        );
        let mut ts_packets = Vec::with_capacity(8);
        if include_format {
            ts_packets.push(build_pat(&mut self.pat_cc));
            ts_packets.push(build_pmt(&mut self.pmt_cc));
        }
        let pes = build_pes(&unit, pts_us);
        packetize_pes(PID_AUDIO, &mut self.audio_cc, &pes, &mut ts_packets);

        let rtp_ts = ((pts_us.saturating_mul(90)) / 1000) as u32;
        let chunk_count = ts_packets.len().div_ceil(7);
        let last_idx = chunk_count.saturating_sub(1);
        let mut rtp_packets = Vec::with_capacity(chunk_count);
        for (idx, chunk) in ts_packets.chunks(7).enumerate() {
            let mut pkt = Vec::with_capacity(12 + chunk.len() * TS_PACKET_LEN);
            // Set the RTP Marker bit (M=1) on the final packet of each audio frame
            // so the peer signals packet availability and flushes the PES unit immediately.
            let pt_byte = if idx == last_idx {
                0x80 | RTP_PT_MP2T
            } else {
                RTP_PT_MP2T
            };
            pkt.extend_from_slice(&[0x80, pt_byte]);
            pkt.extend_from_slice(&self.rtp_seq.to_be_bytes());
            pkt.extend_from_slice(&rtp_ts.to_be_bytes());
            pkt.extend_from_slice(&self.rtp_ssrc.to_be_bytes());
            self.rtp_seq = self.rtp_seq.wrapping_add(1);
            for ts in chunk {
                pkt.extend_from_slice(ts);
            }
            rtp_packets.push(pkt);
        }
        rtp_packets
    }
}

/// Minimal MPEG-TS demuxer extracting `audio/raw` (`stream_type = 0x83`, `stream_id = 0xBD`) frames.
pub struct AudioTsDemuxer {
    audio_pid: u16,
    pending_ts: Vec<u8>,
    pes_buf: Vec<u8>,
    es_buf: Vec<u8>,
}

impl Default for AudioTsDemuxer {
    fn default() -> Self {
        Self {
            audio_pid: PID_AUDIO,
            pending_ts: Vec::new(),
            pes_buf: Vec::new(),
            es_buf: Vec::new(),
        }
    }
}

impl AudioTsDemuxer {
    pub fn feed_rtp_payload(&mut self, payload: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if self.pending_ts.is_empty() && payload.len().is_multiple_of(TS_PACKET_LEN) {
            for ts in payload.as_chunks::<TS_PACKET_LEN>().0 {
                self.process_ts_packet(ts, &mut out);
            }
            return out;
        }
        self.pending_ts.extend_from_slice(payload);
        let aligned = (self.pending_ts.len() / TS_PACKET_LEN) * TS_PACKET_LEN;
        let mut idx = 0;
        while idx < aligned {
            let ts: [u8; TS_PACKET_LEN] = self.pending_ts[idx..idx + TS_PACKET_LEN]
                .try_into()
                .unwrap();
            self.process_ts_packet(&ts, &mut out);
            idx += TS_PACKET_LEN;
        }
        self.pending_ts.drain(..aligned);
        out
    }

    fn process_ts_packet(&mut self, ts: &[u8; TS_PACKET_LEN], out: &mut Vec<Vec<u8>>) {
        if ts[0] != TS_SYNC || ts[1] & 0x80 != 0 {
            return;
        }
        let pid = (((ts[1] & 0x1F) as u16) << 8) | ts[2] as u16;
        let pusi = ts[1] & 0x40 != 0;
        if ts[3] & 0x10 == 0 {
            return;
        }
        let off = if ts[3] & 0x20 != 0 {
            5 + ts[4] as usize
        } else {
            4
        };
        if off >= TS_PACKET_LEN {
            return;
        }
        let data = &ts[off..];
        if pid == PID_PMT && pusi {
            if let Some(found) = parse_pmt_audio_pid(data) {
                self.audio_pid = found;
            }
            return;
        }
        if pid != self.audio_pid {
            return;
        }
        if pusi {
            self.flush_pes(out);
        }
        if self.pes_buf.len() + data.len() <= 64 * 1024 {
            self.pes_buf.extend_from_slice(data);
        } else {
            self.pes_buf.clear();
        }
        // Also flush immediately if PES length is known and complete (low latency!)
        if let Some(expected) = complete_pes_len(&self.pes_buf)
            && self.pes_buf.len() >= expected
        {
            self.flush_pes(out);
        }
    }

    fn flush_pes(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.pes_buf.len() >= 9
            && self.pes_buf[..3] == [0, 0, 1]
            && (self.pes_buf[3] == PES_STREAM_ID_PRIVATE1
                || (0xC0..=0xDF).contains(&self.pes_buf[3]))
        {
            let hdr_end = 9 + self.pes_buf[8] as usize;
            let declared = u16::from_be_bytes([self.pes_buf[4], self.pes_buf[5]]) as usize;
            let end = if declared > 0 {
                (6 + declared).min(self.pes_buf.len())
            } else {
                self.pes_buf.len()
            };
            if hdr_end < end {
                self.es_buf.extend_from_slice(&self.pes_buf[hdr_end..end]);
                self.drain_es(out);
            }
        }
        self.pes_buf.clear();
    }

    fn drain_es(&mut self, out: &mut Vec<Vec<u8>>) {
        while !self.es_buf.is_empty() {
            if self.es_buf[0] != PCM_SYNC {
                if let Some(pos) = self.es_buf.iter().position(|&b| b == PCM_SYNC) {
                    self.es_buf.drain(..pos);
                } else {
                    self.es_buf.clear();
                }
                continue;
            }
            match decode_pcm_unit(&self.es_buf) {
                Ok(Some((frame, consumed))) => {
                    self.es_buf.drain(..consumed);
                    out.push(frame);
                }
                Ok(None) => break,
                Err(_) => {
                    self.es_buf.drain(..1);
                }
            }
        }
        if self.es_buf.len() > 64 * 1024 {
            self.es_buf.clear();
        }
    }
}

fn complete_pes_len(pes: &[u8]) -> Option<usize> {
    if pes.len() < 6 || pes[..3] != [0, 0, 1] {
        return None;
    }
    let size = u16::from_be_bytes([pes[4], pes[5]]) as usize;
    (size > 0).then_some(6 + size)
}

fn parse_pmt_audio_pid(section: &[u8]) -> Option<u16> {
    let ptr = *section.first()? as usize;
    let body = section.get(1 + ptr..)?;
    if body.len() < 12 || body[0] != 0x02 {
        return None;
    }
    let section_len = (((body[1] & 0x0F) as usize) << 8) | body[2] as usize;
    let info_len = (((body[10] & 0x0F) as usize) << 8) | body[11] as usize;
    let end = (3 + section_len).saturating_sub(4).min(body.len());
    let mut i = 12 + info_len;
    while i + 5 <= end {
        let stream_type = body[i];
        let pid = (((body[i + 1] & 0x1F) as u16) << 8) | body[i + 2] as u16;
        let es_info_len = (((body[i + 3] & 0x0F) as usize) << 8) | body[i + 4] as usize;
        if stream_type == STREAM_TYPE_RAW_PCM {
            return Some(pid);
        }
        i += 5 + es_info_len;
    }
    None
}

fn build_pes(payload: &[u8], pts_us: u64) -> Vec<u8> {
    let pts_90k = pts_us.saturating_mul(90) / 1000;
    let pes_len = (payload.len() + 8).min(u16::MAX as usize) as u16;
    let mut pes = Vec::with_capacity(14 + payload.len());
    pes.extend_from_slice(&[0x00, 0x00, 0x01, PES_STREAM_ID_PRIVATE1]);
    pes.extend_from_slice(&pes_len.to_be_bytes());
    pes.extend_from_slice(&[0x80, 0x80, 0x05]); // PTS present, 5 bytes
    pes.push(0x21 | (((pts_90k >> 29) & 0x0E) as u8));
    pes.push(((pts_90k >> 22) & 0xFF) as u8);
    pes.push(0x01 | (((pts_90k >> 14) & 0xFE) as u8));
    pes.push(((pts_90k >> 7) & 0xFF) as u8);
    pes.push(0x01 | (((pts_90k << 1) & 0xFE) as u8));
    pes.extend_from_slice(payload);
    pes
}

fn packetize_pes(pid: u16, cc: &mut u8, pes: &[u8], out: &mut Vec<[u8; TS_PACKET_LEN]>) {
    let mut offset = 0usize;
    let mut first = true;
    while offset < pes.len() {
        let mut pkt = [0xFFu8; TS_PACKET_LEN];
        let rem = pes.len() - offset;
        pkt[0] = TS_SYNC;
        pkt[1] = (if first { 0x40 } else { 0x00 }) | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        if rem >= 184 {
            pkt[3] = 0x10 | (*cc & 0x0F);
            pkt[4..].copy_from_slice(&pes[offset..offset + 184]);
            offset += 184;
        } else {
            let stuff = 184 - rem;
            pkt[3] = 0x30 | (*cc & 0x0F);
            pkt[4] = (stuff - 1) as u8;
            if stuff >= 2 {
                pkt[5] = 0x00;
            }
            pkt[4 + stuff..].copy_from_slice(&pes[offset..]);
            offset = pes.len();
        }
        *cc = (*cc + 1) & 0x0F;
        first = false;
        out.push(pkt);
    }
}

fn build_psi_packet(pid: u16, cc: &mut u8, section_no_crc: &[u8]) -> [u8; TS_PACKET_LEN] {
    let mut pkt = [0xFFu8; TS_PACKET_LEN];
    pkt[0] = TS_SYNC;
    pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
    pkt[2] = (pid & 0xFF) as u8;
    pkt[3] = 0x10 | (*cc & 0x0F);
    *cc = (*cc + 1) & 0x0F;
    pkt[4] = 0x00; // pointer field
    let end = 5 + section_no_crc.len();
    pkt[5..end].copy_from_slice(section_no_crc);
    let crc = crc32_mpeg2(section_no_crc);
    pkt[end..end + 4].copy_from_slice(&crc.to_be_bytes());
    pkt
}

fn build_pat(cc: &mut u8) -> [u8; TS_PACKET_LEN] {
    let section = [
        0x00, // table_id = PAT
        0xB0,
        0x0D, // section_length = 13
        0x00,
        0x01, // transport_stream_id = 1
        0xC1,
        0x00,
        0x00, // version=0, current=1, section=0/0
        0x00,
        0x01, // program_number = 1
        0xE0 | ((PID_PMT >> 8) as u8),
        (PID_PMT & 0xFF) as u8,
    ];
    build_psi_packet(PID_PAT, cc, &section)
}

fn build_pmt(cc: &mut u8) -> [u8; TS_PACKET_LEN] {
    let section = [
        0x02, // table_id = PMT
        0xB0,
        0x12, // section_length = 18
        0x00,
        0x01, // program_number = 1
        0xC1,
        0x00,
        0x00,
        0xE0 | ((PID_AUDIO >> 8) as u8),
        (PID_AUDIO & 0xFF) as u8, // PCR_PID
        0xF0,
        0x00, // program_info_length = 0
        STREAM_TYPE_RAW_PCM,
        0xE0 | ((PID_AUDIO >> 8) as u8),
        (PID_AUDIO & 0xFF) as u8,
        0xF0,
        0x00, // es_info_length = 0
    ];
    build_psi_packet(PID_PMT, cc, &section)
}

fn crc32_mpeg2(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= (byte as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_ecb_640_byte_pcm_round_trip() {
        let key = [0x42u8; 16];
        let pcm: Vec<u8> = (0..CALL_FRAME_BYTES).map(|i| (i & 0xFF) as u8).collect();
        let enc = aes_ecb_encrypt(&pcm, &key).unwrap();
        assert_eq!(enc.len(), 656);
        let dec = aes_ecb_decrypt(&enc, &key).unwrap();
        assert_eq!(dec, pcm);
    }

    #[test]
    fn mux_and_demux_round_trip() {
        let key = [0x11u8; 16];
        let mut muxer = AudioTsMuxer::new(0x1234_5678);
        let mut demuxer = AudioTsDemuxer::default();
        for idx in 0..4u64 {
            let pcm = vec![(idx as u8).wrapping_add(7); CALL_FRAME_BYTES];
            let enc = aes_ecb_encrypt(&pcm, &key).unwrap();
            let rtp_pkts = muxer.packetize(&enc, idx * 20_000);
            let mut decoded = Vec::new();
            let last_pkt = rtp_pkts.len() - 1;
            for (pkt_idx, pkt) in rtp_pkts.into_iter().enumerate() {
                assert!(pkt.len() > 12);
                let expected_pt = if pkt_idx == last_pkt {
                    0x80 | RTP_PT_MP2T
                } else {
                    RTP_PT_MP2T
                };
                assert_eq!(pkt[1], expected_pt);
                decoded.extend(demuxer.feed_rtp_payload(&pkt[12..]));
            }
            assert_eq!(decoded.len(), 1);
            assert_eq!(aes_ecb_decrypt(&decoded[0], &key).unwrap(), pcm);
        }
    }
}
