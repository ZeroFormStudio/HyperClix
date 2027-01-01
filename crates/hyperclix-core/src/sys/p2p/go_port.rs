//! Match a Windows GO port before checking whether its IPv4 address is ready.
use anyhow::{Result, ensure};
use netdev::Interface;

fn base_description(description: &str) -> &str {
    let description = description.trim_end();
    if let Some((base, suffix)) = description.rsplit_once(" #")
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        return base.trim_end();
    }
    description
}

/// WDI uses a Wi-Fi Direct label. WiFiCx can reuse the station's model name with a port suffix.
fn matches_description(station: &str, port: &Interface) -> bool {
    const WFD: &[u8] = b"Wi-Fi Direct";
    let description = port.description.as_deref().unwrap_or_default();
    (!station.is_empty() && base_description(description).eq_ignore_ascii_case(station))
        || description
            .as_bytes()
            .windows(WFD.len())
            .any(|s| s.eq_ignore_ascii_case(WFD))
}

/// A readable, different SSID rules out a port. Only an unavailable SSID permits
/// description matching, and a unique exact match wins regardless of enumeration order.
pub(super) fn select<'a>(
    station_description: &str,
    ports: impl IntoIterator<Item = (&'a Interface, Option<bool>)>,
) -> Result<Option<&'a Interface>> {
    let station = base_description(station_description);
    let mut exact = None;
    let mut fallback = None;
    let mut ambiguous = false;
    for (port, ssid_matches) in ports {
        match ssid_matches {
            Some(true) => {
                ensure!(
                    exact.is_none(),
                    "multiple Wi-Fi Direct ports match the published SSID"
                );
                exact = Some(port);
            }
            None if exact.is_none() && matches_description(station, port) => {
                ambiguous |= fallback.replace(port).is_some();
            }
            _ => {}
        }
    }
    ensure!(
        exact.is_some() || !ambiguous,
        "ambiguous Wi-Fi Direct GO port descriptions"
    );
    Ok(exact.or(fallback))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(description: &str) -> Interface {
        Interface {
            description: Some(description.into()),
            ..Interface::dummy()
        }
    }

    #[test]
    fn matches_wdi_and_only_the_same_wificx_model_without_an_ssid() {
        let model = "Wireless Adapter";
        for name in [
            "Microsoft Wi-Fi Direct Virtual Adapter #2",
            "Wireless Adapter",
            "wireless adapter #12",
        ] {
            let p = port(name);
            assert_eq!(
                select("Wireless Adapter #3", [(&p, None)]).unwrap(),
                Some(&p)
            );
            assert_eq!(select(model, [(&p, Some(false))]).unwrap(), None);
        }
        for name in [
            "Wireless Adapter Plus",
            "Wireless Adapter #",
            "Wireless Adapter #802.11n",
            "",
        ] {
            assert_eq!(select(model, [(&port(name), None)]).unwrap(), None);
        }
        assert_eq!(select("", [(&port(""), None)]).unwrap(), None);
    }

    #[test]
    fn exact_ssid_wins_over_ambiguous_descriptions_in_either_order() {
        let a = port("Radio #2");
        let b = port("Radio #3");
        let go = port("Other description");
        let ports = [(&a, None), (&b, None), (&go, Some(true))];
        assert_eq!(select("Radio", ports).unwrap(), Some(&go));
        assert_eq!(select("Radio", ports.into_iter().rev()).unwrap(), Some(&go));
        assert!(select("Radio", [(&a, None), (&b, None)]).is_err());
        assert!(select("Radio", [(&a, Some(true)), (&b, Some(true))]).is_err());
    }
}
