//! WFD private PCM elementary stream, shared by mirror audio and encrypted calls.
use anyhow::{Result, ensure};

pub(crate) const STREAM_TYPE_RAW_PCM: u8 = 0x83;
const SYNC: u8 = 0xff;
const FORMAT: u8 = 1;
const FRAME: u8 = 2;
const EXTRA: u8 = 4;
const MAX_UNIT: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PcmFormat {
    pub channels: u8,
    pub bits: u8,
    pub rate: u32,
}

pub(crate) fn encode_pcm_unit(
    payload: &[u8],
    pts_us: u64,
    format: Option<PcmFormat>,
    samples_per_frame: u32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + payload.len());
    out.push(SYNC);
    out.push(if format.is_some() {
        FORMAT | FRAME
    } else {
        FRAME
    });
    if let Some(fmt) = format {
        out.extend_from_slice(&14u32.to_be_bytes());
        out.push(fmt.channels);
        out.push(fmt.bits);
        out.extend_from_slice(&fmt.rate.to_be_bytes());
        out.extend_from_slice(&samples_per_frame.to_be_bytes());
    }
    out.extend_from_slice(&16u32.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&pts_us.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

struct Unit<'a> {
    format: Option<PcmFormat>,
    payload: &'a [u8],
    consumed: usize,
}

/// Header lengths include their own big-endian length field.
fn decode_pcm_unit(buf: &[u8]) -> Result<Option<Unit<'_>>> {
    let Some(&flags) = buf.get(1) else {
        return Ok(None);
    };
    ensure!(flags & FRAME != 0, "PCM unit missing frame header");
    let mut off = 2;
    let mut format = None;
    let mut data_len = 0;
    for (flag, minimum) in [(FORMAT, 14), (FRAME, 16), (EXTRA, 4)] {
        if flags & flag == 0 {
            continue;
        }
        let Some(len) = buf[off..].first_chunk::<4>() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(*len) as usize;
        ensure!(
            (minimum..=MAX_UNIT - off).contains(&len),
            "invalid PCM header length {len}"
        );
        let Some(header) = buf.get(off..off + len) else {
            return Ok(None);
        };
        if flag == FORMAT {
            format = Some(PcmFormat {
                channels: header[4],
                bits: header[5],
                rate: u32::from_be_bytes(header[6..10].try_into()?),
            });
        } else if flag == FRAME {
            data_len = u32::from_be_bytes(header[4..8].try_into()?) as usize;
        }
        off += len;
    }
    ensure!(data_len <= MAX_UNIT - off, "oversized PCM payload");
    let consumed = off + data_len;
    Ok(buf.get(off..consumed).map(|payload| Unit {
        format,
        payload,
        consumed,
    }))
}

#[derive(Default)]
pub(crate) struct PcmStream {
    pending: Vec<u8>,
    format: Option<PcmFormat>,
}

impl PcmStream {
    /// A packet may contain multiple units or only part of one. Borrow complete units in place.
    pub(crate) fn feed(&mut self, data: &[u8], mut on_frame: impl FnMut(Option<PcmFormat>, &[u8])) {
        let mut buf = if self.pending.is_empty() {
            data
        } else {
            self.pending.extend_from_slice(data);
            &self.pending
        };
        while let Some(pos) = buf.iter().position(|&b| b == SYNC) {
            buf = &buf[pos..];
            match decode_pcm_unit(buf) {
                Ok(Some(unit)) => {
                    self.format = unit.format.or(self.format);
                    on_frame(self.format, unit.payload);
                    buf = &buf[unit.consumed..];
                }
                Ok(None) => {
                    let remaining = buf.len();
                    if self.pending.is_empty() {
                        self.pending
                            .extend_from_slice(&data[data.len() - remaining..]);
                    } else {
                        self.pending.drain(..self.pending.len() - remaining);
                    }
                    return;
                }
                Err(_) => buf = &buf[1..],
            }
        }
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reassembles_partial_units_and_remembers_format() {
        let fmt = PcmFormat {
            channels: 2,
            bits: 16,
            rate: 48_000,
        };
        let mut data = vec![
            0xff, 7, 0, 0, 0, 14, 2, 16, 0, 0, 0xbb, 0x80, 0, 0, 0, 1, 0, 0, 0, 16, 0, 0, 0, 4, 0,
            0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 6, 7, 8, 0, 0x80, 0xff, 0x7f,
        ];
        data.extend(encode_pcm_unit(&[1, 2, 3, 4], 2, None, 1));
        for split in 0..=data.len() {
            let mut stream = PcmStream::default();
            let mut frames = Vec::new();
            for part in [&data[..split], &data[split..]] {
                stream.feed(part, |format, bytes| {
                    assert_eq!(format, Some(fmt));
                    frames.push(bytes.to_vec());
                });
            }
            assert_eq!(frames, [[0, 0x80, 0xff, 0x7f], [1, 2, 3, 4]]);
            assert!(stream.pending.is_empty());
        }
    }

    #[test]
    fn skips_invalid_lengths_without_buffering_unbounded_data() {
        let mut stream = PcmStream::default();
        let mut bad = encode_pcm_unit(&[], 0, None, 1);
        bad[6..10].copy_from_slice(&u32::MAX.to_be_bytes());
        bad.extend(encode_pcm_unit(&[1, 2], 0, None, 1));
        let mut audio = Vec::new();
        stream.feed(&bad, |_, bytes| audio.extend_from_slice(bytes));
        assert_eq!(audio, [1, 2]);
    }
}
