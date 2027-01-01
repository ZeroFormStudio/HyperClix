//! Windows WLAN API station lookup and Wi-Fi Direct concurrency probe (`Win32_NetworkManagement_WiFi`).
use super::WifiConcurrencyInfo;
use std::{ffi::c_void, io, ptr};
use windows::{
    Win32::{
        Foundation::HANDLE,
        NetworkManagement::WiFi::{
            WFD_API_VERSION, WFDCloseHandle, WFDOpenHandle, WLAN_CONNECTION_ATTRIBUTES,
            WLAN_INTERFACE_INFO, WLAN_INTERFACE_INFO_LIST, WLAN_PHY_RADIO_STATE, WLAN_RADIO_STATE,
            WlanCloseHandle, WlanEnumInterfaces, WlanFreeMemory, WlanOpenHandle,
            WlanQueryInterface, dot11_radio_state_off, wlan_interface_state_not_ready,
            wlan_intf_opcode_current_connection, wlan_intf_opcode_radio_state,
        },
    },
    core::GUID,
};

pub(crate) struct WlanStation {
    pub guid: GUID,
    pub description: String,
    pub only_station: bool,
    not_ready: bool,
}

fn find_station(id: &str, stations: &[WLAN_INTERFACE_INFO]) -> io::Result<WlanStation> {
    let guid = parse_guid(id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid WLAN adapter GUID"))?;
    let selected = stations
        .iter()
        .find(|item| item.InterfaceGuid == guid)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("selected Wi-Fi adapter `{id}` not found"),
            )
        })?;
    Ok(WlanStation {
        guid,
        description: utf16_cstr(&selected.strInterfaceDescription),
        only_station: stations.len() == 1,
        not_ready: selected.isState == wlan_interface_state_not_ready,
    })
}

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

    pub(crate) fn station(&self, id: &str) -> io::Result<WlanStation> {
        let mut list: *mut WLAN_INTERFACE_INFO_LIST = ptr::null_mut();
        let rc = unsafe { WlanEnumInterfaces(self.0, None, &mut list) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        if list.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing WLAN interface list",
            ));
        }
        // InterfaceInfo is a trailing array whose actual length can be zero.
        let items = unsafe {
            std::slice::from_raw_parts(
                (&raw const (*list).InterfaceInfo).cast::<WLAN_INTERFACE_INFO>(),
                (*list).dwNumberOfItems as usize,
            )
        };
        let station = find_station(id, items);
        unsafe { WlanFreeMemory(list.cast()) };
        station
    }

    /// Some GO ports are invisible to WLAN, and location access can restrict this query.
    /// Compare the SSID in place while the WLAN allocation is still alive.
    pub(crate) fn ssid_matches(&self, guid: &GUID, expected: &[u8]) -> Option<bool> {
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
            return None;
        }
        let matches = size as usize >= size_of::<WLAN_CONNECTION_ATTRIBUTES>() && {
            let ssid = unsafe {
                &(*data.cast::<WLAN_CONNECTION_ATTRIBUTES>())
                    .wlanAssociationAttributes
                    .dot11Ssid
            };
            ssid.ucSSID.get(..ssid.uSSIDLength as usize) == Some(expected)
        };
        unsafe { WlanFreeMemory(data) };
        Some(matches)
    }

    fn is_radio_off(&self, guid: &GUID) -> bool {
        let mut size = 0u32;
        let mut data: *mut c_void = ptr::null_mut();
        let rc = unsafe {
            WlanQueryInterface(
                self.0,
                guid,
                wlan_intf_opcode_radio_state,
                None,
                &mut size,
                &mut data,
                None,
            )
        };
        if rc != 0 || data.is_null() {
            return false;
        }
        let off = (size as usize >= size_of::<u32>()).then(|| {
            let state = data.cast::<WLAN_RADIO_STATE>();
            let count = unsafe { (&raw const (*state).dwNumberOfPhys).read() } as usize;
            let header = std::mem::offset_of!(WLAN_RADIO_STATE, PhyRadioState);
            let max_fit =
                (size as usize).saturating_sub(header) / size_of::<WLAN_PHY_RADIO_STATE>();
            let len = count.min(64).min(max_fit);
            let phys = unsafe {
                std::slice::from_raw_parts(
                    (&raw const (*state).PhyRadioState).cast::<WLAN_PHY_RADIO_STATE>(),
                    len,
                )
            };
            all_phys_off(phys)
        });
        unsafe { WlanFreeMemory(data) };
        off.unwrap_or(false)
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

/// Accept an adapter GUID with or without the braces used by GetAdaptersAddresses.
pub(crate) fn parse_guid(name: &str) -> Option<GUID> {
    let raw = name
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(name);
    GUID::try_from(raw).ok()
}

fn utf16_cstr(buf: &[u16]) -> String {
    let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_owned()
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
    WlanHandle::open()
        .and_then(|client| client.station(id))
        .is_ok()
}

fn all_phys_off(phys: &[WLAN_PHY_RADIO_STATE]) -> bool {
    !phys.is_empty()
        && phys.iter().all(|phy| {
            phy.dot11SoftwareRadioState == dot11_radio_state_off
                || phy.dot11HardwareRadioState == dot11_radio_state_off
        })
}

fn assess_concurrency(
    label: &str,
    only_station: bool,
    radio_unavailable: bool,
    wfd_service: Result<(), u32>,
) -> WifiConcurrencyInfo {
    if let Err(rc) = wfd_service {
        return WifiConcurrencyInfo {
            max_managed_concurrent: 1,
            max_channels: 1,
            supports_concurrent_p2p: false,
            five_ghz_no_ir: false,
            detail: format!(
                "{label} · Windows Wi-Fi Direct service unavailable (WFDOpenHandle error {rc})"
            ),
        };
    }

    if !only_station {
        return WifiConcurrencyInfo {
            max_managed_concurrent: 1,
            max_channels: 1,
            supports_concurrent_p2p: false,
            five_ghz_no_ir: false,
            detail: format!(
                "{label} · Multiple enabled WLAN adapters detected; Windows Wi-Fi Direct cannot target a single radio"
            ),
        };
    }

    if radio_unavailable {
        return WifiConcurrencyInfo {
            max_managed_concurrent: 1,
            max_channels: 1,
            supports_concurrent_p2p: false,
            five_ghz_no_ir: false,
            detail: format!("{label} · Wi-Fi radio is turned off or not ready"),
        };
    }

    // Wi-Fi Direct ports are created on demand and named differently by WDI and WiFiCx drivers,
    // so capability is read from the Wi-Fi Direct service, not from a virtual adapter's presence.
    WifiConcurrencyInfo {
        max_managed_concurrent: 2,
        max_channels: 2,
        supports_concurrent_p2p: true,
        five_ghz_no_ir: false,
        detail: format!("{label} · Windows Wi-Fi Direct concurrent GO supported"),
    }
}

pub(super) fn probe_wifi_concurrency(adapter_id: &str) -> io::Result<WifiConcurrencyInfo> {
    let client = WlanHandle::open()?;
    let station = client.station(adapter_id)?;
    let radio_unavailable = station.not_ready || client.is_radio_off(&station.guid);
    let service = check_wfd_service();
    tracing::info!(
        model = ?station.description,
        only_station = station.only_station,
        radio_unavailable,
        wfd_service_available = service.is_ok(),
        wfd_service_error = service.err(),
        "Windows Wi-Fi Direct adapter probe"
    );
    let label = if station.description.is_empty() {
        adapter_id
    } else {
        &station.description
    };
    Ok(assess_concurrency(
        label,
        station.only_station,
        radio_unavailable,
        service,
    ))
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
        assert_eq!(
            parse_guid("{00112233-4455-6677-8899-AABBCCDDEEFF}"),
            Some(guid)
        );
        assert_eq!(
            parse_guid("00112233-4455-6677-8899-aabbccddeeff"),
            Some(guid)
        );
        for bad in [
            "",
            "{ECB3470A-E776}",
            "not-a-guid",
            "00112233-4455-6677-8899-aabbccddeeff00",
            "{00112233-4455-6677-8899-aabbccddeeff",
            "00112233445566778899aabbccddeeff",
            "{ECB3470A-G776-457C-B19F-D901134D2ADA}",
        ] {
            assert_eq!(parse_guid(bad), None, "{bad}");
        }
    }

    #[test]
    fn checks_the_selected_station_even_when_multiple_adapters_are_enabled() {
        use windows::Win32::NetworkManagement::WiFi::{
            dot11_radio_state_on, wlan_interface_state_disconnected,
        };

        let station = |id, state| WLAN_INTERFACE_INFO {
            InterfaceGuid: GUID::from_u128(id),
            isState: state,
            ..Default::default()
        };
        let id = "{00000000-0000-0000-0000-000000000002}";
        assert!(find_station(id, &[station(1, wlan_interface_state_disconnected)]).is_err());
        let sole = find_station(id, &[station(2, wlan_interface_state_disconnected)]).unwrap();
        assert!(sole.only_station);
        assert!(!sole.not_ready);
        let not_ready = find_station(id, &[station(2, wlan_interface_state_not_ready)]).unwrap();
        assert!(not_ready.not_ready);
        let selected = find_station(
            id,
            &[
                station(1, wlan_interface_state_disconnected),
                station(2, wlan_interface_state_disconnected),
            ],
        )
        .unwrap();
        assert_eq!(selected.guid, GUID::from_u128(2));
        assert!(!selected.only_station);

        assert!(!all_phys_off(&[]));
        let on = WLAN_PHY_RADIO_STATE {
            dwPhyIndex: 0,
            dot11SoftwareRadioState: dot11_radio_state_on,
            dot11HardwareRadioState: dot11_radio_state_on,
        };
        let sw_off = WLAN_PHY_RADIO_STATE {
            dot11SoftwareRadioState: dot11_radio_state_off,
            ..on
        };
        let hw_off = WLAN_PHY_RADIO_STATE {
            dot11HardwareRadioState: dot11_radio_state_off,
            ..on
        };
        assert!(!all_phys_off(&[on, sw_off]));
        assert!(all_phys_off(&[sw_off, hw_off]));

        assert!(assess_concurrency("Wi-Fi", true, false, Ok(())).supports_concurrent_p2p);
        assert!(!assess_concurrency("Wi-Fi", false, false, Ok(())).supports_concurrent_p2p);
        assert!(!assess_concurrency("Wi-Fi", true, true, Ok(())).supports_concurrent_p2p);
        assert!(!assess_concurrency("Wi-Fi", true, false, Err(50)).supports_concurrent_p2p);
    }
}
