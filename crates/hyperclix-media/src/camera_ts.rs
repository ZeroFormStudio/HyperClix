//! Phone camera TS/PES protection used by the WFD preview receiver.
use crate::Result;
use anyhow::Context;
use openssl::symm::{Cipher, Crypter, Mode};
use std::collections::HashMap;

pub(crate) const WFD_PROTECTION: &str = "4 1 0 1 1 1 0 0";

/// Native camera PES protection: private IV16, CBC full blocks, clear short tail.
fn decrypt_pes(pes: &[u8], key: &[u8; 16], encrypted_bytes: usize) -> Result<Vec<u8>> {
    anyhow::ensure!(
        pes.len() >= 9 && pes[..3] == [0, 0, 1] && (0xe0..=0xef).contains(&pes[3]),
        "Expected camera video PES"
    );
    let end = 9 + pes[8] as usize;
    anyhow::ensure!(pes.len() >= end, "Truncated PES header");
    let flags = pes[7];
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
    anyhow::ensure!(
        flags & 1 != 0 && offset + 17 <= end && pes[offset] & 0x80 != 0,
        "Camera PES has no private AES IV"
    );
    anyhow::ensure!(
        encrypted_bytes.is_multiple_of(16),
        "Camera encrypted data length is not block aligned"
    );
    let payload = &pes[end..];
    let mut length = payload.len() & !15;
    if encrypted_bytes > 0 {
        length = length.min(encrypted_bytes);
    }
    let mut decoder = Crypter::new(
        Cipher::aes_128_cbc(),
        Mode::Decrypt,
        key,
        Some(&pes[offset + 1..offset + 17]),
    )?;
    decoder.pad(false);
    let mut plain = vec![0; length + 16];
    let used = decoder.update(&payload[..length], &mut plain)?;
    let final_used = decoder.finalize(&mut plain[used..])?;
    plain.truncate(used + final_used);
    plain.extend_from_slice(&payload[length..]);
    Ok(plain)
}

/// Reassembles complete video PES from TS, dropping a damaged ciphertext PES.
pub(crate) struct PreviewTsDecoder {
    key: [u8; 16],
    encrypted_bytes: usize,
    pending: Vec<u8>,
    pes: HashMap<u16, Vec<u8>>,
    continuity: HashMap<u16, u8>,
    pub(crate) complete_pes: u64,
    pub(crate) continuity_gaps: u64,
    pub(crate) discarded_pes: u64,
}
impl PreviewTsDecoder {
    pub(crate) fn new(key: [u8; 16], encrypted_bytes: usize) -> Self {
        Self {
            key,
            encrypted_bytes,
            pending: Vec::new(),
            pes: HashMap::new(),
            continuity: HashMap::new(),
            complete_pes: 0,
            continuity_gaps: 0,
            discarded_pes: 0,
        }
    }
    fn finish_pid(&mut self, pid: u16) -> Result<Vec<u8>> {
        let mut data = self.pes.remove(&pid).context("Missing camera PES")?;
        anyhow::ensure!(data.len() >= 6, "Truncated camera PES header");
        let size = u16::from_be_bytes(data[4..6].try_into()?) as usize;
        if size != 0 {
            anyhow::ensure!(data.len() >= size + 6, "Truncated camera PES");
            data.truncate(size + 6);
        }
        self.complete_pes += 1;
        decrypt_pes(&data, &self.key, self.encrypted_bytes)
    }
    pub(crate) fn feed(&mut self, data: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut result = Vec::new();
        if self.pending.is_empty() && data.len().is_multiple_of(188) {
            for packet in data.as_chunks::<188>().0 {
                self.process_packet(packet, &mut result);
            }
            return Ok(result);
        }
        self.pending.extend_from_slice(data);
        let aligned = (self.pending.len() / 188) * 188;
        let mut idx = 0;
        while idx < aligned {
            let packet: [u8; 188] = self.pending[idx..idx + 188].try_into().unwrap();
            self.process_packet(&packet, &mut result);
            idx += 188;
        }
        self.pending.drain(..aligned);
        Ok(result)
    }

    fn process_packet(&mut self, packet: &[u8; 188], result: &mut Vec<Vec<u8>>) {
        const MAX_PES_BYTES: usize = 4 * 1024 * 1024;
        if packet[0] != 0x47 || packet[1] & 0x80 != 0 {
            tracing::warn!(
                "ignoring damaged camera TS packet (sync={:#04x}, tei={})",
                packet[0],
                packet[1] & 0x80 != 0
            );
            if packet[0] == 0x47 {
                let pid = (((packet[1] & 31) as u16) << 8) | packet[2] as u16;
                if self.pes.remove(&pid).is_some() {
                    self.discarded_pes += 1;
                }
                self.continuity.remove(&pid);
            } else {
                self.discarded_pes += self.pes.len() as u64;
                self.pes.clear();
                self.continuity.clear();
            }
            return;
        }
        let pid = (((packet[1] & 31) as u16) << 8) | packet[2] as u16;
        if packet[3] & 0x10 == 0 {
            return;
        }
        let offset = if packet[3] & 0x20 != 0 {
            5 + packet[4] as usize
        } else {
            4
        };
        if offset > 188 {
            tracing::warn!(
                "ignoring camera TS packet on pid {pid:#x} with invalid adaptation offset {offset}"
            );
            if self.pes.remove(&pid).is_some() {
                self.discarded_pes += 1;
            }
            self.continuity.remove(&pid);
            return;
        }
        let payload = &packet[offset..];
        let counter = packet[3] & 15;
        if let Some(previous) = self.continuity.get_mut(&pid) {
            if counter != (*previous + 1) & 15 {
                self.continuity_gaps += 1;
                if self.pes.remove(&pid).is_some() {
                    self.discarded_pes += 1;
                }
            }
            *previous = counter;
        }
        if packet[1] & 0x40 != 0 {
            if self.pes.contains_key(&pid) {
                match self.finish_pid(pid) {
                    Ok(plain) => result.push(plain),
                    Err(err) => {
                        self.discarded_pes += 1;
                        tracing::warn!("discarding damaged camera PES on pid {pid:#x}: {err:#}");
                    }
                }
            }
            if payload.len() >= 6
                && payload[..3] == [0, 0, 1]
                && (0xe0..=0xef).contains(&payload[3])
            {
                self.pes.insert(pid, Vec::new());
            } else {
                self.continuity.remove(&pid);
                return;
            }
        }
        if let Some(pes) = self.pes.get_mut(&pid) {
            self.continuity.insert(pid, counter);
            pes.extend_from_slice(payload);
            if pes.len() > MAX_PES_BYTES {
                tracing::warn!(
                    "discarding oversized camera PES on pid {pid:#x} ({} bytes)",
                    pes.len()
                );
                self.pes.remove(&pid);
                self.continuity.remove(&pid);
                self.discarded_pes += 1;
                return;
            }
            if pes.len() >= 6 {
                let size = u16::from_be_bytes([pes[4], pes[5]]) as usize;
                if size != 0 && pes.len() >= size + 6 {
                    match self.finish_pid(pid) {
                        Ok(plain) => result.push(plain),
                        Err(err) => {
                            self.discarded_pes += 1;
                            tracing::warn!(
                                "discarding damaged camera PES on pid {pid:#x}: {err:#}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_ts_and_pes_packets_are_discarded_without_failing_stream() {
        let mut dec = PreviewTsDecoder::new([0x11; 16], 0);

        // 1. Bad sync byte
        let bad_sync = [0u8; 188];
        assert!(dec.feed(&bad_sync).unwrap().is_empty());

        // 2. Transport Error Indicator (TEI) set
        let mut tei = [0u8; 188];
        tei[0] = 0x47;
        tei[1] = 0x81;
        assert!(dec.feed(&tei).unwrap().is_empty());

        // 3. Invalid adaptation field length (> 183)
        let mut bad_adapt = [0u8; 188];
        bad_adapt[0] = 0x47;
        bad_adapt[1] = 0x41;
        bad_adapt[2] = 0x00;
        bad_adapt[3] = 0x30; // adaptation + payload
        bad_adapt[4] = 200; // offset = 205 > 188
        assert!(dec.feed(&bad_adapt).unwrap().is_empty());

        // 4. Corrupt PES without AES IV (complete length = 4 -> triggers finish_pid -> Err -> discarded)
        let mut bad_pes = [0u8; 188];
        bad_pes[0] = 0x47;
        bad_pes[1] = 0x41; // PUSI + pid 0x100
        bad_pes[2] = 0x00;
        bad_pes[3] = 0x10; // payload only, cc=0
        bad_pes[4..14]
            .copy_from_slice(&[0x00, 0x00, 0x01, 0xe0, 0x00, 0x04, 0x80, 0x00, 0x00, 0xaa]);
        assert!(dec.feed(&bad_pes).unwrap().is_empty());
        assert_eq!(dec.discarded_pes, 1);
    }
}
