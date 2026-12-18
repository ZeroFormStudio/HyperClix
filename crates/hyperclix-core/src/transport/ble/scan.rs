use crate::{Result, identity::Account};
use anyhow::{Context, ensure};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::watch, task::JoinHandle};
use zbus::{
    Connection, MatchRule, MessageStream, Proxy,
    message::Type,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value},
};

type Properties = HashMap<String, OwnedValue>;

async fn proxy<'a>(
    bus: &'a Connection,
    service: &'static str,
    path: &'a str,
    interface: &'static str,
) -> zbus::Result<Proxy<'a>> {
    Proxy::new(bus, service, path, interface).await
}

fn prop_string(properties: &Properties, key: &str) -> Option<String> {
    properties
        .get(key)
        .and_then(|value| <&str>::try_from(value).ok())
        .map(str::to_owned)
}

const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const FCC0: &str = "0000fcc0-0000-1000-8000-00805f9b34fb";
const FC66: &str = "0000fc66-0000-1000-8000-00805f9b34fb";
type Interfaces = std::collections::HashMap<String, Properties>;
type Objects = std::collections::HashMap<OwnedObjectPath, Interfaces>;

#[derive(Clone, Debug)]
pub struct NearbyOptions {
    /// BlueZ adapter name, for example hci0. None selects a powered adapter.
    pub adapter: Option<String>,
    pub duration: Duration,
}
impl Default for NearbyOptions {
    fn default() -> Self {
        Self {
            adapter: None,
            duration: Duration::from_secs(8),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Advertisement {
    pub flags: u16,
    pub device_type: u8,
    pub advertising_id: u32,
    pub same_account: Option<bool>,
    pub name: Option<String>,
    pub records: Vec<(u8, Vec<u8>)>,
}
impl Advertisement {
    pub(crate) fn empty() -> Self {
        Self {
            flags: 0,
            device_type: 1,
            advertising_id: 0,
            same_account: None,
            name: None,
            records: Vec::new(),
        }
    }

    // Parse Lyra BLE service-data TLV header (flags, account filter, records).
    fn parse(data: &[u8], account_filter: [u8; 2]) -> Result<Self> {
        ensure!(
            data.len() >= 7,
            "Lyra BLE advertisement header is incomplete"
        );
        let flags = u16::from_be_bytes([data[0], data[1]]);
        let mut position = 7;
        let same_account = if flags & 1 != 0 {
            ensure!(
                data.len() >= position + 2,
                "Lyra BLE account filter is incomplete"
            );
            let same = data[position..position + 2] == account_filter;
            position += 2;
            Some(same)
        } else {
            None
        };
        for (flag, length) in [(2, 2), (4, 3)] {
            if flags & flag != 0 {
                position += length;
            }
        }
        ensure!(
            position <= data.len(),
            "Lyra BLE account filters are incomplete"
        );
        let mut records = Vec::new();
        let mut name = None;
        while position < data.len() {
            let head = data[position];
            position += 1;
            let (kind, length) = if head < 0xa0 {
                (head >> 4, usize::from(head & 15))
            } else {
                let length = *data
                    .get(position)
                    .context("Lyra BLE record length is missing")?;
                position += 1;
                (
                    head,
                    usize::from(if flags & 0x100 != 0 {
                        length
                    } else {
                        length >> 4
                    }),
                )
            };
            let value = data
                .get(position..position + length)
                .context("Lyra BLE record is incomplete")?;
            if kind == 2 {
                name = decode_truncated_utf8(value);
            }
            records.push((kind, value.to_vec()));
            position += length;
        }
        Ok(Self {
            flags,
            device_type: data[2],
            advertising_id: u32::from_be_bytes(data[3..7].try_into().unwrap()),
            same_account,
            name,
            records,
        })
    }
}

#[derive(Clone, Debug)]
pub struct BleDevice {
    /// Private local BlueZ object path; this is not a Wi-Fi Direct address.
    pub path: String,
    pub adapter_address: String,
    pub adapter_address_type: String,
    pub address: String,
    pub address_type: String,
    pub paired: bool,
    pub name: String,
    pub rssi: Option<i16>,
    pub advertisement: Advertisement,
}

impl BleDevice {
    /// Construct a minimal `BleDevice` for direct L2CAP ATT connect by MAC address
    /// when no prior scan record is cached.
    pub fn from_address(address: impl Into<String>, address_type: impl Into<String>) -> Self {
        let address = address.into().trim().to_ascii_uppercase();
        let name = address.clone();
        Self {
            path: String::new(),
            adapter_address: String::new(),
            adapter_address_type: "public".into(),
            address,
            address_type: address_type.into(),
            paired: false,
            name,
            rssi: None,
            advertisement: Advertisement::empty(),
        }
    }
}

pub struct NearbyScanner {
    devices: watch::Receiver<Vec<BleDevice>>,
    cached: Arc<std::sync::Mutex<Vec<BleDevice>>>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<Result<()>>>,
}
impl NearbyScanner {
    /// Query BlueZ's cached `org.bluez.Device1` objects via D-Bus without starting
    /// an active LE scan. Useful for fast one-click reconnect after daemon restart
    /// while preserving the device's `AddressType` (`public`/`random`) and adapter info.
    pub async fn lookup_bluez_device(
        account: &Account,
        address: &str,
    ) -> Result<Option<BleDevice>> {
        let bus = Connection::system()
            .await
            .context("connect BlueZ system bus")?;
        let manager = proxy(&bus, BLUEZ, "/", "org.freedesktop.DBus.ObjectManager").await?;
        let objects: Objects = manager.call("GetManagedObjects", &()).await?;
        let account_filter: [u8; 2] = Sha256::digest(account.uid.as_bytes())[..2]
            .try_into()
            .unwrap();
        lookup_bluez_device_in_objects(&objects, account_filter, address)
    }

    pub async fn start(account: &Account, options: NearbyOptions) -> Result<Self> {
        let bus = Connection::system()
            .await
            .context("connect BlueZ system bus")?;
        let manager = proxy(&bus, BLUEZ, "/", "org.freedesktop.DBus.ObjectManager").await?;
        let mut objects: Objects = manager.call("GetManagedObjects", &()).await?;
        let (adapter_path, adapter_address, adapter_address_type) = objects
            .iter()
            .find_map(|(path, interfaces)| {
                let properties = interfaces.get(ADAPTER)?;
                let selected = options
                    .adapter
                    .as_ref()
                    .is_none_or(|name| path.as_str().rsplit('/').next() == Some(name.as_str()));
                let powered = properties
                    .get("Powered")
                    .and_then(|v| bool::try_from(v).ok())
                    .unwrap_or(false);
                (selected && powered).then(|| {
                    (
                        path.to_string(),
                        prop_string(properties, "Address").unwrap_or_default(),
                        prop_string(properties, "AddressType").unwrap_or_else(|| "public".into()),
                    )
                })
            })
            .context("no powered BlueZ Bluetooth adapter found")?;
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(BLUEZ)?
            .path_namespace("/")?
            .build();
        let mut signals = MessageStream::for_match_rule(rule, &bus, Some(64)).await?;
        let adapter = proxy(&bus, BLUEZ, &adapter_path, ADAPTER).await?;
        let filter = std::collections::HashMap::from([
            ("Transport", Value::from("le")),
            ("DuplicateData", Value::from(true)),
        ]);
        let _: () = adapter.call("SetDiscoveryFilter", &(filter,)).await?;
        let _: () = adapter
            .call("StartDiscovery", &())
            .await
            .context("start BlueZ LE discovery")?;
        let filter: [u8; 2] = Sha256::digest(account.uid.as_bytes())[..2]
            .try_into()
            .unwrap();
        let (updates, devices) = watch::channel(Vec::new());
        let cached_store = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cached_sink = cached_store.clone();
        let (stop, mut stopped) = watch::channel(false);
        tracing::info!("[nearby] BlueZ Lyra LE discovery started");
        drop(adapter);
        drop(manager);
        let task = tokio::spawn(async move {
            let mut seen = BTreeSet::new();
            let mut discovered: BTreeMap<String, BleDevice> = BTreeMap::new();
            let mut device_events = 0u64;
            let mut service_data_events = 0u64;
            let deadline = tokio::time::sleep(options.duration);
            tokio::pin!(deadline);
            let result: Result<()> = async {
                loop {
                    let message = tokio::select! {
                        _ = &mut deadline => break,
                        _ = stopped.changed() => break,
                        message = signals.next() => message.context("BlueZ signal stream closed")??,
                    };
                    let header = message.header();
                    match header.member().map(|m| m.as_str()) {
                        Some("InterfacesAdded") => {
                            let (path, interfaces): (OwnedObjectPath, Interfaces) =
                                message.body().deserialize()?;
                            if interfaces.contains_key(DEVICE) {
                                device_events += 1;
                                if interfaces
                                    .get(DEVICE)
                                    .is_some_and(|p| p.contains_key("ServiceData"))
                                {
                                    service_data_events += 1;
                                }
                                seen.insert(path.to_string());
                            }
                            let entry = objects.entry(path).or_default();
                            for (iface, props) in interfaces {
                                merge_device_properties(entry.entry(iface).or_default(), props);
                            }
                        }
                        Some("InterfacesRemoved") => {
                            let (path, interfaces): (OwnedObjectPath, Vec<String>) =
                                message.body().deserialize()?;
                            if let Some(current) = objects.get_mut(&path) {
                                for name in interfaces {
                                    current.remove(&name);
                                    if name == DEVICE {
                                        seen.remove(path.as_str());
                                    }
                                }
                            }
                        }
                        Some("PropertiesChanged") => {
                            let (interface, changed, invalidated): (
                                String,
                                Properties,
                                Vec<String>,
                            ) = message.body().deserialize()?;
                            if interface != DEVICE {
                                continue;
                            }
                            device_events += 1;
                            if changed.contains_key("ServiceData") {
                                service_data_events += 1;
                            }
                            if let Some(path) = header.path() {
                                if changed.contains_key("ServiceData")
                                    || changed.contains_key("RSSI")
                                    || changed.contains_key("TxPower")
                                    || changed.contains_key("AdvertisingFlags")
                                    || changed.contains_key("ManufacturerData")
                                {
                                    seen.insert(path.to_string());
                                }
                                let properties = objects
                                    .entry(path.to_owned().into())
                                    .or_default()
                                    .entry(interface)
                                    .or_default();
                                merge_device_properties(properties, changed);
                                for key in invalidated {
                                    if key != "ServiceData" {
                                        properties.remove(&key);
                                    }
                                }
                            }
                        }
                        _ => continue,
                    }
                    let (current, _) = snapshot(
                        &objects,
                        &seen,
                        filter,
                        &adapter_address,
                        &adapter_address_type,
                    );
                    for device in current {
                        discovered.insert(device.path.clone(), device);
                    }
                    updates.send_replace(discovered.values().cloned().collect());
                }
                Ok(())
            }
            .await;
            let adapter = proxy(&bus, BLUEZ, &adapter_path, ADAPTER).await?;
            let stopped: zbus::Result<()> = adapter.call("StopDiscovery", &()).await;
            let cached_paths = objects.keys().map(|path| path.to_string()).collect();
            let (cached, cached_fcc0_decode_failures) = snapshot(
                &objects,
                &cached_paths,
                filter,
                &adapter_address,
                &adapter_address_type,
            );
            *cached_sink.lock().unwrap() = cached.clone();
            let fresh_same_account = updates
                .borrow()
                .iter()
                .filter(|device| device.advertisement.same_account == Some(true))
                .count();
            let cached_same_account = cached
                .iter()
                .filter(|device| device.advertisement.same_account == Some(true))
                .count();
            tracing::info!(
                "[nearby] BlueZ discovery finished: devices={}, device_events={device_events}, service_data_events={service_data_events}, seen={}, cached_lyra={}, fresh_same_account={fresh_same_account}, cached_same_account={cached_same_account}, cached_fcc0_decode_failures={cached_fcc0_decode_failures}",
                updates.borrow().len(),
                seen.len(),
                cached.len()
            );
            result?;
            stopped.context("stop own BlueZ discovery session")?;
            Ok(())
        });
        Ok(Self {
            devices,
            cached: cached_store,
            stop,
            task: Some(task),
        })
    }
    pub fn subscribe(&self) -> watch::Receiver<Vec<BleDevice>> {
        self.devices.clone()
    }
    pub fn devices(&self) -> Vec<BleDevice> {
        self.devices.borrow().clone()
    }
    /// BlueZ-cached devices, including phones that are no longer advertising.
    pub fn cached_devices(&self) -> Vec<BleDevice> {
        self.cached.lock().unwrap().clone()
    }
    pub async fn wait(&mut self) -> Result<Vec<BleDevice>> {
        if let Some(task) = self.task.take() {
            task.await??;
        }
        Ok(self.devices())
    }
    pub async fn close(mut self) -> Result<()> {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            task.await??;
        }
        Ok(())
    }
}
impl Drop for NearbyScanner {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

/// Merge BlueZ `Device1` properties while preserving previously seen UUID keys
/// inside `ServiceData`. A paired phone (resolved via IRK onto one BlueZ object)
/// rotates concurrent advertising sets (e.g. `0000fcc0` Lyra and `0000fdaa`),
/// so replacing `ServiceData` wholesale would wipe out `0000fcc0`.
fn merge_device_properties(target: &mut Properties, incoming: Properties) {
    for (key, value) in incoming {
        if key == "ServiceData"
            && let Some(existing) = target.get("ServiceData").and_then(|v| v.try_clone().ok())
            && let Ok(mut merged) =
                std::collections::HashMap::<String, OwnedValue>::try_from(existing)
            && let Ok(cloned) = value.try_clone()
            && let Ok(extra) = std::collections::HashMap::<String, OwnedValue>::try_from(cloned)
        {
            merged.extend(extra);
            if let Ok(combined) = OwnedValue::try_from(Value::from(merged)) {
                target.insert(key, combined);
                continue;
            }
        }
        target.insert(key, value);
    }
}

fn decode_truncated_utf8(bytes: &[u8]) -> Option<String> {
    let valid = match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) if err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()?
        }
        Err(_) => return None,
    };
    let trimmed = valid.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn is_mac_like_name(name: &str) -> bool {
    let parts: Vec<&str> = name.split([':', '-']).collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn resolve_ble_device_name(
    adv_name: Option<&str>,
    bluez_name: Option<&str>,
    fallback: &str,
) -> String {
    let adv = adv_name.map(str::trim).filter(|s| !s.is_empty());
    let bluez = bluez_name
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_mac_like_name(s));
    match (adv, bluez) {
        (Some(a), Some(b)) if b.starts_with(a) && b.len() > a.len() => b.to_owned(),
        (Some(a), _) => a.to_owned(),
        (None, Some(b)) => b.to_owned(),
        (None, None) => fallback.to_owned(),
    }
}

fn snapshot(
    objects: &Objects,
    seen: &BTreeSet<String>,
    account_filter: [u8; 2],
    adapter_address: &str,
    adapter_address_type: &str,
) -> (Vec<BleDevice>, usize) {
    let mut devices = BTreeMap::new();
    let mut fcc0_decode_failures = 0;
    for (path, interfaces) in objects {
        if !seen.contains(path.as_str()) {
            continue;
        }
        let Some(properties) = interfaces.get(DEVICE) else {
            continue;
        };
        let Some(value) = properties.get("ServiceData") else {
            continue;
        };
        let Ok(value) = value.try_clone() else {
            continue;
        };
        let Ok(services) = std::collections::HashMap::<String, OwnedValue>::try_from(value) else {
            continue;
        };
        for (uuid, value) in services {
            if uuid != FCC0 && uuid != FC66 {
                continue;
            }
            let Ok(bytes) = Vec::<u8>::try_from(value) else {
                fcc0_decode_failures += usize::from(uuid == FCC0);
                continue;
            };
            let Ok(advertisement) = Advertisement::parse(&bytes, account_filter) else {
                fcc0_decode_failures += usize::from(uuid == FCC0);
                continue;
            };
            let Some(address) = prop_string(properties, "Address") else {
                continue;
            };
            let name = resolve_ble_device_name(
                advertisement.name.as_deref(),
                prop_string(properties, "Name").as_deref(),
                "Xiaomi Device",
            );
            let paired = properties
                .get("Paired")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false);
            devices.insert(
                path.to_string(),
                BleDevice {
                    path: path.to_string(),
                    adapter_address: adapter_address.to_owned(),
                    adapter_address_type: adapter_address_type.to_owned(),
                    address,
                    address_type: prop_string(properties, "AddressType").unwrap_or_default(),
                    paired,
                    name,
                    rssi: properties.get("RSSI").and_then(|v| i16::try_from(v).ok()),
                    advertisement,
                },
            );
        }
    }
    (devices.into_values().collect(), fcc0_decode_failures)
}

fn parse_service_data_advertisement(
    properties: &Properties,
    account_filter: [u8; 2],
) -> Option<Advertisement> {
    let value = properties.get("ServiceData")?.try_clone().ok()?;
    let services = std::collections::HashMap::<String, OwnedValue>::try_from(value).ok()?;
    for (uuid, value) in services {
        if uuid != FCC0 && uuid != FC66 {
            continue;
        }
        let Ok(bytes) = Vec::<u8>::try_from(value) else {
            continue;
        };
        if let Ok(adv) = Advertisement::parse(&bytes, account_filter) {
            return Some(adv);
        }
    }
    None
}

fn lookup_bluez_device_in_objects(
    objects: &Objects,
    account_filter: [u8; 2],
    address: &str,
) -> Result<Option<BleDevice>> {
    let mut adapters: BTreeMap<String, (String, String, bool)> = BTreeMap::new();
    for (path, interfaces) in objects {
        let Some(properties) = interfaces.get(ADAPTER) else {
            continue;
        };
        let powered = properties
            .get("Powered")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let addr = prop_string(properties, "Address").unwrap_or_default();
        let addr_type = prop_string(properties, "AddressType").unwrap_or_else(|| "public".into());
        adapters.insert(path.to_string(), (addr, addr_type, powered));
    }
    let (adapter_path, adapter_address, adapter_address_type) = adapters
        .iter()
        .find_map(|(path, (addr, addr_type, powered))| {
            powered.then(|| (path.clone(), addr.clone(), addr_type.clone()))
        })
        .context("no powered BlueZ Bluetooth adapter found")?;
    let adapter_prefix = format!("{adapter_path}/");
    let target = address.trim();
    let mut fallback: Option<(bool, BleDevice)> = None;
    for (path, interfaces) in objects {
        let Some(properties) = interfaces.get(DEVICE) else {
            continue;
        };
        let Some(dev_addr) = prop_string(properties, "Address") else {
            continue;
        };
        if !dev_addr.eq_ignore_ascii_case(target) {
            continue;
        }
        let advertisement = parse_service_data_advertisement(properties, account_filter)
            .unwrap_or_else(Advertisement::empty);
        let name = resolve_ble_device_name(
            advertisement.name.as_deref(),
            prop_string(properties, "Name").as_deref(),
            &dev_addr,
        );
        let paired = properties
            .get("Paired")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let on_selected = path.as_str().starts_with(&adapter_prefix);
        let (dev_adapter_address, dev_adapter_address_type, parent_powered) = if on_selected {
            (adapter_address.clone(), adapter_address_type.clone(), true)
        } else {
            let parent_path = properties
                .get("Adapter")
                .and_then(|v| <&ObjectPath<'_>>::try_from(v).ok())
                .map(|p| p.to_string())
                .or_else(|| {
                    path.as_str()
                        .rsplit_once('/')
                        .map(|(parent, _)| parent.to_owned())
                });
            parent_path
                .and_then(|parent| adapters.get(&parent))
                .cloned()
                .unwrap_or_else(|| (String::new(), "public".into(), false))
        };
        let device = BleDevice {
            path: path.to_string(),
            adapter_address: dev_adapter_address,
            adapter_address_type: dev_adapter_address_type,
            address: dev_addr,
            address_type: prop_string(properties, "AddressType").unwrap_or_default(),
            paired,
            name,
            rssi: properties.get("RSSI").and_then(|v| i16::try_from(v).ok()),
            advertisement,
        };
        if on_selected {
            return Ok(Some(device));
        }
        if fallback
            .as_ref()
            .is_none_or(|(powered, _)| !powered && parent_powered)
        {
            fallback = Some((parent_powered, device));
        }
    }
    Ok(fallback.map(|(_, device)| device))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ble_device_from_address_normalizes_and_sets_defaults() {
        let dev = BleDevice::from_address("  aa:bb:cc:dd:ee:ff ", "random");
        assert_eq!(dev.address, "AA:BB:CC:DD:EE:FF");
        assert_eq!(dev.name, "AA:BB:CC:DD:EE:FF");
        assert_eq!(dev.address_type, "random");
        assert_eq!(dev.advertisement.device_type, 1);
        assert_eq!(dev.advertisement.same_account, None);
        assert!(!dev.paired);
    }

    #[test]
    fn lookup_bluez_device_uses_slash_boundary_and_parent_adapter_mac_on_fallback() {
        let mut objects: Objects = Objects::new();

        let mut hci1_props = Properties::new();
        hci1_props.insert("Powered".into(), OwnedValue::from(true));
        hci1_props.insert(
            "Address".into(),
            OwnedValue::try_from(Value::from("11:11:11:11:11:11")).unwrap(),
        );
        hci1_props.insert(
            "AddressType".into(),
            OwnedValue::try_from(Value::from("public")).unwrap(),
        );
        objects.insert(
            OwnedObjectPath::try_from("/org/bluez/hci1").unwrap(),
            HashMap::from([(ADAPTER.to_owned(), hci1_props)]),
        );

        let mut hci10_props = Properties::new();
        hci10_props.insert("Powered".into(), OwnedValue::from(false));
        hci10_props.insert(
            "Address".into(),
            OwnedValue::try_from(Value::from("22:22:22:22:22:22")).unwrap(),
        );
        hci10_props.insert(
            "AddressType".into(),
            OwnedValue::try_from(Value::from("random")).unwrap(),
        );
        objects.insert(
            OwnedObjectPath::try_from("/org/bluez/hci10").unwrap(),
            HashMap::from([(ADAPTER.to_owned(), hci10_props)]),
        );

        let mut dev_props = Properties::new();
        dev_props.insert(
            "Address".into(),
            OwnedValue::try_from(Value::from("AA:BB:CC:DD:EE:FF")).unwrap(),
        );
        dev_props.insert(
            "AddressType".into(),
            OwnedValue::try_from(Value::from("random")).unwrap(),
        );
        objects.insert(
            OwnedObjectPath::try_from("/org/bluez/hci10/dev_AA_BB_CC_DD_EE_FF").unwrap(),
            HashMap::from([(DEVICE.to_owned(), dev_props)]),
        );

        // /org/bluez/hci1 must NOT prefix-match /org/bluez/hci10/dev_..., and the
        // fallback must carry hci10's actual adapter MAC and address type.
        let found = lookup_bluez_device_in_objects(&objects, [0, 0], "aa:bb:cc:dd:ee:ff")
            .unwrap()
            .expect("fallback device should be returned");
        assert_eq!(found.path, "/org/bluez/hci10/dev_AA_BB_CC_DD_EE_FF");
        assert_eq!(found.adapter_address, "22:22:22:22:22:22");
        assert_eq!(found.adapter_address_type, "random");
    }

    #[test]
    fn ble_name_truncation_preserves_valid_utf8_and_prefers_full_bluez_name() {
        // "Test.的Phone" cut mid-UTF-8 after first byte of '的' (0xE7 0x9A 0x84)
        let truncated_mid_cjk = b"Test.\xe7";
        assert_eq!(
            decode_truncated_utf8(truncated_mid_cjk).as_deref(),
            Some("Test.")
        );

        // Only incomplete bytes returns None instead of U+FFFD replacement char
        assert_eq!(decode_truncated_utf8(b"\xe7\x9a"), None);

        // 15-byte TLV truncation: "Test.的Phone 14" (16B) -> "Test.的Phone 1" (15B)
        let truncated_15 = "Test.的Phone 1";
        assert_eq!(
            resolve_ble_device_name(Some(truncated_15), Some("Test.的Phone 14"), "Phone"),
            "Test.的Phone 14"
        );
        // MAC-like BlueZ name must not replace a real BLE advertisement name
        assert_eq!(
            resolve_ble_device_name(Some(truncated_15), Some("AA-BB-CC-DD-EE-FF"), "Phone"),
            "Test.的Phone 1"
        );
    }
}
