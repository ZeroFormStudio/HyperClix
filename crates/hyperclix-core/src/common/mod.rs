//! Infrastructure shared by every layer: errors, time, storage and crypto.
pub use hyperclix_ipc::paths;

pub use anyhow::{Error, Result};

use anyhow::ensure;
use openssl::symm::{Cipher, decrypt_aead, encrypt_aead};
use rand::RngCore;
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) fn aes_encrypt(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let mut iv = vec![0u8; 12];
    rand::thread_rng().fill_bytes(&mut iv);
    let mut tag = [0u8; 16];
    let encrypted = encrypt_aead(Cipher::aes_256_gcm(), key, Some(&iv), &[], data, &mut tag)?;
    Ok([iv, encrypted, tag.to_vec()].concat())
}

pub(crate) fn aes_decrypt(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    ensure!(data.len() >= 28, "Truncated AES-GCM packet");
    Ok(decrypt_aead(
        Cipher::aes_256_gcm(),
        key,
        Some(&data[..12]),
        &[],
        &data[12..data.len() - 16],
        &data[data.len() - 16..],
    )?)
}

pub(crate) async fn save_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::AsyncWriteExt;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o600);
    let mut file = options.open(path).await?;
    file.write_all(data).await?;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
    Ok(())
}

pub(crate) fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
