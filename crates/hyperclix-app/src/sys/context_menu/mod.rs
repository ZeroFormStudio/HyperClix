//! File Explorer context-menu state, sparse package manifest generation, and OS dispatch.
pub mod protocol;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::*;

use protocol::{FORMAT_VERSION, MenuSnapshot};
use std::path::PathBuf;

/// Bare UUID used by the Windows 11 sparse `AppxManifest.xml`.
pub const CLSID_STR: &str = "8f4b5c2e-6a1d-4e9b-b3c7-2d9e4f1a8c50";

/// Braced CLSID used by classic Windows Registry shell registration.
pub const CLSID_BRACED: &str = "{8f4b5c2e-6a1d-4e9b-b3c7-2d9e4f1a8c50}";

pub const PACKAGE_NAME: &str = "ZeroForm.HyperClix.Shell";
pub const PACKAGE_PUBLISHER_UNSIGNED: &str =
    "CN=ZeroForm, OID.2.25.311729368913984317654407730594956997722=1";
pub const PACKAGE_PUBLISHER_SIGNED: &str = "CN=ZeroForm";

pub const CLASSIC_SHELL_KEY: &str = r"Software\Classes\*\shell\HyperClixSend";
pub const CLASSIC_CLSID_KEY: &str =
    r"Software\Classes\CLSID\{8f4b5c2e-6a1d-4e9b-b3c7-2d9e4f1a8c50}";

/// Live registration status of Windows Explorer context-menu integration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ContextMenuStatus {
    pub dll_available: bool,
    pub classic_registered: bool,
    pub modern_registered: bool,
    pub is_windows_11: bool,
}

impl ContextMenuStatus {
    pub fn is_enabled(&self) -> bool {
        self.classic_registered || self.modern_registered
    }
}

/// Outcome of toggling Windows Explorer context-menu integration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ToggleOutcome {
    pub status: ContextMenuStatus,
    pub modern_warning: Option<String>,
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\r' | '\n' | '\t' | '\0' => ' ',
            other => other,
        })
        .collect()
}

fn push_kv(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push('=');
    out.push_str(&sanitize(value));
    out.push('\n');
}

/// Serialize a [`MenuSnapshot`] for `HKCU\Software\ZeroForm\HyperClix\ContextMenuState`.
pub fn encode_snapshot(snap: &MenuSnapshot) -> String {
    let mut out = String::with_capacity(256);
    out.push_str(FORMAT_VERSION);
    out.push('\n');
    push_kv(&mut out, "exe", &snap.exe_path);
    push_kv(&mut out, "root_title", &snap.root_title);
    push_kv(&mut out, "open_label", &snap.open_label);
    push_kv(&mut out, "empty_label", &snap.empty_label);
    for target in &snap.targets {
        out.push_str("device=");
        out.push_str(&sanitize(&target.session_id));
        out.push('\t');
        out.push(if target.enabled { '1' } else { '0' });
        out.push('\t');
        out.push_str(&sanitize(&target.label));
        out.push('\n');
    }
    out
}

/// Decode a `COPYDATA_SEND_FILES` payload produced by [`protocol::encode_send_payload`].
pub fn decode_send_payload(bytes: &[u8]) -> Option<(String, Vec<PathBuf>)> {
    let mut parts = bytes.split(|&b| b == 0);
    let session_id = std::str::from_utf8(parts.next()?).ok()?.to_owned();
    if session_id.is_empty() {
        return None;
    }
    let mut paths = Vec::new();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        let s = std::str::from_utf8(part).ok()?;
        paths.push(PathBuf::from(s));
    }
    if paths.is_empty() {
        return None;
    }
    Some((session_id, paths))
}

/// Convert a Cargo semver string (e.g. `2.0.1` or `2.0.1-alpha.1`) into an MSIX 4-part version.
pub fn normalize_appx_version(pkg_ver: &str) -> String {
    let core = pkg_ver.split('-').next().unwrap_or(pkg_ver);
    let mut nums = core.split('.').filter_map(|p| p.parse::<u16>().ok());
    let major = nums.next().unwrap_or(1);
    let minor = nums.next().unwrap_or(0);
    let patch = nums.next().unwrap_or(0);
    let build = nums.next().unwrap_or(0);
    format!("{major}.{minor}.{patch}.{build}")
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Generate the Windows 11 sparse package `AppxManifest.xml` registering `hyperclix_shell.dll`.
pub fn build_sparse_manifest(
    version: &str,
    exe_name: &str,
    dll_name: &str,
    publisher: &str,
) -> String {
    let ver = normalize_appx_version(version);
    let exe = xml_escape(exe_name);
    let dll = xml_escape(dll_name);
    let pub_attr = xml_escape(publisher);
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Package
  xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
  xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
  xmlns:uap10="http://schemas.microsoft.com/appx/manifest/uap/windows10/10"
  xmlns:desktop4="http://schemas.microsoft.com/appx/manifest/desktop/windows10/4"
  xmlns:desktop5="http://schemas.microsoft.com/appx/manifest/desktop/windows10/5"
  xmlns:com="http://schemas.microsoft.com/appx/manifest/com/windows10"
  xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
  IgnorableNamespaces="uap uap10 desktop4 desktop5 com rescap">
  <Identity Name="{PACKAGE_NAME}" Publisher="{pub_attr}" Version="{ver}" ProcessorArchitecture="x64" />
  <Properties>
    <DisplayName>HyperClix</DisplayName>
    <PublisherDisplayName>ZeroForm</PublisherDisplayName>
    <Logo>Assets\Logo.png</Logo>
    <uap10:AllowExternalContent>true</uap10:AllowExternalContent>
  </Properties>
  <Resources>
    <Resource Language="en-us" />
  </Resources>
  <Dependencies>
    <TargetDeviceFamily Name="Windows.Desktop" MinVersion="10.0.19041.0" MaxVersionTested="10.0.26100.0" />
  </Dependencies>
  <Applications>
    <Application Id="HyperClix" Executable="{exe}" EntryPoint="Windows.FullTrustApplication">
      <uap:VisualElements
        DisplayName="HyperClix"
        Description="HyperClix"
        BackgroundColor="transparent"
        Square150x150Logo="Assets\Logo.png"
        Square44x44Logo="Assets\Logo.png"
        AppListEntry="none" />
      <Extensions>
        <desktop4:Extension Category="windows.fileExplorerContextMenus">
          <desktop4:FileExplorerContextMenus>
            <desktop5:ItemType Type="*">
              <desktop5:Verb Id="HyperClixSend" Clsid="{CLSID_STR}" />
            </desktop5:ItemType>
          </desktop4:FileExplorerContextMenus>
        </desktop4:Extension>
        <com:Extension Category="windows.comServer">
          <com:ComServer>
            <com:SurrogateServer DisplayName="HyperClix Shell Extension">
              <com:Class Id="{CLSID_STR}" Path="{dll}" ThreadingModel="STA" />
            </com:SurrogateServer>
          </com:ComServer>
        </com:Extension>
      </Extensions>
    </Application>
  </Applications>
  <Capabilities>
    <rescap:Capability Name="runFullTrust" />
  </Capabilities>
</Package>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::{
        protocol::{MenuTarget, encode_send_payload},
        *,
    };

    #[test]
    fn snapshot_round_trips_and_sanitizes_control_chars() {
        let snap = MenuSnapshot {
            exe_path: r"C:\Apps\HyperClix\hyperclix.exe".into(),
            root_title: "使用 HyperClix 发送到".into(),
            open_label: "打开 HyperClix".into(),
            empty_label: "请先连接设备".into(),
            targets: vec![
                MenuTarget {
                    session_id: "sess-1".into(),
                    label: "Xiaomi 15 Pro".into(),
                    enabled: true,
                },
                MenuTarget {
                    session_id: "sess-2".into(),
                    label: "Pad\t7\n(仅蓝牙)".into(),
                    enabled: false,
                },
            ],
        };
        let encoded = encode_snapshot(&snap);
        let decoded = MenuSnapshot::decode(&encoded).expect("decode snapshot");
        assert_eq!(decoded.exe_path, snap.exe_path);
        assert_eq!(decoded.root_title, snap.root_title);
        assert_eq!(decoded.targets.len(), 2);
        assert_eq!(decoded.targets[0], snap.targets[0]);
        assert_eq!(decoded.targets[1].label, "Pad 7 (仅蓝牙)");
        assert!(!decoded.targets[1].enabled);
    }

    #[test]
    fn send_payload_round_trips_multiple_unicode_paths() {
        let paths = vec![
            PathBuf::from(r"C:\Users\Alice\Documents\报告 2026.pdf"),
            PathBuf::from(r"D:\Photos\IMG_0001.jpg"),
        ];
        let payload = encode_send_payload("session-42", &paths);
        let (sid, decoded) = decode_send_payload(&payload).expect("decode payload");
        assert_eq!(sid, "session-42");
        assert_eq!(decoded, paths);
        assert!(decode_send_payload(b"").is_none());
        assert!(decode_send_payload(b"session-only").is_none());
    }

    #[test]
    fn builds_valid_sparse_manifest_xml() {
        assert_eq!(normalize_appx_version("2.0.1"), "2.0.1.0");
        assert_eq!(normalize_appx_version("2.1.3-rc.1"), "2.1.3.0");
        let xml = build_sparse_manifest(
            "2.0.1",
            "hyperclix.exe",
            "hyperclix_shell.dll",
            PACKAGE_PUBLISHER_UNSIGNED,
        );
        assert!(xml.contains(r#"Version="2.0.1.0""#));
        assert!(xml.contains(r#"AppListEntry="none""#));
        assert!(xml.contains("<uap10:AllowExternalContent>true</uap10:AllowExternalContent>"));
        assert!(xml.contains(&format!(r#"Clsid="{CLSID_STR}""#)));
        assert!(xml.contains(&format!(r#"Id="{CLSID_STR}" Path="hyperclix_shell.dll""#)));
    }
}
