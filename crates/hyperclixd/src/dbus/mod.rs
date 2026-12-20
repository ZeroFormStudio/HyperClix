//! Session D-Bus interface (`xyz.zeroform.HyperClix.Daemon`) for `hyperclixd`.

mod account;
mod connect;
#[cfg(test)]
pub(crate) use connect::{collect_startup_targets, find_matching_lan_endpoint};
mod features;

use crate::state::{ConnectOrigin, HyperClixDaemon};
use zbus::{fdo, object_server::SignalEmitter, zvariant::OwnedFd};

pub(crate) fn dbus_err(err: impl std::fmt::Display) -> fdo::Error {
    fdo::Error::Failed(format!("{err:#}"))
}

#[zbus::interface(name = "xyz.zeroform.HyperClix.Daemon")]
impl HyperClixDaemon {
    async fn daemon_version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }

    async fn get_recent_logs(&self) -> fdo::Result<String> {
        let buf = self.state.lock().await.log_buffer.clone();
        let entries: Vec<hyperclix_ipc::LogEntryDto> = buf
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default();
        serde_json::to_string(&entries).map_err(dbus_err)
    }

    async fn get_log_level(&self) -> String {
        hyperclix_ipc::logging::current_level()
    }

    async fn set_log_level(&self, level: &str) -> fdo::Result<String> {
        hyperclix_ipc::logging::set_level(level).map_err(dbus_err)
    }

    async fn apply_settings(&self, settings_json: &str) -> fdo::Result<()> {
        let settings: hyperclix_ipc::DaemonSettings = serde_json::from_str(settings_json)
            .map_err(|err| fdo::Error::InvalidArgs(format!("invalid settings JSON: {err}")))?;
        self.apply_daemon_settings(settings).await
    }

    async fn shutdown(&self) {
        self.request_shutdown().await;
    }

    async fn list_accounts(&self) -> fdo::Result<String> {
        self.handle_list_accounts().await
    }

    async fn account_info(&self) -> fdo::Result<String> {
        self.handle_account_info().await
    }

    async fn load_account(&self, selector: &str) -> fdo::Result<String> {
        self.handle_load_account(selector).await
    }

    async fn register_account(&self, selector: &str) -> fdo::Result<String> {
        self.handle_register_account(selector).await
    }

    async fn remove_account(&self, id: &str) -> fdo::Result<()> {
        self.handle_remove_account(id).await
    }

    async fn begin_qr_login(
        &self,
        profile: &str,
        region: &str,
        locale: &str,
    ) -> fdo::Result<String> {
        self.handle_begin_qr_login(profile, region, locale).await
    }

    async fn cancel_qr_login(&self) -> fdo::Result<()> {
        self.handle_cancel_qr_login().await
    }

    async fn list_interfaces(&self) -> fdo::Result<String> {
        self.handle_list_interfaces().await
    }

    async fn list_wifi_interfaces(&self) -> fdo::Result<Vec<String>> {
        self.handle_list_wifi_interfaces().await
    }

    async fn scan_ble(&self, timeout_secs: u64) -> fdo::Result<String> {
        self.handle_scan_ble(timeout_secs).await
    }

    async fn discover_lan(&self, local_ip: &str, timeout_secs: u64) -> fdo::Result<String> {
        self.handle_discover_lan(local_ip, timeout_secs).await
    }

    async fn list_sessions(&self) -> fdo::Result<String> {
        let sessions = self.build_sessions_summary().await;
        serde_json::to_string(&sessions).map_err(dbus_err)
    }

    async fn connect_device(&self, req_json: &str) -> fdo::Result<String> {
        let req: hyperclix_ipc::ConnectDeviceRequest = serde_json::from_str(req_json)
            .map_err(|e| fdo::Error::InvalidArgs(format!("invalid connect_device request: {e}")))?;
        let summary = self
            .handle_connect_device(req, ConnectOrigin::Manual)
            .await?;
        serde_json::to_string(&summary).map_err(dbus_err)
    }

    async fn connect_lan(
        &self,
        local_ip: &str,
        peer_ip: &str,
        port: u16,
        device_name: &str,
        wifi_iface: &str,
    ) -> fdo::Result<String> {
        let summary = self
            .handle_connect_lan(
                local_ip,
                peer_ip,
                port,
                device_name,
                wifi_iface,
                ConnectOrigin::Manual,
            )
            .await?;
        serde_json::to_string(&summary).map_err(dbus_err)
    }

    async fn connect_ble_to_lan(
        &self,
        ble_address: &str,
        local_ip: &str,
        device_name: &str,
        wifi_iface: &str,
    ) -> fdo::Result<String> {
        let summary = self
            .handle_connect_ble_to_lan(ble_address, local_ip, device_name, wifi_iface)
            .await?;
        serde_json::to_string(&summary).map_err(dbus_err)
    }

    async fn connect_ble_to_p2p(
        &self,
        ble_address: &str,
        device_name: &str,
        wifi_iface: &str,
    ) -> fdo::Result<String> {
        let summary = self
            .handle_connect_ble_to_p2p(ble_address, device_name, wifi_iface)
            .await?;
        serde_json::to_string(&summary).map_err(dbus_err)
    }

    async fn connect_ble_smart(
        &self,
        ble_address: &str,
        local_ip: &str,
        device_name: &str,
        wifi_iface: &str,
    ) -> fdo::Result<String> {
        let summary = self
            .handle_connect_ble_smart(
                ble_address,
                local_ip,
                device_name,
                wifi_iface,
                ConnectOrigin::Manual,
            )
            .await?;
        serde_json::to_string(&summary).map_err(dbus_err)
    }

    async fn cancel_connect(&self, target: &str) -> fdo::Result<()> {
        self.cancel_connect_attempt(target).await;
        Ok(())
    }

    async fn upgrade_to_p2p(&self, device_id: &str, wifi_iface: &str) -> fdo::Result<String> {
        self.handle_upgrade_to_p2p(device_id, wifi_iface).await
    }

    async fn disconnect(&self, device_id: &str) -> fdo::Result<()> {
        self.cancel_connect_attempt(device_id).await;
        self.teardown_session_if(device_id, None).await;
        Ok(())
    }

    async fn disconnect_all(&self) -> fdo::Result<()> {
        self.cancel_connect_attempt("").await;
        self.teardown_all_sessions().await;
        Ok(())
    }

    async fn set_clipboard_enabled(&self, device_id: &str, enabled: bool) -> fdo::Result<()> {
        self.apply_clipboard_enabled(device_id, enabled)
            .await
            .map_err(dbus_err)
    }

    async fn send_clipboard_text(&self, device_id: &str, text: &str) -> fdo::Result<()> {
        self.handle_send_clipboard_text(device_id, text).await
    }

    async fn get_clipboard_history(&self) -> fdo::Result<String> {
        self.handle_get_clipboard_history().await
    }

    async fn check_environment(&self) -> fdo::Result<String> {
        self.handle_check_environment().await
    }

    async fn trigger_ui_action(&self, action: &str) -> fdo::Result<()> {
        self.emit_ui_action(action).await;
        Ok(())
    }

    async fn get_received_dir(&self) -> fdo::Result<String> {
        let dir = self.state.lock().await.receive.borrow().dir.clone();
        Ok(dir.display().to_string())
    }

    async fn list_apps(&self, device_id: &str) -> fdo::Result<String> {
        self.handle_list_apps(device_id).await
    }

    async fn send_files(&self, device_id: &str, paths: Vec<String>) -> fdo::Result<String> {
        self.handle_send_files(device_id, paths).await
    }

    async fn cancel_transfer(&self, transfer_id: &str) -> fdo::Result<()> {
        self.handle_cancel_transfer(transfer_id).await
    }

    async fn set_relay_enabled(&self, device_id: &str, enabled: bool) -> fdo::Result<()> {
        self.apply_relay_enabled(device_id, enabled)
            .await
            .map_err(dbus_err)
    }

    async fn get_relay_state(&self, device_id: &str) -> fdo::Result<String> {
        self.handle_get_relay_state(device_id).await
    }

    async fn open_relay(&self, device_id: &str) -> fdo::Result<String> {
        self.handle_open_relay(device_id).await
    }

    async fn open_desktop(&self, device_id: &str) -> fdo::Result<(String, OwnedFd)> {
        self.handle_open_desktop(device_id).await
    }

    async fn attach_screen(&self, device_id: &str) -> fdo::Result<(String, OwnedFd)> {
        self.handle_attach_screen(device_id).await
    }

    async fn open_app(
        &self,
        device_id: &str,
        package: &str,
        width: u32,
        height: u32,
        density: u32,
    ) -> fdo::Result<(String, OwnedFd)> {
        self.handle_open_app(device_id, package, width, height, density)
            .await
    }

    async fn send_screen_input(&self, stream_id: &str, input_json: &str) -> fdo::Result<()> {
        self.handle_send_screen_input(stream_id, input_json).await
    }

    async fn resize_app_screen(&self, stream_id: &str, width: u32, height: u32) -> fdo::Result<()> {
        self.handle_resize_app_screen(stream_id, width, height)
            .await
    }

    async fn drop_files_to_screen(
        &self,
        stream_id: &str,
        paths: Vec<String>,
        x: i32,
        y: i32,
    ) -> fdo::Result<()> {
        self.handle_drop_files_to_screen(stream_id, paths, x, y)
            .await
    }

    async fn request_screen_keyframe(&self, stream_id: &str) -> fdo::Result<()> {
        self.handle_request_screen_keyframe(stream_id).await
    }

    async fn close_screen(&self, stream_id: &str) -> fdo::Result<()> {
        self.release_screen(stream_id, false).await;
        Ok(())
    }

    async fn open_camera(
        &self,
        device_id: &str,
        camera_id: u32,
        width: u32,
        height: u32,
    ) -> fdo::Result<(String, OwnedFd)> {
        self.handle_open_camera(device_id, camera_id, width, height)
            .await
    }

    async fn close_camera(&self, stream_id: &str) -> fdo::Result<()> {
        self.release_camera(stream_id, false).await;
        Ok(())
    }

    async fn set_calling_enabled(&self, device_id: &str, enabled: bool) -> fdo::Result<()> {
        self.apply_calling_enabled(device_id, enabled)
            .await
            .map_err(dbus_err)
    }

    async fn get_active_calls(&self) -> fdo::Result<String> {
        self.handle_get_active_calls().await
    }

    async fn answer_call(&self, device_id: &str) -> fdo::Result<()> {
        self.answer_call_for(device_id).await.map_err(dbus_err)
    }

    async fn reject_call(&self, device_id: &str) -> fdo::Result<()> {
        self.require_calling(device_id)
            .await?
            .reject()
            .await
            .map_err(dbus_err)
    }

    async fn hangup_call(&self, device_id: &str) -> fdo::Result<()> {
        self.require_calling(device_id)
            .await?
            .hangup()
            .await
            .map_err(dbus_err)
    }

    async fn hold_call(&self, device_id: &str, hold: bool) -> fdo::Result<()> {
        let ctrl = self.require_calling(device_id).await?;
        if hold {
            ctrl.hold().await
        } else {
            self.hold_other_active_calls(device_id).await;
            ctrl.unhold().await
        }
        .map_err(dbus_err)
    }

    async fn silence_call(&self, device_id: &str) -> fdo::Result<()> {
        self.require_calling(device_id)
            .await?
            .silence()
            .await
            .map_err(dbus_err)
    }

    async fn set_call_mic_muted(&self, device_id: &str, muted: bool) -> fdo::Result<()> {
        self.require_calling(device_id).await?.set_mic_muted(muted);
        Ok(())
    }

    async fn transfer_call_to_phone(&self, device_id: &str) -> fdo::Result<()> {
        self.require_calling(device_id)
            .await?
            .transfer_to_phone()
            .await
            .map_err(dbus_err)
    }

    async fn dial_number(&self, device_id: &str, number: &str) -> fdo::Result<()> {
        let ctrl = self.require_calling(device_id).await?;
        self.hold_other_active_calls(device_id).await;
        ctrl.dial(number).await.map_err(dbus_err)
    }

    #[zbus(signal)]
    pub(crate) async fn sessions_changed(
        em: &SignalEmitter<'_>,
        sessions_json: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn logs_emitted(
        em: &SignalEmitter<'_>,
        entries_json: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn login_finished(
        em: &SignalEmitter<'_>,
        ok: bool,
        message: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn clipboard_history_updated(
        em: &SignalEmitter<'_>,
        entry_json: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn ui_action_requested(
        em: &SignalEmitter<'_>,
        action: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn transfer_event(
        em: &SignalEmitter<'_>,
        event_json: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn relay_event(em: &SignalEmitter<'_>, event_json: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn screen_audio_changed(
        em: &SignalEmitter<'_>,
        stream_id: &str,
        focus_muted: bool,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn screen_config_changed(
        em: &SignalEmitter<'_>,
        stream_id: &str,
        config_json: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn call_state_changed(
        em: &SignalEmitter<'_>,
        call_json: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn error_occurred(
        em: &SignalEmitter<'_>,
        error_json: &str,
    ) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::DaemonState;
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::Arc,
    };
    use tokio::{net::UnixStream, sync::Mutex};
    use zbus::object_server::Interface;

    fn extract_attr<'a>(line: &'a str, key: &str) -> Option<&'a str> {
        let marker = format!("{key}=\"");
        let start = line.find(&marker)? + marker.len();
        let rest = &line[start..];
        let end = rest.find('"')?;
        Some(&rest[..end])
    }

    fn parse_introspection_xml(xml: &str) -> (BTreeMap<String, usize>, BTreeSet<String>) {
        let mut methods = BTreeMap::new();
        let mut signals = BTreeSet::new();
        let mut current_method: Option<(String, usize)> = None;
        for line in xml.lines().map(str::trim) {
            if line.starts_with("<method ")
                && let Some(name) = extract_attr(line, "name")
            {
                if line.ends_with("/>") {
                    methods.insert(name.to_owned(), 0);
                } else {
                    current_method = Some((name.to_owned(), 0));
                }
            } else if line.starts_with("</method>") {
                if let Some((name, in_args)) = current_method.take() {
                    methods.insert(name, in_args);
                }
            } else if line.starts_with("<arg ")
                && let Some((_, in_args)) = current_method.as_mut()
                && extract_attr(line, "direction") != Some("out")
            {
                *in_args += 1;
            } else if line.starts_with("<signal ")
                && let Some(name) = extract_attr(line, "name")
            {
                signals.insert(name.to_owned());
            }
        }
        (methods, signals)
    }

    #[tokio::test]
    async fn dbus_interface_matches_ipc_client_contract() {
        let (server_sock, client_sock) = UnixStream::pair().unwrap();
        let guid = zbus::Guid::generate();
        let (server_res, client_res) = tokio::join!(
            zbus::connection::Builder::unix_stream(server_sock)
                .server(guid)
                .unwrap()
                .p2p()
                .build(),
            zbus::connection::Builder::unix_stream(client_sock)
                .p2p()
                .build(),
        );
        let _server_conn = server_res.unwrap();
        let client_conn = client_res.unwrap();
        let (state, _shutdown) = DaemonState::new(None);
        let daemon = HyperClixDaemon {
            state: Arc::new(Mutex::new(state)),
            bus: client_conn,
        };

        let mut xml = String::new();
        daemon.introspect_to_writer(&mut xml, 0);
        let (exposed_methods, exposed_signals) = parse_introspection_xml(&xml);

        let expected_methods: BTreeMap<String, usize> = hyperclix_ipc::DAEMON_RPC_CONTRACT
            .iter()
            .map(|(name, arity)| ((*name).to_owned(), *arity))
            .collect();
        assert_eq!(
            exposed_methods, expected_methods,
            "HyperClixDaemon D-Bus methods/arities drifted from DaemonClient"
        );

        let expected_signals: BTreeSet<String> = hyperclix_ipc::signals::ALL
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(
            exposed_signals, expected_signals,
            "HyperClixDaemon D-Bus signals drifted from hyperclix_ipc::signals"
        );
    }
}
