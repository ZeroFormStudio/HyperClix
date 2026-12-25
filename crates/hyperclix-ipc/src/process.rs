//! Shared single-instance UI file locking (`std::fs::File::try_lock`) and
//! companion sibling-binary spawning (`tokio::process::Command`).
use crate::paths;
use anyhow::{Context, Result};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    process::Stdio,
};

/// Acquire an exclusive non-blocking lock for the single `hyperclix-ui` instance.
/// Returns `None` if another UI instance already holds the lock.
pub fn try_acquire_ui_lock() -> Option<File> {
    let lock_path = paths::ui_lock_path();
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// Probe whether a `hyperclix-ui` instance currently holds the single-instance lock.
pub fn is_ui_running() -> bool {
    let Ok(file) = OpenOptions::new().read(true).open(paths::ui_lock_path()) else {
        return false;
    };
    matches!(file.try_lock(), Err(TryLockError::WouldBlock))
}

/// Locate a sibling HyperClix binary next to the current executable (falling back to `PATH`)
/// and spawn it detached with async child reaping (no extra OS thread).
pub fn spawn_sibling(bin_name: &str, args: &[&str], envs: &[(&str, &str)]) -> Result<PathBuf> {
    let bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(bin_name)))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(bin_name));

    let mut child = tokio::process::Command::new(&bin)
        .args(args)
        .envs(envs.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false)
        .spawn()
        .with_context(|| format!("failed to spawn {}", bin.display()))?;

    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(bin)
}
