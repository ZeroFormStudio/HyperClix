//! ATT protocol constants, Lyra GATT UUIDs, and bounded response parsers.

use crate::Result;
use anyhow::{bail, ensure};

pub(super) const CLIENT_RX_MTU: u16 = 517;
pub(super) const ATT_ERROR_RSP: u8 = 0x01;
pub(super) const ATT_EXCHANGE_MTU_REQ: u8 = 0x02;
pub(super) const ATT_EXCHANGE_MTU_RSP: u8 = 0x03;
pub(super) const ATT_FIND_INFO_REQ: u8 = 0x04;
pub(super) const ATT_FIND_INFO_RSP: u8 = 0x05;
pub(super) const ATT_READ_BY_TYPE_REQ: u8 = 0x08;
pub(super) const ATT_READ_BY_TYPE_RSP: u8 = 0x09;
pub(super) const ATT_READ_BY_GROUP_TYPE_REQ: u8 = 0x10;
pub(super) const ATT_READ_BY_GROUP_TYPE_RSP: u8 = 0x11;
pub(super) const ATT_WRITE_REQ: u8 = 0x12;
pub(super) const ATT_WRITE_RSP: u8 = 0x13;
pub(super) const ATT_HANDLE_VALUE_NTF: u8 = 0x1B;
pub(super) const ATT_HANDLE_VALUE_IND: u8 = 0x1D;
pub(super) const ATT_HANDLE_VALUE_CFM: u8 = 0x1E;
pub(super) const ATT_WRITE_CMD: u8 = 0x52;

pub(super) const ATT_ERR_REQ_NOT_SUPPORTED: u8 = 0x06;
pub(super) const ATT_ERR_ATTRIBUTE_NOT_FOUND: u8 = 0x0A;

pub(super) const UUID_PRIMARY_SERVICE: u16 = 0x2800;
pub(super) const UUID_CHARACTERISTIC: u16 = 0x2803;
pub(super) const UUID_CCCD: u16 = 0x2902;
const UUID_LYRA_SERVICE_16: u16 = 0xFCC0;

const fn uuid128_le(hi: u64, lo: u64) -> [u8; 16] {
    let be = [
        (hi >> 56) as u8,
        (hi >> 48) as u8,
        (hi >> 40) as u8,
        (hi >> 32) as u8,
        (hi >> 24) as u8,
        (hi >> 16) as u8,
        (hi >> 8) as u8,
        hi as u8,
        (lo >> 56) as u8,
        (lo >> 48) as u8,
        (lo >> 40) as u8,
        (lo >> 32) as u8,
        (lo >> 24) as u8,
        (lo >> 16) as u8,
        (lo >> 8) as u8,
        lo as u8,
    ];
    [
        be[15], be[14], be[13], be[12], be[11], be[10], be[9], be[8], be[7], be[6], be[5], be[4],
        be[3], be[2], be[1], be[0],
    ]
}

// Lyra BLE GATT UUIDs in ATT little-endian wire byte order.
const LYRA_SERVICE_BASE_LE: [u8; 16] = uuid128_le(0x0000_fcc0_0000_1000, 0x8000_0080_5f9b_34fb);
const LYRA_SERVICE_ALT_LE: [u8; 16] = uuid128_le(0x0000_fcc0_36a2_11ea, 0x8467_484d_7e99_a198);
pub(super) const LYRA_WRITE_LE: [u8; 16] = uuid128_le(0x0000_0001_09da_4bed, 0x9652_f507_366f_cfc5);
pub(super) const LYRA_NOTIFY_LE: [u8; 16] =
    uuid128_le(0x0000_0002_09da_4bed, 0x9652_f507_366f_cfc5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum GattUuid {
    Uuid16(u16),
    Uuid128([u8; 16]),
}

impl GattUuid {
    pub(super) fn is_lyra_service(&self) -> bool {
        matches!(
            self,
            Self::Uuid16(UUID_LYRA_SERVICE_16)
                | Self::Uuid128(LYRA_SERVICE_BASE_LE | LYRA_SERVICE_ALT_LE)
        )
    }
}

pub(super) struct PrimaryService {
    pub(super) start: u16,
    pub(super) end: u16,
    pub(super) uuid: GattUuid,
}

pub(super) struct LyraHandles {
    pub(super) write_handle: u16,
    pub(super) write_props: u8,
    pub(super) notify_handle: u16,
    pub(super) cccd_handle: u16,
}

pub(super) type CharacteristicRow = (u16, u8, u16, GattUuid);

pub(super) fn parse_primary_services_rsp(
    rsp: &[u8],
    start: u16,
) -> Result<(Vec<PrimaryService>, Option<u16>)> {
    ensure!(rsp.len() >= 2, "truncated ATT Primary Service response");
    let entry_len = usize::from(rsp[1]);
    ensure!(
        entry_len == 6 || entry_len == 20,
        "unsupported ATT Primary Service entry length {entry_len}"
    );
    let mut batch = Vec::new();
    let mut last_end = 0u16;
    for chunk in rsp[2..].chunks_exact(entry_len) {
        let svc_start = u16::from_le_bytes([chunk[0], chunk[1]]);
        let svc_end = u16::from_le_bytes([chunk[2], chunk[3]]);
        ensure!(
            svc_start >= start && svc_end >= svc_start && svc_end > last_end,
            "phone returned invalid or non-advancing ATT Primary Service handle range 0x{svc_start:04x}..=0x{svc_end:04x}"
        );
        let uuid = if entry_len == 6 {
            GattUuid::Uuid16(u16::from_le_bytes([chunk[4], chunk[5]]))
        } else {
            GattUuid::Uuid128(chunk[4..20].try_into().unwrap())
        };
        last_end = svc_end;
        batch.push(PrimaryService {
            start: svc_start,
            end: svc_end,
            uuid,
        });
    }
    ensure!(!batch.is_empty(), "empty ATT Primary Service response");
    if last_end == 0xFFFF {
        return Ok((batch, None));
    }
    let next = last_end + 1;
    if next <= start {
        bail!(
            "ATT Primary Service handles did not advance (start=0x{start:04x}, end=0x{last_end:04x})"
        );
    }
    Ok((batch, Some(next)))
}

pub(super) fn parse_characteristics_rsp(
    rsp: &[u8],
    start: u16,
    end: u16,
) -> Result<(Vec<CharacteristicRow>, Option<u16>)> {
    ensure!(rsp.len() >= 2, "truncated ATT Characteristic response");
    let entry_len = usize::from(rsp[1]);
    ensure!(
        entry_len == 7 || entry_len == 21,
        "unsupported ATT Characteristic entry length {entry_len}"
    );
    let mut batch = Vec::new();
    let mut last_decl = 0u16;
    for chunk in rsp[2..].chunks_exact(entry_len) {
        let decl_handle = u16::from_le_bytes([chunk[0], chunk[1]]);
        ensure!(
            decl_handle >= start && decl_handle <= end && decl_handle > last_decl,
            "phone returned invalid or non-advancing ATT Characteristic handle 0x{decl_handle:04x}"
        );
        let props = chunk[2];
        let val_handle = u16::from_le_bytes([chunk[3], chunk[4]]);
        let uuid = if entry_len == 7 {
            GattUuid::Uuid16(u16::from_le_bytes([chunk[5], chunk[6]]))
        } else {
            GattUuid::Uuid128(chunk[5..21].try_into().unwrap())
        };
        last_decl = decl_handle;
        batch.push((decl_handle, props, val_handle, uuid));
    }
    ensure!(!batch.is_empty(), "empty ATT Characteristic response");
    if last_decl >= end || last_decl == 0xFFFF {
        return Ok((batch, None));
    }
    let next = last_decl + 1;
    if next <= start {
        bail!(
            "ATT Characteristic handles did not advance (start=0x{start:04x}, last=0x{last_decl:04x})"
        );
    }
    Ok((batch, Some(next)))
}

pub(super) fn parse_find_info_rsp(
    rsp: &[u8],
    start: u16,
    end: u16,
) -> Result<(Option<u16>, Option<u16>)> {
    ensure!(rsp.len() >= 2, "truncated ATT Find Info response");
    let format = rsp[1];
    let entry_len = match format {
        1 => 4,
        2 => 18,
        other => bail!("unsupported ATT Find Info format {other}"),
    };
    let mut count = 0usize;
    let mut last_handle = 0u16;
    for chunk in rsp[2..].chunks_exact(entry_len) {
        let handle = u16::from_le_bytes([chunk[0], chunk[1]]);
        ensure!(
            handle >= start && handle <= end && handle > last_handle,
            "phone returned invalid or non-advancing ATT Descriptor handle 0x{handle:04x}"
        );
        last_handle = handle;
        count += 1;
        if format == 1 && u16::from_le_bytes([chunk[2], chunk[3]]) == UUID_CCCD {
            return Ok((Some(handle), None));
        }
    }
    ensure!(count > 0, "empty ATT Find Info response");
    if last_handle >= end || last_handle == 0xFFFF {
        return Ok((None, None));
    }
    let next = last_handle + 1;
    if next <= start {
        bail!(
            "ATT Find Info handles did not advance (start=0x{start:04x}, last=0x{last_handle:04x})"
        );
    }
    Ok((None, Some(next)))
}

#[cfg(test)]
mod tests {
    use super::{
        ATT_FIND_INFO_RSP, ATT_READ_BY_GROUP_TYPE_RSP, ATT_READ_BY_TYPE_RSP,
        parse_characteristics_rsp, parse_find_info_rsp, parse_primary_services_rsp,
    };

    #[test]
    fn rejects_non_advancing_and_inverted_att_handles() {
        let inverted = [
            ATT_READ_BY_GROUP_TYPE_RSP,
            6,
            0x10,
            0x00,
            0x05,
            0x00,
            0x00,
            0x18,
        ];
        assert!(parse_primary_services_rsp(&inverted, 0x0010).is_err());

        let backwards = [
            ATT_READ_BY_GROUP_TYPE_RSP,
            6,
            0x01,
            0x00,
            0x02,
            0x00,
            0x00,
            0x18,
        ];
        assert!(parse_primary_services_rsp(&backwards, 0x0010).is_err());

        let empty = [ATT_READ_BY_GROUP_TYPE_RSP, 6];
        assert!(parse_primary_services_rsp(&empty, 0x0001).is_err());

        let bad_char = [
            ATT_READ_BY_TYPE_RSP,
            7,
            0x05,
            0x00,
            0x08,
            0x06,
            0x00,
            0x00,
            0x2a,
        ];
        assert!(parse_characteristics_rsp(&bad_char, 0x0010, 0x0020).is_err());

        let bad_desc = [ATT_FIND_INFO_RSP, 1, 0x05, 0x00, 0x01, 0x29];
        assert!(parse_find_info_rsp(&bad_desc, 0x0010, 0x0020).is_err());

        let good_svc = [
            ATT_READ_BY_GROUP_TYPE_RSP,
            6,
            0x10,
            0x00,
            0x15,
            0x00,
            0xc0,
            0xfc,
        ];
        let (svcs, next) = parse_primary_services_rsp(&good_svc, 0x0010).unwrap();
        assert_eq!(svcs.len(), 1);
        assert_eq!(next, Some(0x0016));
    }
}
