//! Windows WLAN API station lookup and Wi-Fi Direct concurrency probe (`Win32_NetworkManagement_WiFi`).
use super::WifiConcurrencyInfo;
use std::{ffi::c_void, io, ptr};
use windows::{
    Win32::{
        Foundation::HANDLE,
        NetworkManagement::WiFi::{
            WFD_API_VERSION, WFDCloseHandle, WFDOpenHandle, WLAN_CONNECTION_ATTRIBUTES,
            WLAN_INTERFACE_INFO_LIST, WlanCloseHandle, WlanEnumInterfaces, WlanFreeMemory,
            WlanOpenHandle, WlanQueryInterface, wlan_intf_opcode_current_connection,
        },
    },
    core::GUID,
};

/// RAII wrapper around a Win32 Native Wi-Fi client handle.
pub(crate) struct WlanHandle(HANDLE);

impl WlanHandle {
    pub(crate) fn open() -> io::Result<Self> {
        let mut version = 0u32;
        let mut client = HANDLE::default();
        let rc = unsafe { WlanOpenHandle(2, None, &mut version, &mut client) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        Ok(Self(client))
    }

    fn raw(&self) -> HANDLE {
        self.0
    }

    /// SSID of the connection the WLAN service tracks for the interface addressed by GUID.
    /// Unlike `WlanEnumInterfaces`, this also reaches Wi-Fi Direct ports, which the WLAN
    /// service does not enumerate on WDI drivers.
    pub(crate) fn current_ssid(&self, guid: &GUID) -> io::Result<Vec<u8>> {
        let mut size = 0u32;
        let mut data: *mut c_void = ptr::null_mut();
        let rc = unsafe {
            WlanQueryInterface(
                self.0,
                guid,
                wlan_intf_opcode_current_connection,
                None,
                &mut size,
                &mut data,
                None,
            )
        };
        if rc != 0 || data.is_null() {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        let ssid = unsafe { &*data.cast::<WLAN_CONNECTION_ATTRIBUTES>() }
            .wlanAssociationAttributes
            .dot11Ssid;
        let bytes = ssid.ucSSID[..(ssid.uSSIDLength as usize).min(32)].to_vec();
        unsafe { WlanFreeMemory(data) };
        Ok(bytes)
    }
}

impl Drop for WlanHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = WlanCloseHandle(self.0, None);
        }
    }
}

/// Reject empty, malformed, or raw IP adapter IDs before persisting user selections.
pub fn validate_station(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id != id.trim()
        || id.contains(['/', '\\'])
        || id.chars().any(char::is_control)
        || id.parse::<std::net::IpAddr>().is_ok()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid or temporary adapter ID",
        ));
    }
    Ok(())
}

pub(crate) fn format_guid(g: &GUID) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

fn normalize_guid(id: &str) -> &str {
    id.trim().trim_matches(|c| c == '{' || c == '}')
}

fn utf16_cstr(buf: &[u16]) -> String {
    let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_owned()
}

/// Enumerate all primary physical WLAN interfaces exposed by `WlanEnumInterfaces`.
fn enum_wlan_interfaces() -> io::Result<Vec<(GUID, String)>> {
    let client = WlanHandle::open()?;
    let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = ptr::null_mut();
    let enum_rc = unsafe { WlanEnumInterfaces(client.raw(), None, &mut list_ptr) };
    if enum_rc != 0 || list_ptr.is_null() {
        return Err(io::Error::from_raw_os_error(enum_rc as i32));
    }
    let count = unsafe { (*list_ptr).dwNumberOfItems } as usize;
    let items = unsafe { std::slice::from_raw_parts((*list_ptr).InterfaceInfo.as_ptr(), count) };
    let out = items
        .iter()
        .map(|item| {
            (
                item.InterfaceGuid,
                utf16_cstr(&item.strInterfaceDescription),
            )
        })
        .collect();
    unsafe { WlanFreeMemory(list_ptr.cast()) };
    Ok(out)
}

/// Resolve the exact user-selected physical WLAN interface via the Windows WLAN API.
pub(crate) fn find_wlan_interface(adapter_id: &str) -> io::Result<(GUID, String)> {
    validate_station(adapter_id)?;
    let wanted = normalize_guid(adapter_id);
    enum_wlan_interfaces()?
        .into_iter()
        .find(|(guid, _)| normalize_guid(&format_guid(guid)).eq_ignore_ascii_case(wanted))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("selected Wi-Fi adapter `{adapter_id}` not found"),
            )
        })
}

/// Parse a `netdev` interface name (`GetAdaptersAddresses` `AdapterName`, a braced GUID).
pub(crate) fn parse_guid(name: &str) -> Option<GUID> {
    let hex = normalize_guid(name).replace('-', "");
    let mut bytes = [0u8; 16];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(GUID::from_u128(u128::from_be_bytes(bytes)))
}

fn check_wfd_service() -> Result<(), u32> {
    let mut negotiated = 0u32;
    let mut handle = HANDLE::default();
    let rc = unsafe { WFDOpenHandle(WFD_API_VERSION, &mut negotiated, &mut handle) };
    if rc != 0 {
        return Err(rc);
    }
    unsafe {
        let _ = WFDCloseHandle(handle);
    }
    Ok(())
}

pub(crate) fn is_station(id: &str) -> bool {
    find_wlan_interface(id).is_ok()
}

pub(super) fn probe_wifi_concurrency(adapter_id: &str) -> io::Result<WifiConcurrencyInfo> {
    validate_station(adapter_id)?;
    let wanted = normalize_guid(adapter_id);
    let (_, desc) = enum_wlan_interfaces()?
        .into_iter()
        .find(|(guid, _)| normalize_guid(&format_guid(guid)).eq_ignore_ascii_case(wanted))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("selected Wi-Fi adapter `{adapter_id}` not found"),
            )
        })?;
    let label = if desc.is_empty() {
        adapter_id.to_owned()
    } else {
        desc
    };

    if let Err(rc) = check_wfd_service() {
        return Ok(WifiConcurrencyInfo {
            max_managed_concurrent: 1,
            max_channels: 1,
            supports_concurrent_p2p: false,
            detail: format!(
                "{label} · Windows Wi-Fi Direct service unavailable (WFDOpenHandle error {rc})"
            ),
        });
    }

    // Wi-Fi Direct ports are created on demand and named differently by WDI and WiFiCx drivers,
    // so capability is read from the Wi-Fi Direct service, not from a virtual adapter's presence.
    Ok(WifiConcurrencyInfo {
        max_managed_concurrent: 2,
        max_channels: 2,
        supports_concurrent_p2p: true,
        detail: format!("{label} · Windows Wi-Fi Direct concurrent GO supported"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_windows_adapter_ids() {
        for bad in ["", " ", "192.168.1.1", "bad/id", "bad\\id"] {
            assert!(validate_station(bad).is_err());
        }
        assert!(validate_station("{12345678-1234-1234-1234-1234567890AB}").is_ok());
    }

    #[test]
    fn parses_interface_guids_from_adapter_names() {
        let guid = GUID::from_u128(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
        assert_eq!(parse_guid(&format_guid(&guid)), Some(guid));
        assert_eq!(
            parse_guid("00112233-4455-6677-8899-aabbccddeeff"),
            Some(guid)
        );
        for bad in [
            "",
            "{ECB3470A-E776}",
            "FlClash",
            "{ECB3470A-G776-457C-B19F-D901134D2ADA}",
        ] {
            assert_eq!(parse_guid(bad), None, "{bad}");
        }
    }

    #[test]
    fn probes_wifi_direct_concurrency_on_live_host_adapter() {
        let Ok(ifaces) = enum_wlan_interfaces() else {
            return;
        };
        let Some((guid, _)) = ifaces.first() else {
            return;
        };
        let id = format_guid(guid);
        let info = probe_wifi_concurrency(&id).expect("probe should succeed on existing WLAN");
        assert!(!info.detail.is_empty());
        if info.supports_concurrent_p2p {
            assert_eq!(info.max_managed_concurrent, 2);
            assert_eq!(info.max_channels, 2);
        }
    }
}
