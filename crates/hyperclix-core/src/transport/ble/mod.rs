//! BlueZ BLE scan and direct L2CAP ATT byte channel.
pub(crate) mod frame;
pub(crate) mod gatt;
pub(crate) mod link;
pub(crate) mod scan;

pub(crate) use gatt::BleChannel;
pub use gatt::is_ble_unreachable;
pub use link::BleLink;
pub use scan::{Advertisement, BleDevice, NearbyOptions, NearbyScanner};
