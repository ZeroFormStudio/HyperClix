//! Shared embedded i18n lookup for `hyperclixd` (system tray & desktop notifications),
//! compiled directly from `ui/src/locales/*.json` via `build.rs`.
use std::{collections::BTreeMap, sync::OnceLock};

mod embedded_locales {
    include!(concat!(env!("OUT_DIR"), "/tray_locales.rs"));
}

type LocaleTable = BTreeMap<String, BTreeMap<String, String>>;

fn daemon_locales() -> &'static LocaleTable {
    static TABLE: OnceLock<LocaleTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = LocaleTable::new();
        for &(code, raw) in embedded_locales::LOCALE_FILES {
            let Ok(serde_json::Value::Object(map)) = serde_json::from_str(raw) else {
                continue;
            };
            let mut filtered = BTreeMap::new();
            for (k, v) in map {
                if (k.starts_with("tray.") || k.starts_with("notify."))
                    && let serde_json::Value::String(s) = v
                {
                    filtered.insert(k, s);
                }
            }
            if !filtered.is_empty() {
                table.insert(code.to_owned(), filtered);
            }
        }
        table
    })
}

fn system_locale_tag() -> String {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case("C")
                && !trimmed.eq_ignore_ascii_case("POSIX")
            {
                let base = trimmed.split(['.', '@']).next().unwrap_or(trimmed);
                return base.replace('_', "-");
            }
        }
    }
    "en-US".to_owned()
}

pub(crate) fn resolve_locale(pref: &str) -> String {
    let table = daemon_locales();
    let trimmed = pref.trim();
    let raw = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        system_locale_tag()
    } else {
        trimmed.replace('_', "-")
    };
    let lower = raw.to_ascii_lowercase();
    if let Some(exact) = table.keys().find(|k| k.to_ascii_lowercase() == lower) {
        return exact.clone();
    }
    let primary = lower.split('-').next().unwrap_or(&lower);
    if let Some(prefix) = table
        .keys()
        .find(|k| k.to_ascii_lowercase().split('-').next() == Some(primary))
    {
        return prefix.clone();
    }
    if table.contains_key("en-US") {
        "en-US".to_owned()
    } else {
        table
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| "en-US".to_owned())
    }
}

pub(crate) fn translate<'a>(locale: &str, key: &'a str) -> &'a str {
    let table = daemon_locales();
    if let Some(val) = table.get(locale).and_then(|m| m.get(key)) {
        return val.as_str();
    }
    if let Some(val) = table.get("en-US").and_then(|m| m.get(key)) {
        return val.as_str();
    }
    key
}

pub(crate) fn format(locale: &str, key: &str, params: &[(&str, &str)]) -> String {
    let mut text = translate(locale, key).to_owned();
    for (name, value) in params {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_daemon_locales_resolve_and_lookup_all_keys() {
        assert_eq!(resolve_locale("en-US"), "en-US");
        assert_eq!(resolve_locale("zh-CN"), "zh-CN");
        assert_eq!(resolve_locale("zh_TW"), "zh-CN");
        assert_eq!(resolve_locale("xx-YY"), "en-US");

        for key in [
            "tray.lan",
            "tray.bluetooth",
            "tray.connected",
            "tray.phone",
            "tray.notConnected",
            "tray.openApp",
            "tray.autoConnectLast",
            "tray.mirrorScreen",
            "tray.clipboardSync",
            "tray.appRelay",
            "tray.openReceived",
            "tray.disconnect",
            "tray.quitDaemon",
            "notify.fileReceivedTitle",
            "notify.fileReceivedSingle",
            "notify.filesReceivedTitle",
            "notify.filesReceivedMulti",
            "notify.openDir",
            "notify.openFile",
        ] {
            assert_ne!(translate("en-US", key), key);
            assert_ne!(translate("zh-CN", key), key);
        }
        assert_eq!(translate("en-US", "tray.openApp"), "Open HyperClix");
        assert_eq!(
            format(
                "en-US",
                "notify.fileReceivedSingle",
                &[("name", "a.jpg"), ("size", "1.50 KB")],
            ),
            "a.jpg (1.50 KB)"
        );
    }
}
