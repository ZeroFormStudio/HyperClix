//! Linux Bluetooth L2CAP ATT (`CID=4`) socket lifecycle and GATT discovery.

use super::att::{
    ATT_ERR_ATTRIBUTE_NOT_FOUND, ATT_ERR_REQ_NOT_SUPPORTED, ATT_ERROR_RSP, ATT_EXCHANGE_MTU_REQ,
    ATT_EXCHANGE_MTU_RSP, ATT_FIND_INFO_REQ, ATT_FIND_INFO_RSP, ATT_HANDLE_VALUE_CFM,
    ATT_HANDLE_VALUE_IND, ATT_READ_BY_GROUP_TYPE_REQ, ATT_READ_BY_GROUP_TYPE_RSP,
    ATT_READ_BY_TYPE_REQ, ATT_READ_BY_TYPE_RSP, ATT_WRITE_REQ, ATT_WRITE_RSP, CLIENT_RX_MTU,
    GattUuid, LYRA_NOTIFY_LE, LYRA_WRITE_LE, LyraHandles, PrimaryService, UUID_CHARACTERISTIC,
    UUID_PRIMARY_SERVICE, parse_characteristics_rsp, parse_find_info_rsp,
    parse_primary_services_rsp,
};
use crate::{Result, transport::ble::BleDevice};
use anyhow::{Context, bail, ensure};
use std::{
    fmt, io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    time::Duration,
};
use tokio::io::{Interest, unix::AsyncFd};

const AF_BLUETOOTH: libc::c_int = 31;
const BTPROTO_L2CAP: libc::c_int = 0;
const SOL_BLUETOOTH: libc::c_int = 274;
const BT_SECURITY: libc::c_int = 4;
const BT_SECURITY_LOW: u8 = 1;
const L2CAP_CID_ATT: u16 = 4;
const BDADDR_LE_PUBLIC: u8 = 0x01;
const BDADDR_LE_RANDOM: u8 = 0x02;

#[repr(C)]
struct SockAddrL2 {
    l2_family: libc::sa_family_t,
    l2_psm: u16,
    l2_bdaddr: [u8; 6],
    l2_cid: u16,
    l2_bdaddr_type: u8,
}

#[repr(C)]
struct BtSecurity {
    level: u8,
    key_size: u8,
}

#[derive(Debug)]
pub(crate) struct BleUnreachableError {
    address: String,
    address_type: String,
    source: io::Error,
}

impl BleUnreachableError {
    pub(super) fn timeout(address: &str, address_type: &str, message: &'static str) -> Self {
        Self {
            address: address.to_owned(),
            address_type: address_type.to_owned(),
            source: io::Error::new(io::ErrorKind::TimedOut, message),
        }
    }
}

impl fmt::Display for BleUnreachableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unpaired L2CAP ATT connection to phone {} ({}) failed: {}",
            self.address, self.address_type, self.source
        )
    }
}

impl std::error::Error for BleUnreachableError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Returns `true` when `error` originated from an unreachable/timed-out BLE L2CAP ATT
/// connect attempt (e.g. peer offline or random BLE MAC rotated), excluding local ATT
/// contention (`EADDRINUSE`/`EISCONN`) and post-connect GATT/auth/LAN/P2P failures.
pub fn is_ble_unreachable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<BleUnreachableError>())
}

fn is_unreachable_io_error(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::TimedOut
        || matches!(
            error.raw_os_error(),
            Some(
                libc::ETIMEDOUT
                    | libc::EHOSTDOWN
                    | libc::EHOSTUNREACH
                    | libc::ENETUNREACH
                    | libc::ECONNREFUSED
                    | libc::ECONNABORTED
            )
        )
}

pub(super) struct AttSocket {
    fd: AsyncFd<OwnedFd>,
}

impl AttSocket {
    pub(super) async fn connect(
        device: &BleDevice,
        deadline: tokio::time::Instant,
    ) -> Result<Self> {
        let peer_bdaddr = hyperclix_ipc::mac::parse_le(&device.address)
            .with_context(|| format!("invalid phone Bluetooth address {:?}", device.address))?;
        let peer_type = bdaddr_type(&device.address_type);
        let (local_bdaddr, local_type) = if device.adapter_address.is_empty() {
            ([0u8; 6], BDADDR_LE_PUBLIC)
        } else {
            (
                hyperclix_ipc::mac::parse_le(&device.adapter_address).unwrap_or([0u8; 6]),
                bdaddr_type_adapter(&device.adapter_address_type),
            )
        };

        let mut last_error = None;
        for attempt in 1..=3 {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match connect_once(local_bdaddr, local_type, peer_bdaddr, peer_type, remaining).await {
                Ok(fd) => {
                    tracing::info!(
                        "[nearby] L2CAP ATT connected (no pairing): peer={} type={} paired={} attempt={attempt}",
                        device.address,
                        device.address_type,
                        device.paired,
                    );
                    return Ok(Self { fd });
                }
                Err(error) => {
                    let raw = error.raw_os_error();
                    let retryable = matches!(
                        raw,
                        Some(libc::EBUSY | libc::EAGAIN | libc::ECONNABORTED | libc::EHOSTDOWN)
                    );
                    tracing::warn!(
                        "[nearby] L2CAP ATT connect attempt {attempt} failed: peer={} type={} paired={} err={error} (errno={raw:?})",
                        device.address,
                        device.address_type,
                        device.paired,
                    );
                    if matches!(raw, Some(libc::EADDRINUSE | libc::EISCONN)) {
                        bail!(
                            "Bluetooth ATT channel is already in use by the system (errno={raw:?}); if the phone was previously paired or connected, remove it from system Bluetooth settings and retry"
                        );
                    }
                    last_error = Some(error);
                    if !retryable || attempt == 3 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(350)).await;
                }
            }
        }
        let error = last_error.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "BLE L2CAP ATT connection timed out",
            )
        });
        if is_unreachable_io_error(&error) {
            return Err(BleUnreachableError {
                address: device.address.clone(),
                address_type: device.address_type.clone(),
                source: error,
            }
            .into());
        }
        Err(anyhow::Error::new(error).context(format!(
            "unpaired L2CAP ATT connection to phone {} ({}) failed",
            device.address, device.address_type
        )))
    }

    pub(super) async fn send_pdu(&self, pdu: &[u8]) -> Result<()> {
        self.fd
            .async_io(Interest::WRITABLE, |fd| {
                let n = unsafe { libc::send(fd.as_raw_fd(), pdu.as_ptr().cast(), pdu.len(), 0) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else if n as usize != pdu.len() {
                    Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "short L2CAP ATT PDU send",
                    ))
                } else {
                    Ok(())
                }
            })
            .await
            .context("send L2CAP ATT PDU")
    }

    pub(super) async fn recv_pdu(&self, buf: &mut [u8]) -> Result<usize> {
        let n = self
            .fd
            .async_io(Interest::READABLE, |fd| {
                let n =
                    unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            })
            .await
            .context("recv L2CAP ATT PDU")?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "phone disconnected BLE transport",
            )
            .into());
        }
        Ok(n)
    }

    /// Answer server-initiated ATT requests immediately so Android never hits a
    /// 30-second ATT transaction timeout and drops the LE ACL link.
    pub(super) async fn handle_peer_request(&self, pdu: &[u8]) -> Result<bool> {
        let Some(&opcode) = pdu.first() else {
            return Ok(false);
        };
        match opcode {
            ATT_EXCHANGE_MTU_REQ => {
                let [lo, hi] = CLIENT_RX_MTU.to_le_bytes();
                self.send_pdu(&[ATT_EXCHANGE_MTU_RSP, lo, hi]).await?;
                tracing::debug!(
                    "[nearby] answered peer ATT Exchange MTU Request with {CLIENT_RX_MTU}"
                );
                Ok(true)
            }
            ATT_HANDLE_VALUE_IND => {
                self.send_pdu(&[ATT_HANDLE_VALUE_CFM]).await?;
                Ok(false)
            }
            0x04 | 0x06 | 0x08 | 0x0A | 0x0C | 0x0E | 0x10 | 0x12 | 0x16 | 0x18 => {
                self.send_pdu(&[ATT_ERROR_RSP, opcode, 0, 0, ATT_ERR_REQ_NOT_SUPPORTED])
                    .await?;
                tracing::debug!("[nearby] rejected unsolicited peer ATT request 0x{opcode:02x}");
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn request(
        &self,
        req: &[u8],
        expected_rsp: u8,
    ) -> Result<std::result::Result<Vec<u8>, (u8, u16, u8)>> {
        self.send_pdu(req).await?;
        let mut buf = [0u8; 1024];
        loop {
            let n = self.recv_pdu(&mut buf).await?;
            let pdu = &buf[..n];
            if self.handle_peer_request(pdu).await? {
                continue;
            }
            if pdu[0] == expected_rsp {
                return Ok(Ok(pdu.to_vec()));
            }
            if pdu[0] == ATT_ERROR_RSP && pdu.len() >= 5 && pdu[1] == req[0] {
                let handle = u16::from_le_bytes([pdu[2], pdu[3]]);
                return Ok(Err((pdu[1], handle, pdu[4])));
            }
            tracing::debug!(
                "[nearby] ignoring unexpected ATT PDU 0x{:02x} ({n}B) during setup",
                pdu[0]
            );
        }
    }

    pub(super) async fn exchange_mtu(&self) -> Result<u16> {
        let [lo, hi] = CLIENT_RX_MTU.to_le_bytes();
        match self
            .request(&[ATT_EXCHANGE_MTU_REQ, lo, hi], ATT_EXCHANGE_MTU_RSP)
            .await?
        {
            Ok(rsp) if rsp.len() >= 3 => {
                let server_mtu = u16::from_le_bytes([rsp[1], rsp[2]]);
                Ok(server_mtu.clamp(23, CLIENT_RX_MTU))
            }
            Ok(_) => Ok(23),
            Err((_, _, code)) => {
                tracing::debug!("[nearby] ATT Exchange MTU returned error 0x{code:02x}; using 23");
                Ok(23)
            }
        }
    }

    pub(super) async fn discover_primary_services(&self) -> Result<Vec<PrimaryService>> {
        let mut services = Vec::new();
        let mut start = 0x0001u16;
        let [t_lo, t_hi] = UUID_PRIMARY_SERVICE.to_le_bytes();
        loop {
            let [s_lo, s_hi] = start.to_le_bytes();
            let req = [
                ATT_READ_BY_GROUP_TYPE_REQ,
                s_lo,
                s_hi,
                0xFF,
                0xFF,
                t_lo,
                t_hi,
            ];
            match self.request(&req, ATT_READ_BY_GROUP_TYPE_RSP).await? {
                Ok(rsp) => {
                    let (batch, next) = parse_primary_services_rsp(&rsp, start)?;
                    services.extend(batch);
                    match next {
                        Some(next_start) => start = next_start,
                        None => break,
                    }
                }
                Err((_, _, ATT_ERR_ATTRIBUTE_NOT_FOUND)) => break,
                Err((_, handle, code)) => {
                    bail!(
                        "failed to discover phone GATT primary services: handle=0x{handle:04x} att_err=0x{code:02x}"
                    );
                }
            }
        }
        Ok(services)
    }

    pub(super) async fn discover_lyra_in_service(
        &self,
        svc: &PrimaryService,
    ) -> Result<Option<LyraHandles>> {
        ensure!(
            svc.start != 0 && svc.end >= svc.start,
            "invalid GATT service handle range 0x{:04x}..=0x{:04x}",
            svc.start,
            svc.end
        );
        let mut chars: Vec<(u16, u8, u16, GattUuid)> = Vec::new();
        let mut start = svc.start;
        let [t_lo, t_hi] = UUID_CHARACTERISTIC.to_le_bytes();
        let [e_lo, e_hi] = svc.end.to_le_bytes();
        while start <= svc.end {
            let [s_lo, s_hi] = start.to_le_bytes();
            let req = [ATT_READ_BY_TYPE_REQ, s_lo, s_hi, e_lo, e_hi, t_lo, t_hi];
            match self.request(&req, ATT_READ_BY_TYPE_RSP).await? {
                Ok(rsp) => {
                    let (batch, next) = parse_characteristics_rsp(&rsp, start, svc.end)?;
                    chars.extend(batch);
                    match next {
                        Some(next_start) => start = next_start,
                        None => break,
                    }
                }
                Err((_, _, ATT_ERR_ATTRIBUTE_NOT_FOUND)) => break,
                Err((_, handle, code)) => {
                    bail!(
                        "failed to discover Lyra GATT characteristics: handle=0x{handle:04x} att_err=0x{code:02x}"
                    );
                }
            }
        }

        let mut write = None;
        let mut notify = None;
        for (idx, &(_, props, val_handle, ref uuid)) in chars.iter().enumerate() {
            if *uuid == GattUuid::Uuid128(LYRA_WRITE_LE) {
                write = Some((val_handle, props));
            } else if *uuid == GattUuid::Uuid128(LYRA_NOTIFY_LE) {
                let end = chars
                    .get(idx + 1)
                    .map(|&(next_decl, _, _, _)| next_decl.saturating_sub(1))
                    .unwrap_or(svc.end);
                notify = Some((val_handle, end));
            }
        }
        let (Some((write_handle, write_props)), Some((notify_handle, notify_end))) =
            (write, notify)
        else {
            return Ok(None);
        };

        ensure!(
            notify_handle < 0xFFFF,
            "invalid Lyra BLE notify characteristic handle"
        );
        let cccd_handle = self
            .find_cccd(notify_handle + 1, notify_end)
            .await?
            .context("phone Lyra BLE notify characteristic missing CCCD (0x2902)")?;
        Ok(Some(LyraHandles {
            write_handle,
            write_props,
            notify_handle,
            cccd_handle,
        }))
    }

    async fn find_cccd(&self, start_handle: u16, end_handle: u16) -> Result<Option<u16>> {
        if start_handle == 0 || start_handle > end_handle {
            return Ok(None);
        }
        let mut start = start_handle;
        let [e_lo, e_hi] = end_handle.to_le_bytes();
        while start <= end_handle {
            let [s_lo, s_hi] = start.to_le_bytes();
            let req = [ATT_FIND_INFO_REQ, s_lo, s_hi, e_lo, e_hi];
            match self.request(&req, ATT_FIND_INFO_RSP).await? {
                Ok(rsp) => {
                    let (found, next) = parse_find_info_rsp(&rsp, start, end_handle)?;
                    if let Some(handle) = found {
                        return Ok(Some(handle));
                    }
                    match next {
                        Some(next_start) => start = next_start,
                        None => break,
                    }
                }
                Err((_, _, ATT_ERR_ATTRIBUTE_NOT_FOUND)) => break,
                Err((_, handle, code)) => {
                    bail!("failed to find Lyra CCCD: handle=0x{handle:04x} att_err=0x{code:02x}");
                }
            }
        }
        Ok(None)
    }

    pub(super) async fn write_request_sync(&self, handle: u16, value: &[u8]) -> Result<()> {
        let [h_lo, h_hi] = handle.to_le_bytes();
        let mut pdu = Vec::with_capacity(3 + value.len());
        pdu.extend_from_slice(&[ATT_WRITE_REQ, h_lo, h_hi]);
        pdu.extend_from_slice(value);
        match self.request(&pdu, ATT_WRITE_RSP).await? {
            Ok(_) => Ok(()),
            Err((_, err_handle, code)) => {
                bail!("ATT Write failed: handle=0x{err_handle:04x} att_err=0x{code:02x}")
            }
        }
    }
}

async fn connect_once(
    local_bdaddr: [u8; 6],
    local_type: u8,
    peer_bdaddr: [u8; 6],
    peer_type: u8,
    timeout: Duration,
) -> io::Result<AsyncFd<OwnedFd>> {
    let raw_fd = unsafe {
        libc::socket(
            AF_BLUETOOTH,
            libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            BTPROTO_L2CAP,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    // Explicitly pin security to BT_SECURITY_LOW (unencrypted, no SMP pairing).
    let sec = BtSecurity {
        level: BT_SECURITY_LOW,
        key_size: 0,
    };
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            SOL_BLUETOOTH,
            BT_SECURITY,
            (&sec as *const BtSecurity).cast(),
            std::mem::size_of::<BtSecurity>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        tracing::debug!(
            "[nearby] setsockopt(BT_SECURITY_LOW) returned: {}",
            io::Error::last_os_error()
        );
    }

    let local = SockAddrL2 {
        l2_family: AF_BLUETOOTH as libc::sa_family_t,
        l2_psm: 0,
        l2_bdaddr: local_bdaddr,
        l2_cid: L2CAP_CID_ATT.to_le(),
        l2_bdaddr_type: local_type,
    };
    let rc = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&local as *const SockAddrL2).cast(),
            std::mem::size_of::<SockAddrL2>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }

    let remote = SockAddrL2 {
        l2_family: AF_BLUETOOTH as libc::sa_family_t,
        l2_psm: 0,
        l2_bdaddr: peer_bdaddr,
        l2_cid: L2CAP_CID_ATT.to_le(),
        l2_bdaddr_type: peer_type,
    };
    let rc = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&remote as *const SockAddrL2).cast(),
            std::mem::size_of::<SockAddrL2>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(err);
        }
    }

    // SAFETY: `OwnedFd` uniquely owns this socket and keeps it valid for the
    // entire lifetime of `AsyncFd`.
    let async_fd = unsafe { AsyncFd::register(fd)? };
    tokio::time::timeout(timeout, async {
        let mut guard = async_fd.writable().await?;
        let mut so_err: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                async_fd.get_ref().as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&mut so_err as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if so_err != 0 {
            return Err(io::Error::from_raw_os_error(so_err));
        }
        guard.retain_ready();
        Ok::<_, io::Error>(())
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "L2CAP ATT connect timed out"))??;

    Ok(async_fd)
}

fn bdaddr_type(address_type: &str) -> u8 {
    match address_type {
        "public" => BDADDR_LE_PUBLIC,
        "random" => BDADDR_LE_RANDOM,
        _ => BDADDR_LE_RANDOM,
    }
}

fn bdaddr_type_adapter(address_type: &str) -> u8 {
    match address_type {
        "random" => BDADDR_LE_RANDOM,
        _ => BDADDR_LE_PUBLIC,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_ble_unreachable_errors_precisely() {
        let timeout_err: anyhow::Error =
            BleUnreachableError::timeout("AA:BB:CC:DD:EE:FF", "random", "timed out").into();
        assert!(is_ble_unreachable(&timeout_err.context("outer context")));

        for errno in [
            libc::ETIMEDOUT,
            libc::EHOSTDOWN,
            libc::EHOSTUNREACH,
            libc::ENETUNREACH,
            libc::ECONNREFUSED,
            libc::ECONNABORTED,
        ] {
            assert!(is_unreachable_io_error(&io::Error::from_raw_os_error(
                errno
            )));
        }

        for errno in [libc::EADDRINUSE, libc::EISCONN, libc::EACCES, libc::EBUSY] {
            assert!(!is_unreachable_io_error(&io::Error::from_raw_os_error(
                errno
            )));
        }

        let p2p_timeout = anyhow::anyhow!("timed out waiting for phone P2P service config");
        assert!(!is_ble_unreachable(&p2p_timeout));
    }
}
