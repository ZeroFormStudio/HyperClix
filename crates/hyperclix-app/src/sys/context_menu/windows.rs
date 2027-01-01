//! Windows classic (`HKCU\Software\Classes`) and Windows 11 sparse-package context-menu management.
#[cfg(test)]
use super::protocol;
#[cfg(test)]
#[path = "command.rs"]
mod command;

use super::{
    CLASSIC_CLSID_KEY, CLASSIC_SHELL_KEY, CLSID_BRACED, ContextMenuStatus, PACKAGE_NAME,
    PACKAGE_PUBLISHER_SIGNED, PACKAGE_PUBLISHER_UNSIGNED, ToggleOutcome, build_sparse_manifest,
    encode_snapshot,
    protocol::{MenuSnapshot, MenuTarget, STATE_REG_SUBKEY, STATE_REG_VALUE},
};
use crate::{TraySnapshot, i18n::Language, sys::windows::ComGuard};
use anyhow::{Context, Result, anyhow, bail};
use hyperclix_core::{LinkKind, paths};
use std::path::{Path, PathBuf};
use url::Url;
use windows::{
    Foundation::Uri,
    Management::Deployment::{AddPackageOptions, PackageManager, RegisterPackageOptions},
    Win32::{
        Foundation::ERROR_FILE_NOT_FOUND,
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE,
            REG_SZ, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegGetValueW,
            RegSetValueExW,
        },
        UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify},
    },
    core::{HSTRING, PCWSTR, h},
};

const PACKAGE_LOGO_PNG: &[u8] = include_bytes!("../../../assets/icons/128x128.png");
const DLL_NAME: &str = "hyperclix_shell.dll";
const MSIX_NAME: &str = "hyperclix_shell.msix";

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn reg_write_sz(subkey: &str, name: Option<&str>, value: &str) -> Result<()> {
    let subkey_w = wide_null(subkey);
    let mut key = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        )
    };
    status
        .ok()
        .with_context(|| format!("RegCreateKeyExW({subkey})"))?;

    let name_w = name.map(wide_null);
    let name_ptr = name_w
        .as_ref()
        .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let val_w = wide_null(value);
    let bytes = unsafe {
        std::slice::from_raw_parts(val_w.as_ptr().cast::<u8>(), std::mem::size_of_val(&*val_w))
    };
    let res = unsafe { RegSetValueExW(key, name_ptr, None, REG_SZ, Some(bytes)) };
    unsafe {
        let _ = RegCloseKey(key);
    }
    res.ok()
        .with_context(|| format!("RegSetValueExW({subkey}\\{})", name.unwrap_or("(Default)")))
}

fn reg_read_sz(root: HKEY, subkey: &str, name: Option<&str>) -> Option<String> {
    let subkey_w = wide_null(subkey);
    let name_w = name.map(wide_null);
    let name_ptr = name_w
        .as_ref()
        .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let mut bytes = 0u32;
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            name_ptr,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
    };
    if status.is_err() || bytes < 2 {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            name_ptr,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if status.is_err() {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn reg_delete_tree(subkey: &str) -> Result<()> {
    let subkey_w = wide_null(subkey);
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(subkey_w.as_ptr())) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    status
        .ok()
        .with_context(|| format!("RegDeleteTreeW({subkey})"))
}

fn notify_shell_changed() {
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
}

fn is_windows_11() -> bool {
    reg_read_sz(
        HKEY_LOCAL_MACHINE,
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
        Some("CurrentBuildNumber"),
    )
    .and_then(|s| s.trim().parse::<u32>().ok())
    .is_some_and(|build| build >= 22000)
}

fn locate_shell_dll() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    for candidate in [
        exe_dir.join(DLL_NAME),
        exe_dir.join("examples").join(DLL_NAME),
    ] {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        let installed = PathBuf::from(pf).join("HyperClix").join(DLL_NAME);
        if installed.is_file() {
            return Some(installed);
        }
    }
    None
}

fn classic_registered() -> bool {
    reg_read_sz(
        HKEY_CURRENT_USER,
        CLASSIC_SHELL_KEY,
        Some("ExplorerCommandHandler"),
    )
    .is_some_and(|v| v.eq_ignore_ascii_case(CLSID_BRACED))
}

fn find_registered_package_full_names() -> Vec<HSTRING> {
    let Ok(_com) = ComGuard::enter_mta() else {
        return Vec::new();
    };
    let Ok(pm) = PackageManager::new() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let pkg_name = HSTRING::from(PACKAGE_NAME);
    for publisher in [PACKAGE_PUBLISHER_UNSIGNED, PACKAGE_PUBLISHER_SIGNED] {
        let pub_h = HSTRING::from(publisher);
        if let Ok(pkgs) = pm.FindPackagesByUserSecurityIdNamePublisher(h!(""), &pkg_name, &pub_h) {
            for pkg in pkgs {
                if let Ok(id) = pkg.Id()
                    && let Ok(full_name) = id.FullName()
                    && !names.contains(&full_name)
                {
                    names.push(full_name);
                }
            }
        }
    }
    names
}

fn path_to_winrt_uri(path: &Path) -> Result<Uri> {
    let url = Url::from_file_path(path)
        .map_err(|()| anyhow!("invalid file URI path: {}", path.display()))?;
    Uri::CreateUri(&HSTRING::from(url.as_str())).context("Uri::CreateUri")
}

fn register_classic(dll_path: &Path) -> Result<()> {
    let dll_str = dll_path.to_string_lossy();
    let inproc = format!(r"{CLASSIC_CLSID_KEY}\InprocServer32");
    reg_write_sz(CLASSIC_CLSID_KEY, None, "HyperClix Send To")?;
    reg_write_sz(&inproc, None, &dll_str)?;
    reg_write_sz(&inproc, Some("ThreadingModel"), "Apartment")?;
    reg_write_sz(
        CLASSIC_SHELL_KEY,
        Some("ExplorerCommandHandler"),
        CLSID_BRACED,
    )?;
    reg_write_sz(CLASSIC_SHELL_KEY, Some("MultiSelectModel"), "Player")?;
    Ok(())
}

fn unregister_classic() -> Result<()> {
    reg_delete_tree(CLASSIC_SHELL_KEY)?;
    reg_delete_tree(CLASSIC_CLSID_KEY)?;
    Ok(())
}

fn register_modern(dll_path: &Path) -> Result<()> {
    let _com = ComGuard::enter_mta()?;
    let pm = PackageManager::new().context("PackageManager::new")?;
    let external_dir = dll_path
        .parent()
        .context("shell DLL has no parent directory")?;
    let external_uri = path_to_winrt_uri(external_dir)?;

    let msix_path = external_dir.join(MSIX_NAME);
    if msix_path.is_file() {
        let pkg_uri = path_to_winrt_uri(&msix_path)?;
        let opts = AddPackageOptions::new().context("AddPackageOptions::new")?;
        opts.SetExternalLocationUri(&external_uri)?;
        opts.SetAllowUnsigned(true)?;
        opts.SetForceUpdateFromAnyVersion(true)?;
        let result = pm.AddPackageByUriAsync(&pkg_uri, &opts)?.join()?;
        let hr = result.ExtendedErrorCode().unwrap_or_default();
        if hr.is_err() {
            let text = result
                .ErrorText()
                .map(|s| s.to_string())
                .unwrap_or_default();
            bail!(
                "Windows 11 sparse package registration failed (0x{:08X}): {text}",
                hr.0
            );
        }
        return Ok(());
    }

    let stage_dir = paths::cache_dir().join("shell-package");
    let assets_dir = stage_dir.join("Assets");
    std::fs::create_dir_all(&assets_dir).context("create sparse package staging directory")?;
    std::fs::write(assets_dir.join("Logo.png"), PACKAGE_LOGO_PNG)
        .context("write sparse package logo")?;

    let exe_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "hyperclix.exe".into());
    let dll_name = dll_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| DLL_NAME.into());
    let manifest_xml = build_sparse_manifest(
        env!("CARGO_PKG_VERSION"),
        &exe_name,
        &dll_name,
        PACKAGE_PUBLISHER_UNSIGNED,
    );
    let manifest_path = stage_dir.join("AppxManifest.xml");
    std::fs::write(&manifest_path, manifest_xml).context("write sparse AppxManifest.xml")?;

    let manifest_uri = path_to_winrt_uri(&manifest_path)?;
    let opts = RegisterPackageOptions::new().context("RegisterPackageOptions::new")?;
    opts.SetExternalLocationUri(&external_uri)?;
    opts.SetDeveloperMode(true)?;
    opts.SetAllowUnsigned(true)?;
    opts.SetForceUpdateFromAnyVersion(true)?;
    let result = pm.RegisterPackageByUriAsync(&manifest_uri, &opts)?.join()?;
    let hr = result.ExtendedErrorCode().unwrap_or_default();
    if hr.is_err() {
        let text = result
            .ErrorText()
            .map(|s| s.to_string())
            .unwrap_or_default();
        bail!(
            "Windows 11 sparse package registration failed (0x{:08X}): {text}",
            hr.0
        );
    }
    Ok(())
}

fn unregister_modern() -> Result<()> {
    let full_names = find_registered_package_full_names();
    if full_names.is_empty() {
        return Ok(());
    }
    let _com = ComGuard::enter_mta()?;
    let pm = PackageManager::new().context("PackageManager::new")?;
    for name in full_names {
        let _ = pm.RemovePackageAsync(&name)?.join()?;
    }
    Ok(())
}

/// Inspect current classic and Windows 11 modern context-menu registration status.
pub async fn status() -> ContextMenuStatus {
    tokio::task::spawn_blocking(status_sync)
        .await
        .unwrap_or_default()
}

fn status_sync() -> ContextMenuStatus {
    let win11 = is_windows_11();
    ContextMenuStatus {
        dll_available: locate_shell_dll().is_some(),
        classic_registered: classic_registered(),
        modern_registered: win11 && !find_registered_package_full_names().is_empty(),
        is_windows_11: win11,
    }
}

/// Register or unregister both classic and Windows 11 modern Explorer context menus.
pub async fn set_enabled(enabled: bool) -> Result<ToggleOutcome> {
    tokio::task::spawn_blocking(move || set_enabled_sync(enabled)).await?
}

fn set_enabled_sync(enabled: bool) -> Result<ToggleOutcome> {
    if !enabled {
        unregister_classic()?;
        let modern_warning = unregister_modern().err().map(|e| format!("{e:#}"));
        notify_shell_changed();
        return Ok(ToggleOutcome {
            status: status_sync(),
            modern_warning,
        });
    }

    let Some(dll_path) = locate_shell_dll() else {
        bail!("hyperclix_shell.dll was not found next to the application executable");
    };
    register_classic(&dll_path)?;
    let modern_warning = if is_windows_11() {
        register_modern(&dll_path).err().map(|e| {
            tracing::warn!("Windows 11 modern context menu registration failed: {e:#}");
            format!("{e:#}")
        })
    } else {
        None
    };
    notify_shell_changed();
    Ok(ToggleOutcome {
        status: status_sync(),
        modern_warning,
    })
}

/// Publish the current localized labels and connected device list for `hyperclix_shell.dll`.
pub async fn sync_state(snapshot: &TraySnapshot, language: Language) {
    let exe_path = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let targets = snapshot
        .sessions
        .iter()
        .map(|s| {
            let ip_link = s.link_kind != LinkKind::Ble;
            let label = if ip_link {
                s.device_name.clone()
            } else {
                format!("{} ({})", s.device_name, language.text("tray.bluetooth"))
            };
            MenuTarget {
                session_id: s.session_id.clone(),
                label,
                enabled: ip_link,
            }
        })
        .collect();
    let state = MenuSnapshot {
        exe_path,
        root_title: language.text("contextMenu.sendTo").to_owned(),
        open_label: language.text("tray.openApp").to_owned(),
        empty_label: language.text("common.connectPhoneFirst").to_owned(),
        targets,
    };
    let encoded = encode_snapshot(&state);
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(err) = reg_write_sz(STATE_REG_SUBKEY, Some(STATE_REG_VALUE), &encoded) {
            tracing::debug!("failed to update Windows context menu state: {err:#}");
        }
    })
    .await;
}

/// Clear connected device entries on shutdown while preserving the executable path and labels.
pub async fn clear_targets(language: Language) {
    sync_state(&TraySnapshot::default(), language).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{ECF_HASSUBCOMMANDS, ECS_ENABLED, IExplorerCommand},
    };

    #[test]
    fn com_root_command_exposes_title_flags_and_subcommands() -> Result<()> {
        let _com = ComGuard::enter_sta()?;
        command::set_dll_module(windows::Win32::Foundation::HMODULE::default());
        command::lock_server(true);
        command::lock_server(false);
        let before = command::object_count();
        {
            let root: IExplorerCommand = command::create_root();
            assert_eq!(
                unsafe { root.GetCanonicalName()? },
                command::CLSID_HYPERCLIX_SEND
            );
            let flags = unsafe { root.GetFlags()? };
            assert_eq!(flags, ECF_HASSUBCOMMANDS.0 as u32);
            let state = unsafe { root.GetState(None, false)? };
            assert_eq!(state, ECS_ENABLED.0 as u32);
            let title_ptr = unsafe { root.GetTitle(None)? };
            let title = unsafe { title_ptr.to_string()? };
            unsafe {
                CoTaskMemFree(Some(title_ptr.0.cast()));
            }
            assert!(!title.is_empty());

            let enum_cmd = unsafe { root.EnumSubCommands()? };
            let mut slot: [Option<IExplorerCommand>; 1] = [None];
            let mut fetched = 0u32;
            let hr = unsafe { enum_cmd.Next(&mut slot, Some(&mut fetched)) };
            assert!(hr.is_ok());
            assert_eq!(fetched, 1);
            assert!(slot[0].is_some());
        }
        assert_eq!(command::object_count(), before);
        Ok(())
    }
}
