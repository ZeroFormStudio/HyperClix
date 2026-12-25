//! Pure wire formats and frozen `prost` schemas. Protocol modules never perform I/O.
pub type Result<T> = anyhow::Result<T>;

pub mod capabilities;
pub mod messages;
pub mod wire;

/// MessageCenter Networking module-1 envelope wrapper.
pub(crate) mod message_center {
    use crate::wire::lyra::{MessageCenterBody, MessageCenterNetworkingFrame};
    use prost::Message as _;

    /// Wrap a MessageCenter payload in the Networking module-1 envelope.
    pub fn networking_frame(body: &[u8]) -> Vec<u8> {
        MessageCenterNetworkingFrame {
            kind: Some(4),
            body: Some(MessageCenterBody {
                raw: Some(body.to_vec()),
            }),
        }
        .encode_to_vec()
    }
}

/// Lyra service names and trust levels.
pub mod service {
    pub const NETWORKING: &str = "00150323";
    pub const CAST: &str = "com.xiaomi.mirror:cast";
    pub const CAMERA_METADATA: &str = "com.milink.service:distributedHardware";
    pub const CAMERA_COMMAND: &str = "com.milink.service:cameraCommand";
    pub const CAMERA_P2P: &str = "com.milink.service:cameraP2P";
    pub const CLIPBOARD_PHONE: &str = "com.milink.service:universalClipboard";
    pub const CLIPBOARD_LOCAL: &str = "pcmanager:universalClipboard";
    pub const RECENT_APPS: &str = "com.xiaomi.mirror:RecentApps";
    pub const MISHARE_BASIC: &str = "com.miui.mishare.connectivity:miShareBasic";
    pub const MISHARE_TRANSFER: &str = "com.miui.mishare.connectivity:miLyraShareTransfer";
    pub const PC_MISHARE_BASIC: &str = "pcmanager:miShareBasic";
    pub const PC_MISHARE_TRANSFER: &str = "pcmanager:miLyraShareTransfer";
    pub const CALL_RELAY_PC: &str = "com.windows.phone:relayCall";
    pub const CALL_RELAY_PHONE: &str = "com.android.phone:relayPhoneCall";
    pub const DIST_AUDIO: &str = "com.miui.audiomonitor:DistAudioService";

    pub const TRUST_PAIR: u32 = 16;
    pub const TRUST_MISHARE: u32 = 48;
}

pub fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Encrypts `data` with AES-256-GCM using a fresh 12-byte IV, returning `[iv(12) | ciphertext | tag(16)]`.
pub fn aes_encrypt(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    use openssl::symm::{Cipher, encrypt_aead};
    use rand::RngCore;
    let mut iv = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut iv);
    let mut tag = [0u8; 16];
    let encrypted = encrypt_aead(Cipher::aes_256_gcm(), key, Some(&iv), &[], data, &mut tag)?;
    let mut out = Vec::with_capacity(12 + encrypted.len() + 16);
    out.extend_from_slice(&iv);
    out.extend_from_slice(&encrypted);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Decrypts an `[iv(12) | ciphertext | tag(16)]` AES-256-GCM payload.
pub fn aes_decrypt(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    use anyhow::ensure;
    use openssl::symm::{Cipher, decrypt_aead};
    ensure!(data.len() >= 28, "ciphertext shorter than IV + GCM tag");
    let (iv, rest) = data.split_at(12);
    let (ciphertext, tag) = rest.split_at(rest.len() - 16);
    Ok(decrypt_aead(
        Cipher::aes_256_gcm(),
        key,
        Some(iv),
        &[],
        ciphertext,
        tag,
    )?)
}
