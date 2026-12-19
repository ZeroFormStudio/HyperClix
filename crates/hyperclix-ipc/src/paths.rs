//! Shared XDG paths and shell-like path expansion (`~`, `$VAR`, `${VAR}`) via `directories` + `shellexpand`.
use anyhow::{Result, anyhow, ensure};
use directories::{BaseDirs, ProjectDirs, UserDirs};
use std::{borrow::Cow, path::PathBuf};

fn project_dirs() -> Option<ProjectDirs> {
    ProjectDirs::from("xyz", "zeroform", "hyperclix")
}

fn home_fallback(rel: &str) -> PathBuf {
    BaseDirs::new()
        .map(|b| b.home_dir().join(rel))
        .unwrap_or_else(|| PathBuf::from(rel))
}

pub fn config_dir() -> PathBuf {
    project_dirs()
        .map(|d| d.config_dir().to_path_buf())
        .unwrap_or_else(|| home_fallback(".config/hyperclix"))
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn data_dir() -> PathBuf {
    project_dirs()
        .map(|d| d.data_dir().to_path_buf())
        .unwrap_or_else(|| home_fallback(".local/share/hyperclix"))
}

pub fn cache_dir() -> PathBuf {
    project_dirs()
        .map(|d| d.cache_dir().to_path_buf())
        .unwrap_or_else(|| home_fallback(".cache/hyperclix"))
}

pub fn state_dir() -> PathBuf {
    project_dirs()
        .and_then(|d| d.state_dir().map(PathBuf::from))
        .unwrap_or_else(|| home_fallback(".local/state/hyperclix"))
}

pub fn accounts_dir() -> PathBuf {
    data_dir().join("accounts")
}

pub fn received_dir() -> PathBuf {
    #[cfg(feature = "flatpak")]
    if let Some(dir) = crate::flatpak::default_received_dir() {
        return dir;
    }
    data_dir().join("received")
}

pub fn clipboard_cache_dir() -> PathBuf {
    cache_dir().join("clipboard")
}

pub fn logs_dir() -> PathBuf {
    state_dir().join("logs")
}

pub fn ui_lock_path() -> PathBuf {
    #[cfg(feature = "flatpak")]
    if let Some(path) = crate::flatpak::runtime_lock_path() {
        return path;
    }
    BaseDirs::new()
        .and_then(|b| b.runtime_dir().map(|d| d.join("hyperclix-ui.lock")))
        .unwrap_or_else(|| state_dir().join("ui.lock"))
}

fn lookup_path_var(name: &str) -> Result<Option<Cow<'static, str>>, anyhow::Error> {
    if let Ok(val) = std::env::var(name)
        && !val.is_empty()
    {
        return Ok(Some(Cow::Owned(val)));
    }
    let fallback = match name {
        "HOME" => BaseDirs::new().map(|b| b.home_dir().to_path_buf()),
        "XDG_DOWNLOAD_DIR" => UserDirs::new().and_then(|u| u.download_dir().map(PathBuf::from)),
        "XDG_DESKTOP_DIR" => UserDirs::new().and_then(|u| u.desktop_dir().map(PathBuf::from)),
        "XDG_DOCUMENTS_DIR" => UserDirs::new().and_then(|u| u.document_dir().map(PathBuf::from)),
        "XDG_PICTURES_DIR" => UserDirs::new().and_then(|u| u.picture_dir().map(PathBuf::from)),
        "XDG_VIDEOS_DIR" => UserDirs::new().and_then(|u| u.video_dir().map(PathBuf::from)),
        "XDG_MUSIC_DIR" => UserDirs::new().and_then(|u| u.audio_dir().map(PathBuf::from)),
        _ => None,
    };
    match fallback {
        Some(p) => Ok(Some(Cow::Owned(p.to_string_lossy().into_owned()))),
        None => Err(anyhow!("environment variable `{name}` is not set")),
    }
}

/// Expand leading `~` and `$VAR` / `${VAR}` references in a user-configured directory path,
/// returning an absolute path or a clear error for undefined variables / relative paths.
pub fn expand_user_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "directory path cannot be empty");
    let expanded = shellexpand::full_with_context(
        trimmed,
        || BaseDirs::new().map(|b| b.home_dir().to_string_lossy().into_owned()),
        lookup_path_var,
    )
    .map_err(|e| anyhow!("{}", e.cause))?;
    let path = PathBuf::from(expanded.as_ref().trim());
    ensure!(
        path.is_absolute(),
        "directory path must be absolute after expanding environment variables: `{}`",
        path.display()
    );
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_dirs_and_expand_user_path_work() {
        assert_eq!(data_dir().file_name().unwrap(), "hyperclix");
        assert_eq!(logs_dir().file_name().unwrap(), "logs");
        assert_eq!(config_path().file_name().unwrap(), "config.json");

        let tilde = expand_user_path("~/Downloads").unwrap();
        assert!(tilde.is_absolute() && tilde.ends_with("Downloads"));
        let env_home = expand_user_path("${HOME}/Downloads").unwrap();
        assert_eq!(tilde, env_home);

        assert!(expand_user_path("$HYPERCLIX_UNDEF_VAR_999/files").is_err());
        assert!(expand_user_path("relative/path").is_err());
        assert!(expand_user_path("   ").is_err());
    }
}
