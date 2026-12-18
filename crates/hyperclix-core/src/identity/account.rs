//! This computer's Xiaomi Lyra identity, device certificates and multi-account store.
use super::http::{account_post, required};
use crate::{
    Result,
    common::{epoch_secs, save_private},
};
use anyhow::{Context, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use openssl::{
    asn1::{Asn1Time, Asn1Type},
    ec::{EcGroup, EcKey},
    hash::MessageDigest,
    nid::Nid,
    pkey::{PKey, Private, Public},
    x509::{X509, X509NameBuilder, X509Req},
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

fn device_subject(uid: &str, device_id: &str, device_type: u32) -> String {
    let device = URL_SAFE_NO_PAD.encode(Sha256::digest(device_id.as_bytes()));
    let account = URL_SAFE_NO_PAD.encode(Sha256::digest(format!("{device}{uid}").as_bytes()));
    format!("lyra.{account}.{device}.{device_type}")
}

fn validate_dates(cert: &X509) -> Result<()> {
    let now = Asn1Time::days_from_now(0)?;
    ensure!(
        cert.not_before() <= now.as_ref() && cert.not_after() >= now.as_ref(),
        "account certificate is expired or not yet valid"
    );
    Ok(())
}

/// Supported local PC identity profiles (`PC(4)` and `OTHER_PC(21)` coexist equally).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceProfile {
    /// Full PC identity (`PC`, type 4) — supports BLE, LAN and Wi-Fi Direct P2P.
    #[default]
    Pc,
    /// Compatibility PC identity (`OTHER_PC`, type 21).
    OtherPc,
}

impl DeviceProfile {
    pub fn device_type(self) -> u32 {
        match self {
            Self::Pc => Account::PC_DEVICE_TYPE,
            Self::OtherPc => Account::OTHER_PC_DEVICE_TYPE,
        }
    }

    pub fn from_device_type(device_type: u32) -> Option<Self> {
        match device_type {
            Account::PC_DEVICE_TYPE => Some(Self::Pc),
            Account::OTHER_PC_DEVICE_TYPE => Some(Self::OtherPc),
            _ => None,
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Pc => "pc",
            Self::OtherPc => "other-pc",
        }
    }

    pub fn parse_slug(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pc" | "4" => Some(Self::Pc),
            "other_pc" | "other-pc" | "21" => Some(Self::OtherPc),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pc => "PC (4)",
            Self::OtherPc => "OTHER_PC (21)",
        }
    }
}

/// Supported Xiaomi MiConnect/IDM cloud service regions (independent of UI language).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceRegion {
    /// Mainland China (`idm.api.io.mi.com`).
    #[default]
    Cn,
    /// Singapore / Global (`sg-idm.api.io.mi.com`).
    Sg,
    /// Germany / Europe (`de-idm.api.io.mi.com`).
    De,
    /// Russia (`ru-idm.api.io.mi.com`).
    Ru,
    /// India (`i2-idm.api.io.mi.com`).
    I2,
    /// United States (`us-idm.api.io.mi.com`).
    Us,
}

impl ServiceRegion {
    pub fn slug(self) -> &'static str {
        match self {
            Self::Cn => "cn",
            Self::Sg => "sg",
            Self::De => "de",
            Self::Ru => "ru",
            Self::I2 => "i2",
            Self::Us => "us",
        }
    }

    pub fn parse_slug(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "cn" => Some(Self::Cn),
            "sg" | "global" => Some(Self::Sg),
            "de" | "eu" => Some(Self::De),
            "ru" => Some(Self::Ru),
            "i2" | "in" => Some(Self::I2),
            "us" => Some(Self::Us),
            _ => None,
        }
    }

    pub fn idm_origin(self) -> &'static str {
        match self {
            Self::Cn => "https://idm.api.io.mi.com",
            Self::Sg => "https://sg-idm.api.io.mi.com",
            Self::De => "https://de-idm.api.io.mi.com",
            Self::Ru => "https://ru-idm.api.io.mi.com",
            Self::I2 => "https://i2-idm.api.io.mi.com",
            Self::Us => "https://us-idm.api.io.mi.com",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub sid: String,
    pub user_id: String,
    pub c_user_id: String,
    pub security: String,
    pub service_token: String,
    #[serde(default)]
    pub region: ServiceRegion,
}

impl Credentials {
    pub async fn load(directory: impl AsRef<Path>) -> Result<Self> {
        let bytes = tokio::fs::read(directory.as_ref().join("credentials.json"))
            .await
            .context("read account credentials")?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn cookie(&self) -> String {
        format!(
            "serviceToken={}; cUserId={}",
            self.service_token, self.c_user_id
        )
    }
}

#[derive(Clone)]
pub struct Account {
    pub directory: PathBuf,
    pub uid: String,
    pub device_id: String,
    pub device_type: u32,
    pub region: ServiceRegion,
    pub pkey: PKey<Private>,
    pub cert2: X509,
    pub cert3: X509,
}

impl Account {
    /// Xiaomi's full PC identity (supports BLE, LAN, and Wi-Fi Direct P2P).
    pub const PC_DEVICE_TYPE: u32 = 4;
    /// Xiaomi's OTHER_PC compatibility identity.
    pub const OTHER_PC_DEVICE_TYPE: u32 = 21;

    pub fn profile(&self) -> DeviceProfile {
        DeviceProfile::from_device_type(self.device_type).unwrap_or(DeviceProfile::Pc)
    }

    pub fn account_key(&self) -> String {
        format!("{}-{}", self.uid, self.profile().slug())
    }

    /// Load and verify an identity, asserting it matches the expected profile.
    pub async fn load_profile(
        directory: impl AsRef<Path>,
        expected: DeviceProfile,
    ) -> Result<Self> {
        let account = Self::load(directory).await?;
        ensure!(
            account.profile() == expected,
            "profile in directory is {}, which does not match selected {}; switch profiles or re-issue",
            account.profile().label(),
            expected.label()
        );
        Ok(account)
    }

    /// Load and verify the existing own-computer identity. No network activity.
    pub async fn load(directory: impl AsRef<Path>) -> Result<Self> {
        let directory = directory.as_ref().to_path_buf();
        let credentials = Credentials::load(&directory).await?;
        ensure!(
            credentials.sid == "miconnect",
            "device certificate requires a miconnect account directory"
        );
        let device: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(directory.join("device.json")).await?)?;
        let device_id = required(&device, "device_id")?.to_string();
        let device_type = device["device_type"]
            .as_u64()
            .context("missing device_type")? as u32;
        ensure!(
            matches!(
                device_type,
                Self::PC_DEVICE_TYPE | Self::OTHER_PC_DEVICE_TYPE
            ),
            "local profile must be PC (4) or OTHER_PC (21)"
        );
        let pkey =
            PKey::private_key_from_pem(&tokio::fs::read(directory.join("device-key.pem")).await?)?;
        let cert2 = X509::from_pem(&tokio::fs::read(directory.join("cert2.pem")).await?)?;
        let cert3 = X509::from_pem(&tokio::fs::read(directory.join("cert3.pem")).await?)?;
        let account = Self {
            directory,
            uid: credentials.user_id,
            device_id,
            device_type,
            region: credentials.region,
            pkey,
            cert2,
            cert3,
        };
        account.validate()?;
        Ok(account)
    }

    pub fn short_id(&self) -> String {
        hex::encode_upper(Sha256::digest(self.device_id.as_bytes()))[..8].to_string()
    }

    pub fn full_id(&self) -> String {
        hex::encode_upper(Sha256::digest(self.device_id.as_bytes()))
    }

    pub fn account_id(&self) -> String {
        hex::encode_upper(Sha256::digest(self.uid.as_bytes()))
    }

    pub(crate) fn validate_peer_certificate(
        &self,
        cert: &X509,
        peer_type: u32,
        expected_short: Option<&str>,
    ) -> Result<String> {
        validate_dates(cert)?;
        let account_public = self.cert2.public_key()?;
        ensure!(
            cert.verify(&account_public)?,
            "invalid peer certificate account signature"
        );
        let cn = cert
            .subject_name()
            .entries_by_nid(Nid::COMMONNAME)
            .next()
            .context("peer certificate missing CN")?
            .data()
            .to_string()?;
        let parts: Vec<_> = cn.split('.').collect();
        ensure!(
            (parts.len() == 4 || parts.len() == 5)
                && parts[0] == "lyra"
                && parts[3].parse::<u32>()? == peer_type,
            "peer certificate device type mismatch"
        );
        ensure!(
            parts[1]
                == URL_SAFE_NO_PAD.encode(Sha256::digest(
                    format!("{}{}", parts[2], self.uid).as_bytes()
                )),
            "peer does not belong to the same Xiaomi account"
        );
        ensure!(
            parts.len() != 5 || parts[4].parse::<u32>()? & 1 == 0,
            "peer requested unsupported IoT certificate branch"
        );
        let short = hex::encode_upper(URL_SAFE_NO_PAD.decode(parts[2])?);
        ensure!(short.len() >= 8, "certificate device hash is too short");
        let short = short[..8].to_owned();
        if let Some(expected) = expected_short {
            ensure!(
                expected == short,
                "peer certificate does not match Physical identity"
            );
        }
        Ok(short)
    }

    fn peer_certificate_path(&self, peer_short: &str, peer_type: u32) -> Result<PathBuf> {
        ensure!(
            peer_short.len() == 8 && peer_short.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid cached phone certificate identity"
        );
        Ok(self
            .directory
            .join("peer-certificates")
            .join(format!("{peer_short}-{peer_type}.pem")))
    }

    // Called only after the peer's account certificate and handshake proof pass.
    pub(crate) fn cache_peer_certificate(
        &self,
        cert: &X509,
        peer_short: &str,
        peer_type: u32,
    ) -> Result<()> {
        let path = self.peer_certificate_path(peer_short, peer_type)?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().unwrap())?;
        let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
        let result = (|| -> Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&cert.to_pem()?)?;
            std::fs::rename(&temporary, &path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result.context("save verified phone certificate cache")
    }

    pub(crate) fn load_peer_public_key(
        &self,
        peer_short: &str,
        peer_type: u32,
    ) -> Result<Option<PKey<Public>>> {
        let path = self.peer_certificate_path(peer_short, peer_type)?;
        let pem = match std::fs::read(path) {
            Ok(pem) => pem,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("read phone certificate cache"),
        };
        let cert = X509::from_pem(&pem).context("parse phone certificate cache")?;
        self.validate_peer_certificate(&cert, peer_type, Some(peer_short))
            .context("cached phone certificate verification failed")?;
        Ok(Some(cert.public_key()?))
    }

    fn validate(&self) -> Result<()> {
        for cert in [&self.cert2, &self.cert3] {
            validate_dates(cert)?;
        }
        let name = self
            .cert3
            .subject_name()
            .entries_by_nid(Nid::COMMONNAME)
            .next()
            .context("device certificate missing CN")?
            .data()
            .to_string()?;
        ensure!(
            name == device_subject(&self.uid, &self.device_id, self.device_type),
            "device certificate does not match local identity"
        );
        ensure!(
            self.cert3.public_key()?.public_eq(&self.pkey),
            "device certificate does not match local private key"
        );
        let account_public = self.cert2.public_key()?;
        ensure!(
            self.cert3.verify(&account_public)?,
            "invalid device certificate account signature"
        );
        Ok(())
    }

    /// Issue/refresh this computer's certificate for an explicit `DeviceProfile`.
    pub async fn register_profile(
        directory: impl AsRef<Path>,
        profile: DeviceProfile,
    ) -> Result<Self> {
        let directory = directory.as_ref();
        let credentials = Credentials::load(directory).await?;
        ensure!(
            credentials.sid == "miconnect",
            "device registration requires miconnect credentials"
        );
        let device_path = directory.join("device.json");
        if device_path.exists() {
            let existing: serde_json::Value =
                serde_json::from_slice(&tokio::fs::read(&device_path).await?)?;
            let existing_type = existing["device_type"]
                .as_u64()
                .context("missing device_type")? as u32;
            ensure!(
                existing_type == profile.device_type(),
                "directory is already registered as device type {existing_type} and cannot be overwritten with {}; use a separate profile directory",
                profile.label()
            );
        }
        let client = Client::new();
        let cert2 = account_post(
            &client,
            &credentials,
            "/appgateway/miot/miconnect_server/MiconnectService/common/lv2Cert",
            b"{}",
        )
        .await?;
        save_private(
            &directory.join("cert2.pem"),
            required(&cert2, "cert")?.as_bytes(),
        )
        .await?;
        if !device_path.exists() {
            let value = serde_json::json!({
                "device_id": format!("linux-{}", uuid::Uuid::new_v4().simple()),
                "device_type": profile.device_type(),
                "created_epoch": epoch_secs()
            });
            save_private(&device_path, &serde_json::to_vec_pretty(&value)?).await?;
        }
        let device: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&device_path).await?)?;
        let device_id = required(&device, "device_id")?;
        let device_type = device["device_type"]
            .as_u64()
            .context("missing device_type")? as u32;
        ensure!(
            matches!(
                device_type,
                Self::PC_DEVICE_TYPE | Self::OTHER_PC_DEVICE_TYPE
            ),
            "local profile must be PC (4) or OTHER_PC (21)"
        );
        let key_path = directory.join("device-key.pem");
        let pkey = if key_path.exists() {
            PKey::private_key_from_pem(&tokio::fs::read(&key_path).await?)?
        } else {
            let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
            let pkey = PKey::from_ec_key(EcKey::generate(&group)?)?;
            save_private(&key_path, &pkey.private_key_to_pem_pkcs8()?).await?;
            pkey
        };
        let mut subject = X509NameBuilder::new()?;
        // The native CN exceeds X.520's 64-character display-string bound.
        subject.append_entry_by_nid_with_type(
            Nid::COMMONNAME,
            &device_subject(&credentials.user_id, device_id, device_type),
            Asn1Type::UTF8STRING,
        )?;
        let mut csr = X509Req::builder()?;
        csr.set_version(0)?;
        csr.set_subject_name(&subject.build())?;
        csr.set_pubkey(&pkey)?;
        csr.sign(&pkey, MessageDigest::sha256())?;
        let csr = String::from_utf8(csr.build().to_pem()?)?;
        save_private(&directory.join("device.csr.pem"), csr.as_bytes()).await?;
        let payload = serde_json::json!({
            "did": URL_SAFE_NO_PAD.encode(Sha256::digest(device_id.as_bytes())),
            "deviceType": device_type,
            "csr": csr
        });
        let mut json = serde_json::to_vec(&payload)?;
        json.push(b'\n');
        let cert3 = account_post(
            &client,
            &credentials,
            "/appgateway/miot/miconnect_server/MiconnectService/common/lyra/getCert",
            &json,
        )
        .await?;
        save_private(
            &directory.join("cert3.pem"),
            required(&cert3, "cert")?.as_bytes(),
        )
        .await?;
        Self::load_profile(directory, profile).await
    }
}

/// Metadata for one stored `(user_id, profile)` identity under `AccountStore`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecord {
    /// Stable directory & store key `<user_id>-<profile.slug()>`, e.g. `123456-pc`.
    pub id: String,
    pub user_id: String,
    pub profile: DeviceProfile,
    #[serde(default)]
    pub region: ServiceRegion,
    #[serde(default)]
    pub label: String,
}

impl AccountRecord {
    pub fn display_name(&self) -> String {
        if self.label.trim().is_empty() {
            format!("UID {} · {}", self.user_id, self.profile.label())
        } else {
            format!("{} · {}", self.label, self.profile.label())
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct AccountIndex {
    active_id: Option<String>,
    accounts: Vec<AccountRecord>,
}

/// Multi-account storage under `<data_dir>/accounts/` (`index.json` + `<uid>-<profile>/`).
/// Allows multiple Xiaomi UIDs and both `PC(4)` / `OTHER_PC(21)` profiles to coexist cleanly.
#[derive(Clone, Debug)]
pub struct AccountStore {
    root: PathBuf,
}

impl AccountStore {
    pub fn default_store() -> Self {
        Self::new(crate::paths::accounts_dir())
    }

    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn account_dir(&self, id: &str) -> Result<PathBuf> {
        validate_account_id(id)?;
        Ok(self.root.join(id))
    }

    fn index_path(&self) -> PathBuf {
        self.root.join("index.json")
    }

    fn load_index(&self) -> Result<AccountIndex> {
        let path = self.index_path();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(AccountIndex::default());
            }
            Err(err) => return Err(err).context("failed to read multi-account index"),
        };
        serde_json::from_slice(&bytes).context("failed to parse multi-account index.json")
    }

    fn save_index(&self, index: &AccountIndex) -> Result<()> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.root)?;
        let path = self.index_path();
        let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
        let json = serde_json::to_vec_pretty(index)?;
        let res = (|| -> Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&json)?;
            std::fs::rename(&tmp, &path)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res.context("failed to save multi-account index")
    }

    pub fn list(&self) -> Result<Vec<AccountRecord>> {
        Ok(self.load_index()?.accounts)
    }

    pub fn active_id(&self) -> Result<Option<String>> {
        let index = self.load_index()?;
        if let Some(id) = index.active_id
            && index.accounts.iter().any(|rec| rec.id == id)
        {
            return Ok(Some(id));
        }
        Ok(index.accounts.first().map(|rec| rec.id.clone()))
    }

    pub fn get(&self, id: &str) -> Result<Option<AccountRecord>> {
        Ok(self.load_index()?.accounts.into_iter().find(|r| r.id == id))
    }

    pub fn active_record(&self) -> Result<Option<AccountRecord>> {
        let Some(id) = self.active_id()? else {
            return Ok(None);
        };
        self.get(&id)
    }

    pub fn set_active(&self, id: &str) -> Result<AccountRecord> {
        let mut index = self.load_index()?;
        let record = index
            .accounts
            .iter()
            .find(|r| r.id == id)
            .cloned()
            .with_context(|| format!("account record not found: {id}"))?;
        index.active_id = Some(record.id.clone());
        self.save_index(&index)?;
        Ok(record)
    }

    /// Create an isolated staging directory for a pending QR login (`<root>/.staging/<uuid>`).
    pub fn new_staging_dir(&self) -> Result<PathBuf> {
        let dir = self
            .root
            .join(".staging")
            .join(uuid::Uuid::new_v4().simple().to_string());
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        Ok(dir)
    }

    /// Commit QR login credentials into `<root>/<user_id>-<profile.slug()>/` and update `index.json`.
    pub async fn commit_credentials(
        &self,
        staging_dir: &Path,
        credentials: &Credentials,
        profile: DeviceProfile,
    ) -> Result<AccountRecord> {
        ensure!(
            !credentials.user_id.trim().is_empty(),
            "account credentials missing user_id"
        );
        let id = format!("{}-{}", credentials.user_id.trim(), profile.slug());
        let target_dir = self.account_dir(&id)?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&target_dir)?;
        save_private(
            &target_dir.join("credentials.json"),
            &serde_json::to_vec_pretty(credentials)?,
        )
        .await?;
        let _ = tokio::fs::remove_dir_all(staging_dir).await;

        let mut index = self.load_index()?;
        let record = AccountRecord {
            id: id.clone(),
            user_id: credentials.user_id.trim().to_owned(),
            profile,
            region: credentials.region,
            label: String::new(),
        };
        if let Some(existing) = index.accounts.iter_mut().find(|r| r.id == id) {
            existing.user_id = record.user_id.clone();
            existing.profile = profile;
            existing.region = credentials.region;
        } else {
            index.accounts.push(record.clone());
        }
        index.active_id = Some(id);
        self.save_index(&index)?;
        Ok(record)
    }

    /// Commit QR credentials and immediately issue/refresh device certificates.
    pub async fn complete_login(
        &self,
        staging_dir: &Path,
        credentials: &Credentials,
        profile: DeviceProfile,
    ) -> Result<(AccountRecord, Account)> {
        let record = self
            .commit_credentials(staging_dir, credentials, profile)
            .await?;
        let dir = self.account_dir(&record.id)?;
        let account = Account::register_profile(&dir, profile).await?;
        Ok((record, account))
    }

    /// Load and verify a specific saved account by id, updating `active_id`.
    pub async fn load(&self, id: &str) -> Result<(AccountRecord, Account)> {
        let record = self
            .get(id)?
            .with_context(|| format!("account record not found: {id}"))?;
        let dir = self.account_dir(&record.id)?;
        let account = Account::load_profile(&dir, record.profile).await?;
        self.set_active(&record.id)?;
        Ok((record, account))
    }

    /// Load the currently active account (or the first saved account if none is marked active).
    pub async fn load_active(&self) -> Result<Option<(AccountRecord, Account)>> {
        let Some(record) = self.active_record()? else {
            return Ok(None);
        };
        let dir = self.account_dir(&record.id)?;
        let account = Account::load_profile(&dir, record.profile).await?;
        Ok(Some((record, account)))
    }

    /// Re-issue / refresh device certificates for an existing saved account.
    pub async fn register_existing(&self, id: &str) -> Result<(AccountRecord, Account)> {
        let record = self
            .get(id)?
            .with_context(|| format!("account record not found: {id}"))?;
        let dir = self.account_dir(&record.id)?;
        let account = Account::register_profile(&dir, record.profile).await?;
        self.set_active(&record.id)?;
        Ok((record, account))
    }

    /// Remove an account and all of its stored keys/certificates from disk.
    pub fn remove(&self, id: &str) -> Result<()> {
        let dir = self.account_dir(id)?;
        let mut index = self.load_index()?;
        let before = index.accounts.len();
        index.accounts.retain(|r| r.id != id);
        ensure!(
            index.accounts.len() < before,
            "account record not found: {id}"
        );
        if index.active_id.as_deref() == Some(id) {
            index.active_id = index.accounts.first().map(|r| r.id.clone());
        }
        self.save_index(&index)?;
        if dir.exists() {
            std::fs::remove_dir_all(&dir).context("failed to remove account directory")?;
        }
        Ok(())
    }
}

fn validate_account_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id != "."
            && id != ".."
            && !id.starts_with('.')
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid account id: {id}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_creds(uid: &str) -> Credentials {
        Credentials {
            sid: "miconnect".into(),
            user_id: uid.into(),
            c_user_id: format!("c_{uid}"),
            security: "sec".into(),
            service_token: "tok".into(),
            region: ServiceRegion::Cn,
        }
    }

    #[test]
    fn service_region_mapping_and_legacy_deserialization() {
        assert_eq!(ServiceRegion::default(), ServiceRegion::Cn);
        assert_eq!(ServiceRegion::Cn.idm_origin(), "https://idm.api.io.mi.com");
        assert_eq!(
            ServiceRegion::Sg.idm_origin(),
            "https://sg-idm.api.io.mi.com"
        );
        assert_eq!(
            ServiceRegion::De.idm_origin(),
            "https://de-idm.api.io.mi.com"
        );
        assert_eq!(
            ServiceRegion::Ru.idm_origin(),
            "https://ru-idm.api.io.mi.com"
        );
        assert_eq!(
            ServiceRegion::I2.idm_origin(),
            "https://i2-idm.api.io.mi.com"
        );
        assert_eq!(
            ServiceRegion::Us.idm_origin(),
            "https://us-idm.api.io.mi.com"
        );
        assert_eq!(ServiceRegion::parse_slug("in"), Some(ServiceRegion::I2));
        assert_eq!(ServiceRegion::parse_slug("eu"), Some(ServiceRegion::De));
        assert_eq!(ServiceRegion::parse_slug("invalid"), None);

        // Legacy credentials.json without `region` must default cleanly to CN.
        let legacy_creds: Credentials = serde_json::from_str(
            r#"{"sid":"miconnect","user_id":"1","c_user_id":"c1","security":"s","service_token":"t"}"#,
        )
        .unwrap();
        assert_eq!(legacy_creds.region, ServiceRegion::Cn);

        // Legacy AccountRecord without `region` must default cleanly to CN.
        let legacy_rec: AccountRecord =
            serde_json::from_str(r#"{"id":"1-pc","user_id":"1","profile":"pc"}"#).unwrap();
        assert_eq!(legacy_rec.region, ServiceRegion::Cn);
    }

    #[test]
    fn device_profile_mapping() {
        assert_eq!(DeviceProfile::default(), DeviceProfile::Pc);
        assert_eq!(DeviceProfile::Pc.device_type(), 4);
        assert_eq!(DeviceProfile::OtherPc.device_type(), 21);
        assert_eq!(DeviceProfile::parse_slug("pc"), Some(DeviceProfile::Pc));
        assert_eq!(DeviceProfile::parse_slug("4"), Some(DeviceProfile::Pc));
        assert_eq!(
            DeviceProfile::parse_slug("other-pc"),
            Some(DeviceProfile::OtherPc)
        );
        assert_eq!(
            DeviceProfile::parse_slug("other_pc"),
            Some(DeviceProfile::OtherPc)
        );
        assert_eq!(
            DeviceProfile::parse_slug("21"),
            Some(DeviceProfile::OtherPc)
        );
        assert_eq!(DeviceProfile::parse_slug("invalid"), None);
    }

    #[tokio::test]
    async fn multi_account_store_coexistence_and_lifecycle() {
        let root = std::env::temp_dir().join(format!(
            "hyperclix-acct-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let store = AccountStore::new(&root);

        assert!(store.list().unwrap().is_empty());
        assert_eq!(store.active_id().unwrap(), None);

        // Same UID with BOTH PC(4) and OTHER_PC(21) coexisting
        let st1 = store.new_staging_dir().unwrap();
        let rec_pc = store
            .commit_credentials(&st1, &fake_creds("10001"), DeviceProfile::Pc)
            .await
            .unwrap();
        assert_eq!(rec_pc.id, "10001-pc");
        assert!(!st1.exists());
        assert!(
            store
                .account_dir("10001-pc")
                .unwrap()
                .join("credentials.json")
                .is_file()
        );

        let st2 = store.new_staging_dir().unwrap();
        let rec_other = store
            .commit_credentials(&st2, &fake_creds("10001"), DeviceProfile::OtherPc)
            .await
            .unwrap();
        assert_eq!(rec_other.id, "10001-other-pc");
        assert_eq!(
            store.active_id().unwrap().as_deref(),
            Some("10001-other-pc")
        );

        // Second Xiaomi UID coexisting
        let st3 = store.new_staging_dir().unwrap();
        let rec_second = store
            .commit_credentials(&st3, &fake_creds("20002"), DeviceProfile::Pc)
            .await
            .unwrap();
        assert_eq!(rec_second.id, "20002-pc");
        assert_eq!(store.list().unwrap().len(), 3);

        // Re-committing same (uid, profile) updates in place without duplicating
        let st4 = store.new_staging_dir().unwrap();
        store
            .commit_credentials(&st4, &fake_creds("10001"), DeviceProfile::Pc)
            .await
            .unwrap();
        assert_eq!(store.list().unwrap().len(), 3);
        assert_eq!(store.active_id().unwrap().as_deref(), Some("10001-pc"));

        // Switch active and remove active -> rotates active to remaining
        store.set_active("20002-pc").unwrap();
        assert_eq!(store.active_id().unwrap().as_deref(), Some("20002-pc"));
        store.remove("20002-pc").unwrap();
        assert_eq!(store.list().unwrap().len(), 2);
        assert_eq!(store.active_id().unwrap().as_deref(), Some("10001-pc"));
        assert!(!root.join("20002-pc").exists());

        // Path traversal rejected
        assert!(store.account_dir("../escape").is_err());
        assert!(store.account_dir(".staging").is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
