//! Wire and registry state format shared with `hyperclix_shell.dll`.
use std::path::PathBuf;

/// Numeric CLSID of the HyperClix `IExplorerCommand` shell extension.
pub const CLSID_U128: u128 = 0x8f4b5c2e_6a1d_4e9b_b3c7_2d9e4f1a8c50;

pub const STATE_REG_SUBKEY: &str = r"Software\ZeroForm\HyperClix";
pub const STATE_REG_VALUE: &str = "ContextMenuState";

pub const INSTANCE_WINDOW_CLASS: &str = "HyperClixInstanceWindow";
pub const COPYDATA_ACTIVATE: usize = 0x4843_4143;
pub const COPYDATA_SEND_FILES: usize = 0x4843_5346;

pub const FORMAT_VERSION: &str = "v1";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MenuTarget {
    pub session_id: String,
    pub label: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MenuSnapshot {
    pub exe_path: String,
    pub root_title: String,
    pub open_label: String,
    pub empty_label: String,
    pub targets: Vec<MenuTarget>,
}

impl MenuSnapshot {
    pub fn defaults_for_locale(locale: &str) -> Self {
        let zh = locale.trim().to_ascii_lowercase().starts_with("zh");
        if zh {
            Self {
                exe_path: String::new(),
                root_title: "使用 HyperClix 发送到".into(),
                open_label: "打开 HyperClix".into(),
                empty_label: "请先连接设备".into(),
                targets: Vec::new(),
            }
        } else {
            Self {
                exe_path: String::new(),
                root_title: "Send with HyperClix to".into(),
                open_label: "Open HyperClix".into(),
                empty_label: "Connect a device first".into(),
                targets: Vec::new(),
            }
        }
    }

    pub fn decode(raw: &str) -> Option<Self> {
        let mut lines = raw.lines();
        if lines.next()?.trim() != FORMAT_VERSION {
            return None;
        }
        let mut snap = Self {
            exe_path: String::new(),
            root_title: String::new(),
            open_label: String::new(),
            empty_label: String::new(),
            targets: Vec::new(),
        };
        for line in lines {
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            match key {
                "exe" => snap.exe_path = val.to_owned(),
                "root_title" => snap.root_title = val.to_owned(),
                "open_label" => snap.open_label = val.to_owned(),
                "empty_label" => snap.empty_label = val.to_owned(),
                "device" => {
                    let mut parts = val.splitn(3, '\t');
                    if let (Some(id), Some(flag), Some(label)) =
                        (parts.next(), parts.next(), parts.next())
                        && !id.is_empty()
                        && !label.is_empty()
                    {
                        snap.targets.push(MenuTarget {
                            session_id: id.to_owned(),
                            label: label.to_owned(),
                            enabled: flag == "1",
                        });
                    }
                }
                _ => {}
            }
        }
        Some(snap)
    }
}

/// Encode a `COPYDATA_SEND_FILES` payload as NUL-delimited UTF-8 (`session_id\0path1\0path2...`).
pub fn encode_send_payload(session_id: &str, paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(session_id.as_bytes());
    for path in paths {
        out.push(0);
        out.extend_from_slice(path.to_string_lossy().as_bytes());
    }
    out
}
