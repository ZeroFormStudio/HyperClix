//! Tauri frontend event channel names emitted by `hyperclix-ui`.

pub(crate) const SESSIONS: &str = "daemon://sessions";
pub(crate) const DAEMON_RECONNECTED: &str = "daemon://reconnected";
pub(crate) const CLIPBOARD_HISTORY: &str = "daemon://clipboard-history";
pub(crate) const TRANSFER: &str = "daemon://transfer";
pub(crate) const RELAY: &str = "daemon://relay";
pub(crate) const ERROR: &str = "daemon://error";
pub(crate) const LOGIN_FINISHED: &str = "daemon://login-finished";
pub(crate) const SCREEN_CONFIG: &str = "daemon://screen-config";
pub(crate) const CALL_STATE: &str = "daemon://call-state";
pub(crate) const CONFIG_UPDATED: &str = "config://updated";
pub(crate) const LOG_ENTRIES: &str = "log://entries";
