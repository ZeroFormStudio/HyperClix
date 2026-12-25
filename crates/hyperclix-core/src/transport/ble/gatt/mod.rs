//! Direct unprivileged L2CAP ATT (`CID=4`) BLE GATT client for Lyra.
//!
//! Bypasses `org.bluez.Device1.Connect()` completely so BlueZ never probes
//! unrelated protected Android GATT profiles or triggers Bluetooth SMP pairing.
//! The Lyra GATT write characteristic and CCCD do not require link-layer
//! encryption or bonding, and expect ATT Exchange MTU *before* enabling the
//! notification CCCD.

mod att;
mod channel;
mod l2cap;

pub(crate) use channel::BleChannel;
pub use l2cap::is_ble_unreachable;
