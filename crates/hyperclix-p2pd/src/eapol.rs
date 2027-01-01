//! Pure-Rust WPA2-PSK 4-Way Handshake (`EAPOL-Key`, IEEE 802.11i) over `AF_PACKET` (`ETH_P_PAE`).
use crate::p2pcl::RSN_IE_WPA2_CCMP;
use aes::{
    Aes128,
    cipher::{Array, BlockCipherDecrypt, KeyInit},
};
use anyhow::{Result, bail};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac_array;
use rand::RngCore;
use sha1::Sha1;
use std::{
    io,
    mem::size_of,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

type HmacSha1 = Hmac<Sha1>;

const ETH_P_PAE: u16 = 0x888e;
const EAPOL_KEY_TYPE_RSN: u8 = 2;
const KEY_INFO_PAIRWISE: u16 = 1 << 3;
const KEY_INFO_ACK: u16 = 1 << 7;
const KEY_INFO_MIC: u16 = 1 << 8;
const KEY_INFO_SECURE: u16 = 1 << 9;

#[derive(Debug)]
pub(crate) struct HandshakeKeys {
    pub tk: [u8; 16],
    pub gtk: [u8; 16],
    pub gtk_idx: u8,
    pub gtk_rsc: [u8; 6],
}

/// WPA2 accepts a passphrase or an already derived, hex-encoded 32-byte key.
pub(crate) fn wpa2_pmk(password: &str, ssid: &str) -> Result<[u8; 32]> {
    if password.len() == 64 {
        let mut pmk = [0; 32];
        if hex::decode_to_slice(password, &mut pmk).is_err() {
            bail!("invalid hexadecimal WPA2 key");
        }
        return Ok(pmk);
    }
    Ok(pbkdf2_hmac_array::<Sha1, 32>(
        password.as_bytes(),
        ssid.as_bytes(),
        4096,
    ))
}

/// IEEE 802.11i PRF-384 deriving `(KCK[16], KEK[16], TK[16])`.
fn derive_ptk(
    pmk: &[u8; 32],
    aa: &[u8; 6],
    spa: &[u8; 6],
    anonce: &[u8; 32],
    snonce: &[u8; 32],
) -> ([u8; 16], [u8; 16], [u8; 16]) {
    let (mac1, mac2) = if aa < spa { (aa, spa) } else { (spa, aa) };
    let (n1, n2) = if anonce < snonce {
        (anonce, snonce)
    } else {
        (snonce, anonce)
    };
    let mut ptk = [0u8; 60];
    for i in 0u8..3 {
        let mut mac = <HmacSha1 as hmac::KeyInit>::new_from_slice(pmk).expect("hmac key");
        mac.update(b"Pairwise key expansion\0");
        mac.update(mac1);
        mac.update(mac2);
        mac.update(n1);
        mac.update(n2);
        mac.update(&[i]);
        let digest: [u8; 20] = mac.finalize().into_bytes().into();
        ptk[usize::from(i) * 20..(usize::from(i) + 1) * 20].copy_from_slice(&digest);
    }
    (
        ptk[0..16].try_into().unwrap(),
        ptk[16..32].try_into().unwrap(),
        ptk[32..48].try_into().unwrap(),
    )
}

fn hmac_sha1_mic(kck: &[u8; 16], eapol: &[u8]) -> [u8; 16] {
    let mut mac = <HmacSha1 as hmac::KeyInit>::new_from_slice(kck).expect("hmac key");
    mac.update(eapol);
    mac.finalize().into_bytes()[..16].try_into().unwrap()
}

/// RFC 3394 AES-128 Key Unwrap.
pub(crate) fn aes_key_unwrap(kek: &[u8; 16], wrapped: &[u8]) -> Result<Vec<u8>> {
    if wrapped.len() < 24 || !wrapped.len().is_multiple_of(8) {
        bail!("invalid wrapped key length {}", wrapped.len());
    }
    let n = (wrapped.len() / 8) - 1;
    let cipher = Aes128::new(&Array::from(*kek));
    let mut a: [u8; 8] = wrapped[0..8].try_into().unwrap();
    let mut r: Vec<[u8; 8]> = (0..n)
        .map(|i| wrapped[(i + 1) * 8..(i + 2) * 8].try_into().unwrap())
        .collect();
    for j in (0..6).rev() {
        for i in (0..n).rev() {
            let t = ((n * j) + (i + 1)) as u64;
            let mut block = Array::from([0u8; 16]);
            for k in 0..8 {
                block[k] = a[k] ^ t.to_be_bytes()[k];
            }
            block[8..16].copy_from_slice(&r[i]);
            cipher.decrypt_block(&mut block);
            a.copy_from_slice(&block[0..8]);
            r[i].copy_from_slice(&block[8..16]);
        }
    }
    if a.ct_ne(&[0xa6; 8]).into() {
        bail!("AES key unwrap integrity check failed");
    }
    Ok(r.into_iter().flatten().collect())
}

fn build_eapol_key_reply(
    key_info: u16,
    replay_counter: &[u8; 8],
    nonce: &[u8; 32],
    key_data: &[u8],
    kck: &[u8; 16],
) -> Vec<u8> {
    let body_len = (95 + key_data.len()) as u16;
    let mut eapol = Vec::with_capacity(4 + body_len as usize);
    eapol.extend_from_slice(&[0x02, 0x03]); // 802.1X-2004, EAPOL-Key
    eapol.extend_from_slice(&body_len.to_be_bytes());
    eapol.push(EAPOL_KEY_TYPE_RSN);
    eapol.extend_from_slice(&key_info.to_be_bytes());
    eapol.extend_from_slice(&16u16.to_be_bytes()); // CCMP key length
    eapol.extend_from_slice(replay_counter);
    eapol.extend_from_slice(nonce);
    eapol.extend_from_slice(&[0u8; 48]); // IV(16) + RSC(8) + Reserved(8) + MIC(16)
    eapol.extend_from_slice(&(key_data.len() as u16).to_be_bytes());
    eapol.extend_from_slice(key_data);
    let mic = hmac_sha1_mic(kck, &eapol);
    eapol[81..97].copy_from_slice(&mic);
    eapol
}

fn extract_gtk_from_key_data(plain: &[u8]) -> Result<([u8; 16], u8)> {
    let mut i = 0;
    while i + 2 <= plain.len() {
        let (tag, len) = (plain[i], plain[i + 1] as usize);
        if tag == 0x00 || i + 2 + len > plain.len() {
            break;
        }
        let d = &plain[i + 2..i + 2 + len];
        if tag == 0xdd && d.len() >= 22 && d[0..4] == [0x00, 0x0f, 0xac, 0x01] {
            return Ok((d[6..22].try_into().unwrap(), d[4] & 0x03));
        }
        i += 2 + len;
    }
    bail!("GTK KDE not found in EAPOL Msg 3/4")
}

pub(crate) struct PaeSocket {
    fd: OwnedFd,
    ifindex: u32,
}

pub(crate) fn open_pae_socket(ifindex: u32) -> Result<PaeSocket> {
    let proto = ETH_P_PAE.to_be();
    let raw_fd = unsafe {
        libc::socket(
            libc::AF_PACKET,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            i32::from(proto),
        )
    };
    if raw_fd < 0 {
        bail!("socket(AF_PACKET) failed: {}", io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let mut sll: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    sll.sll_family = libc::AF_PACKET as u16;
    sll.sll_protocol = proto;
    sll.sll_ifindex = ifindex as libc::c_int;
    if unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&sll as *const libc::sockaddr_ll).cast(),
            size_of::<libc::sockaddr_ll>() as libc::socklen_t,
        )
    } != 0
    {
        bail!("bind(AF_PACKET) failed: {}", io::Error::last_os_error());
    }
    let tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 250_000,
    };
    unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    Ok(PaeSocket { fd, ifindex })
}

impl PaeSocket {
    fn send_eapol(&self, dst: [u8; 6], src: [u8; 6], eapol: &[u8]) -> Result<()> {
        let mut frame = Vec::with_capacity(14 + eapol.len());
        frame.extend_from_slice(&dst);
        frame.extend_from_slice(&src);
        frame.extend_from_slice(&ETH_P_PAE.to_be_bytes());
        frame.extend_from_slice(eapol);
        let mut sll: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
        sll.sll_family = libc::AF_PACKET as u16;
        sll.sll_ifindex = self.ifindex as libc::c_int;
        sll.sll_halen = 6;
        sll.sll_addr[0..6].copy_from_slice(&dst);
        if unsafe {
            libc::sendto(
                self.fd.as_raw_fd(),
                frame.as_ptr().cast(),
                frame.len(),
                0,
                (&sll as *const libc::sockaddr_ll).cast(),
                size_of::<libc::sockaddr_ll>() as libc::socklen_t,
            )
        } < 0
        {
            bail!("sendto(AF_PACKET) failed: {}", io::Error::last_os_error());
        }
        Ok(())
    }

    fn recv_rsn_key(
        &self,
        expected_src: [u8; 6],
        deadline: Instant,
        want_mic: bool,
        label: &str,
    ) -> Result<Vec<u8>> {
        let mut buf = [0u8; 2048];
        while Instant::now() < deadline {
            let n =
                unsafe { libc::recv(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < (14 + 4 + 95) as isize {
                continue;
            }
            let f = &buf[..n as usize];
            let etype = u16::from_be_bytes([f[12], f[13]]);
            if etype != ETH_P_PAE || f[6..12] != expected_src {
                continue;
            }
            let eapol_len = 4 + u16::from_be_bytes([f[16], f[17]]) as usize;
            if 14 + eapol_len > f.len() || eapol_len < 4 + 95 {
                continue;
            }
            let eapol = &f[14..14 + eapol_len];
            let key_info = u16::from_be_bytes([eapol[5], eapol[6]]);
            if eapol[4] == EAPOL_KEY_TYPE_RSN
                && (key_info & KEY_INFO_PAIRWISE != 0)
                && (key_info & KEY_INFO_ACK != 0)
                && ((key_info & KEY_INFO_MIC != 0) == want_mic)
            {
                return Ok(eapol.to_vec());
            }
        }
        bail!("timed out waiting for {label}")
    }
}

pub(crate) fn complete_4way_handshake(
    sock: &PaeSocket,
    bssid: [u8; 6],
    sta_mac: [u8; 6],
    pmk: &[u8; 32],
    timeout: Duration,
) -> Result<HandshakeKeys> {
    let mut snonce = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut snonce);
    let deadline = Instant::now() + timeout;

    let m1 = sock.recv_rsn_key(bssid, deadline, false, "EAPOL Msg 1/4")?;
    let replay1: [u8; 8] = m1[9..17].try_into().unwrap();
    let anonce: [u8; 32] = m1[17..49].try_into().unwrap();
    let (kck, kek, tk) = derive_ptk(pmk, &bssid, &sta_mac, &anonce, &snonce);

    let msg2 = build_eapol_key_reply(
        2 | KEY_INFO_PAIRWISE | KEY_INFO_MIC,
        &replay1,
        &snonce,
        &RSN_IE_WPA2_CCMP,
        &kck,
    );
    sock.send_eapol(bssid, sta_mac, &msg2)?;

    let mut m3 = sock.recv_rsn_key(bssid, deadline, true, "EAPOL Msg 3/4")?;
    let replay3: [u8; 8] = m3[9..17].try_into().unwrap();
    let gtk_rsc: [u8; 6] = m3[65..71].try_into().unwrap();
    let rx_mic: [u8; 16] = m3[81..97].try_into().unwrap();
    m3[81..97].fill(0);
    if hmac_sha1_mic(&kck, &m3).ct_ne(&rx_mic).into() {
        bail!("EAPOL Msg 3/4 MIC verification failed (wrong PSK?)");
    }
    let kd_len = u16::from_be_bytes([m3[97], m3[98]]) as usize;
    if 99 + kd_len > m3.len() {
        bail!("truncated EAPOL Msg 3/4 key data");
    }
    let (gtk, gtk_idx) = extract_gtk_from_key_data(&aes_key_unwrap(&kek, &m3[99..99 + kd_len])?)?;

    let msg4 = build_eapol_key_reply(
        2 | KEY_INFO_PAIRWISE | KEY_INFO_MIC | KEY_INFO_SECURE,
        &replay3,
        &[0u8; 32],
        &[],
        &kck,
    );
    sock.send_eapol(bssid, sta_mac, &msg4)?;

    Ok(HandshakeKeys {
        tk,
        gtk,
        gtk_idx,
        gtk_rsc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbkdf2_matches_ieee80211_test_vector() {
        let expected = [
            0xf4, 0x2c, 0x6f, 0xc5, 0x2d, 0xf0, 0xeb, 0xef, 0x9e, 0xbb, 0x4b, 0x90, 0xb3, 0x8a,
            0x5f, 0x90, 0x2e, 0x83, 0xfe, 0x1b, 0x13, 0x5a, 0x70, 0xe2, 0x3a, 0xed, 0x76, 0x2e,
            0x97, 0x10, 0xa1, 0x2e,
        ];
        assert_eq!(wpa2_pmk("password", "IEEE").unwrap(), expected);
        assert_eq!(wpa2_pmk(&hex::encode(expected), "IEEE").unwrap(), expected);
        assert!(wpa2_pmk(&"z".repeat(64), "IEEE").is_err());
    }

    #[test]
    fn aes_unwrap_matches_rfc3394_and_rejects_invalid_input() {
        let kek = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let wrapped = [
            0x1f, 0xa6, 0x8b, 0x0a, 0x81, 0x12, 0xb4, 0x47, 0xae, 0xf3, 0x4b, 0xd8, 0xfb, 0x5a,
            0x7b, 0x82, 0x9d, 0x3e, 0x86, 0x23, 0x71, 0xd2, 0xcf, 0xe5,
        ];
        let expected = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        assert_eq!(aes_key_unwrap(&kek, &wrapped).unwrap(), expected);
        assert!(aes_key_unwrap(&[0u8; 16], &[0u8; 8]).is_err());
    }
}
