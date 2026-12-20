//! HyperClix on Linux. Feature handles own their protocol lifecycle.
//!
//! Existing account state is loaded explicitly; importing this library never
//! logs in, announces a device or connects to a phone.
//!
//! Architecture: `hyperclix-proto` (wire formats) <- `transport` (links/auth) <-
//! `session` (one phone connection) <- `features` (desktop, camera, files, ...).

mod common;
mod features;
mod identity;
mod session;
mod transport;

pub use hyperclix_ipc as ipc;
pub use hyperclix_media as media;
/// Frozen low-level wire formats. Most callers should use the feature modules.
pub use hyperclix_proto as protocol;

/// Public near-field facade. The implementation lives in `transport`.
pub mod proximity {
    pub use crate::transport::ble::{
        Advertisement, BleChannel, BleDevice, BleSender, NearbyOptions, NearbyScanner,
    };
    pub use crate::transport::upgrade::{UpgradeClient, UpgradeTarget, WifiCapabilities};
}

pub const DEFAULT_DEVICE_NAME: &str = "Linux PC";

pub use crate::common::{Error, Result, logging, paths};
pub use crate::features::{apps, calling, camera, clipboard, desktop, mishare, relay};
pub use crate::identity::{
    Account, AccountRecord, AccountStore, Credentials, DeviceProfile, QrLogin, ServiceRegion,
};
pub use crate::protocol::capabilities::CastCapabilities;
pub use crate::session::{
    Channel, ChannelEvent, ConnectOptions, LinkKind, Session, SessionEvent, SessionState,
};
pub use crate::transport::discovery;
pub use crate::transport::nl80211::{WifiConcurrencyInfo, probe_wifi_concurrency};
pub use crate::transport::upgrade::WifiCapabilities;
