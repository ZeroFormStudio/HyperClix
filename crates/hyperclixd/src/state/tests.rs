use super::*;
use std::time::Duration;

#[test]
fn mac_address_validation_accepts_hex_and_rejects_invalid() {
    assert!(hyperclix_ipc::mac::is_valid("AA:BB:CC:DD:EE:FF"));
    assert!(hyperclix_ipc::mac::is_valid("01:23:45:67:89:ab"));
    assert!(!hyperclix_ipc::mac::is_valid("AA:BB:CC:DD:EE"));
    assert!(!hyperclix_ipc::mac::is_valid("AA:BB:CC:DD:EE:GG"));
    assert!(!hyperclix_ipc::mac::is_valid("AABBCCDDEEFF"));
    assert!(!hyperclix_ipc::mac::is_valid(""));
}

#[tokio::test]
async fn connect_guard_isolates_targets_and_preempts_same_target() {
    let (state, _shutdown) = DaemonState::new(None);
    let state = Arc::new(Mutex::new(state));

    let (guard_a1, rx_a1) =
        begin_connect_attempt(&state, "lan:192.168.1.10:9001", ConnectOrigin::Manual)
            .await
            .unwrap();
    let (guard_b, rx_b) =
        begin_connect_attempt(&state, "lan:192.168.1.20:9001", ConnectOrigin::Manual)
            .await
            .unwrap();

    // Connecting target B must NOT cancel target A.
    assert!(!*rx_a1.borrow());
    assert!(!*rx_b.borrow());

    // Connecting target A again preempts only A1, leaving B untouched.
    let (guard_a2, rx_a2) =
        begin_connect_attempt(&state, "lan:192.168.1.10:9001", ConnectOrigin::Manual)
            .await
            .unwrap();
    assert!(
        *rx_a1.borrow(),
        "stale attempt on same target must be cancelled"
    );
    assert!(!*rx_a2.borrow());
    assert!(!*rx_b.borrow(), "unrelated target must remain active");

    // Dropping stale guard_a1 must not clobber guard_a2.
    drop(guard_a1);
    assert!(
        state
            .lock()
            .await
            .pending_connects
            .contains_key("lan:192.168.1.10:9001")
    );

    guard_a2.finish().await;
    guard_b.finish().await;
    assert!(state.lock().await.pending_connects.is_empty());
}

#[tokio::test]
async fn startup_reconnect_yields_when_same_target_is_in_flight() {
    let (state, _shutdown) = DaemonState::new(None);
    let state = Arc::new(Mutex::new(state));

    let (startup_guard, startup_rx) = begin_connect_attempt(
        &state,
        "ble:AA:BB:CC:DD:EE:FF",
        ConnectOrigin::StartupReconnect,
    )
    .await
    .expect("startup reconnect should acquire idle target");
    assert!(!*startup_rx.borrow());

    // Second startup attempt on same target yields without cancelling.
    assert!(
        begin_connect_attempt(
            &state,
            "ble:AA:BB:CC:DD:EE:FF",
            ConnectOrigin::StartupReconnect
        )
        .await
        .is_none()
    );
    assert!(!*startup_rx.borrow());

    // Manual connect on same target preempts startup attempt cleanly.
    let (manual_guard, manual_rx) =
        begin_connect_attempt(&state, "ble:AA:BB:CC:DD:EE:FF", ConnectOrigin::Manual)
            .await
            .expect("manual connect must preempt startup attempt");
    assert!(*startup_rx.borrow());
    assert!(!*manual_rx.borrow());

    drop(startup_guard);
    manual_guard.finish().await;
}

#[tokio::test]
async fn wait_cancelled_unblocks_when_sender_fires() {
    let (tx, mut rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        wait_cancelled(&mut rx).await;
    });
    tx.send_replace(true);
    tokio::time::timeout(Duration::from_millis(100), task)
        .await
        .expect("wait_cancelled should resolve promptly")
        .expect("task should succeed");
}

#[tokio::test]
async fn multi_session_teardown_isolates_devices_and_generations() {
    let (state, _shutdown) = DaemonState::new(None);
    let state = Mutex::new(state);

    let (stop_a, stop_a_rx) = watch::channel(false);
    let watcher_a = tokio::spawn(std::future::pending::<()>());
    let (stop_b, stop_b_rx) = watch::channel(false);
    let watcher_b = tokio::spawn(std::future::pending::<()>());
    {
        let mut st = state.lock().await;
        st.sessions.insert(
            "dev-a".into(),
            ActiveSession::detached_for_test("dev-a", 2, stop_a, watcher_a.abort_handle()),
        );
        st.sessions.insert(
            "dev-b".into(),
            ActiveSession::detached_for_test("dev-b", 3, stop_b, watcher_b.abort_handle()),
        );
    }

    // Stale generation teardown on dev-a must not touch dev-a or dev-b.
    assert!(!HyperClixDaemon::teardown_state_if(&state, "dev-a", Some(1)).await);
    assert_eq!(state.lock().await.sessions.len(), 2);
    assert!(!*stop_a_rx.borrow());
    assert!(!*stop_b_rx.borrow());

    // Matching teardown on dev-a tears down only dev-a, keeping dev-b intact.
    assert!(HyperClixDaemon::teardown_state_if(&state, "dev-a", Some(2)).await);
    {
        let st = state.lock().await;
        assert!(!st.sessions.contains_key("dev-a"));
        assert!(st.sessions.contains_key("dev-b"));
        assert!(*stop_a_rx.borrow());
        assert!(!*stop_b_rx.borrow());
    }
    let _ = watcher_a.await;
    assert!(!watcher_b.is_finished());

    // Cleanup dev-b.
    assert!(HyperClixDaemon::teardown_state_if(&state, "dev-b", None).await);
    assert!(state.lock().await.sessions.is_empty());
    assert!(*stop_b_rx.borrow());
    let _ = watcher_b.await;
}

#[test]
fn load_daemon_settings_from_parses_temp_json() {
    let dir = std::env::temp_dir().join(format!("hyperclixd-cfg-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");

    let def = load_daemon_settings_from(&path);
    assert_eq!(def, DaemonSettings::default());

    std::fs::write(
        &path,
        r#"{"theme":"dark","received_dir":"/tmp/my-mishare-inbox","language":"zh-CN"}"#,
    )
    .unwrap();
    let loaded = load_daemon_settings_from(&path);
    assert_eq!(
        resolve_received_dir(&loaded.received_dir).unwrap(),
        PathBuf::from("/tmp/my-mishare-inbox")
    );
    assert!(loaded.received_flat);
    assert!(loaded.notify_on_receive);
    assert_eq!(loaded.language, "zh-CN");

    std::fs::write(&path, r#"{"received_dir":"  /tmp/trimmed-inbox  "}"#).unwrap();
    assert_eq!(
        resolve_received_dir(&load_daemon_settings_from(&path).received_dir).unwrap(),
        PathBuf::from("/tmp/trimmed-inbox")
    );

    std::fs::write(&path, r#"{"received_dir":"   "}"#).unwrap();
    assert_eq!(
        resolve_received_dir(&load_daemon_settings_from(&path).received_dir).unwrap(),
        paths::received_dir()
    );

    std::fs::write(&path, "{not valid json").unwrap();
    assert_eq!(load_daemon_settings_from(&path), DaemonSettings::default());

    std::fs::write(
        &path,
        r#"{"received_dir":"~/Downloads/HyperClix","received_flat":false,"notify_on_receive":false}"#,
    )
    .unwrap();
    let custom = load_daemon_settings_from(&path);
    let expanded = resolve_received_dir(&custom.received_dir).unwrap();
    assert!(expanded.is_absolute());
    assert!(expanded.ends_with("Downloads/HyperClix"));
    assert!(!custom.received_flat);
    assert!(!custom.notify_on_receive);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn startup_reconnect_filters_and_matches_endpoints() {
    use crate::dbus::{collect_startup_targets, find_matching_lan_endpoint};
    use hyperclix_core::discovery::DeviceEndpoint;
    use hyperclix_ipc::SavedDeviceConfig;
    use std::{collections::BTreeSet, net::Ipv4Addr};

    let sample = |id: &str, name: &str, account_id: &str, auto_connect: bool| SavedDeviceConfig {
        device_id: id.into(),
        name: name.into(),
        device_type: 1,
        ble_address: Some("AA:BB:CC:DD:EE:FF".into()),
        lan_ip: Some("192.168.1.50".into()),
        lan_port: Some(9001),
        account_id: account_id.into(),
        auto_connect,
        last_connected_ms: 0,
    };
    let mut settings = DaemonSettings {
        auto_connect_on_startup: true,
        known_devices: vec![
            sample("dev-a", "Xiaomi 15", "acc-1", true),
            sample("dev-b", "Xiaomi Pad 7", "acc-1", true),
            sample("dev-c", "Disabled", "acc-1", false),
            sample("dev-d", "Other Account", "acc-2", true),
        ],
        ..Default::default()
    };
    let targets = collect_startup_targets(
        &settings,
        Some("acc-1"),
        &BTreeSet::from(["dev-a"]),
        &BTreeSet::new(),
    );
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].device_id, "dev-b");
    settings.auto_connect_on_startup = false;
    assert!(
        collect_startup_targets(&settings, Some("acc-1"), &BTreeSet::new(), &BTreeSet::new())
            .is_empty()
    );

    let mut ep1 = DeviceEndpoint::new(
        Ipv4Addr::new(192, 168, 1, 10),
        Ipv4Addr::new(192, 168, 1, 50),
        9001,
    );
    ep1.name = "Other".into();
    let mut ep2 = DeviceEndpoint::new(
        Ipv4Addr::new(192, 168, 1, 10),
        Ipv4Addr::new(192, 168, 1, 88),
        9002,
    );
    ep2.name = "Xiaomi 15".into();
    let saved = sample("dev-1", "Xiaomi 15", "acc-1", true);
    let both = [ep1.clone(), ep2];
    assert_eq!(
        find_matching_lan_endpoint(&both, &saved).unwrap().ip,
        Ipv4Addr::new(192, 168, 1, 88)
    );
    let only_first = [ep1];
    assert_eq!(
        find_matching_lan_endpoint(&only_first, &saved).unwrap().ip,
        Ipv4Addr::new(192, 168, 1, 50)
    );
}

#[test]
fn rotated_ble_matching_handles_tiers_and_multi_device_guards() {
    use hyperclix_core::proximity::{Advertisement, BleDevice};
    use hyperclix_ipc::SavedDeviceConfig;
    use std::collections::BTreeSet;

    let make_saved = |id: &str, name: &str, device_type: u32, mac: &str| SavedDeviceConfig {
        device_id: id.into(),
        name: name.into(),
        device_type,
        ble_address: Some(mac.into()),
        lan_ip: None,
        lan_port: None,
        account_id: "acc-1".into(),
        auto_connect: true,
        last_connected_ms: 0,
    };
    let make_ble = |mac: &str,
                    name: &str,
                    device_type: u8,
                    same_account: Option<bool>,
                    adv_id: u32,
                    rssi: i16| {
        let mut dev = BleDevice::from_address(mac, "random");
        dev.name = name.into();
        dev.rssi = Some(rssi);
        dev.advertisement = Advertisement {
            flags: 1,
            device_type,
            advertising_id: adv_id,
            same_account,
            name: (!name.is_empty()).then(|| name.into()),
            records: Vec::new(),
        };
        dev
    };

    let target = make_saved("A1B2C3D4", "Xiaomi 15 Ultra", 1, "11:11:11:11:11:11");
    let other_phone = make_saved("55667788", "POCO F8 Ultra", 1, "22:22:22:22:22:22");
    let ctx = RotationMatchContext {
        connected_ids: BTreeSet::from(["DEADBEEF".into()]),
        connected_ble: BTreeSet::from(["33:33:33:33:33:33".into()]),
        other_saved: vec![other_phone],
    };

    // Tier 1: exact 8-hex advertising_id wins over stronger RSSI sibling phone.
    let scanned = vec![
        make_ble(
            "44:44:44:44:44:44",
            "Xiaomi 15 Ultra",
            1,
            Some(true),
            0,
            -40,
        ),
        make_ble(
            "AA:AA:AA:AA:AA:AA",
            "Renamed Phone",
            1,
            Some(true),
            0xA1B2_C3D4,
            -65,
        ),
    ];
    assert_eq!(
        find_rotated_ble_device(&scanned, &target, "11:11:11:11:11:11", &ctx, false)
            .unwrap()
            .address,
        "AA:AA:AA:AA:AA:AA"
    );

    // Tier 2: exact normalized name match when advertising_id is absent/ephemeral.
    let scanned = vec![
        make_ble("44:44:44:44:44:44", "Other Account", 1, Some(false), 0, -35),
        make_ble(
            "55:55:55:55:55:55",
            "xiaomi 15 ultra",
            1,
            Some(true),
            0,
            -55,
        ),
    ];
    assert_eq!(
        find_rotated_ble_device(&scanned, &target, "11:11:11:11:11:11", &ctx, false)
            .unwrap()
            .address,
        "55:55:55:55:55:55"
    );

    // Tier 3: BLE 15-byte UTF-8 truncated prefix match.
    let scanned = vec![make_ble(
        "66:66:66:66:66:66",
        "Xiaomi 15 Ultr",
        1,
        Some(true),
        0,
        -50,
    )];
    assert_eq!(
        find_rotated_ble_device(&scanned, &target, "11:11:11:11:11:11", &ctx, false)
            .unwrap()
            .address,
        "66:66:66:66:66:66"
    );

    // Tier 4: generic BLE name matches pre-connect when unique same-account + same-type.
    let scanned = vec![
        make_ble("33:33:33:33:33:33", "Xiaomi Device", 1, Some(true), 0, -40), // already connected
        make_ble("77:77:77:77:77:77", "Xiaomi Pad 7", 3, Some(true), 0, -45),  // tablet, wrong type
        make_ble("88:88:88:88:88:88", "Xiaomi Device", 1, Some(true), 0, -60), // unique eligible
    ];
    assert_eq!(
        find_rotated_ble_device(&scanned, &target, "11:11:11:11:11:11", &ctx, false)
            .unwrap()
            .address,
        "88:88:88:88:88:88"
    );

    // Tier 4: renamed phone is NOT matched pre-connect, but IS matched post-failure.
    let renamed = vec![make_ble(
        "99:99:99:99:99:99",
        "Alice Personal",
        1,
        Some(true),
        0,
        -52,
    )];
    assert!(find_rotated_ble_device(&renamed, &target, "11:11:11:11:11:11", &ctx, false).is_none());
    assert_eq!(
        find_rotated_ble_device(&renamed, &target, "11:11:11:11:11:11", &ctx, true)
            .unwrap()
            .address,
        "99:99:99:99:99:99"
    );

    // Excludes candidates claimed by another saved device (by MAC, advertising_id, or name),
    // already-connected device_id, old MAC, or ambiguous siblings.
    let blocked = vec![
        make_ble(
            "11:11:11:11:11:11",
            "Xiaomi 15 Ultra",
            1,
            Some(true),
            0,
            -40,
        ), // old MAC
        make_ble("22:22:22:22:22:22", "Xiaomi Device", 1, Some(true), 0, -41), // other saved MAC
        make_ble(
            "AB:CD:EF:01:02:03",
            "Xiaomi Device",
            1,
            Some(true),
            0x5566_7788,
            -42,
        ), // other saved ID
        make_ble("AB:CD:EF:01:02:04", "POCO F8 Ultra", 1, Some(true), 0, -43), // other saved name
        make_ble(
            "AB:CD:EF:01:02:05",
            "Xiaomi Device",
            1,
            Some(true),
            0xDEAD_BEEF,
            -44,
        ), // connected ID
    ];
    assert!(find_rotated_ble_device(&blocked, &target, "11:11:11:11:11:11", &ctx, true).is_none());

    let ambiguous = vec![
        make_ble("CA:FE:00:00:00:01", "Phone A", 1, Some(true), 0, -45),
        make_ble("CA:FE:00:00:00:02", "Phone B", 1, Some(true), 0, -50),
    ];
    assert!(
        find_rotated_ble_device(&ambiguous, &target, "11:11:11:11:11:11", &ctx, true).is_none()
    );
}

#[test]
fn ble_cache_normalizes_keys_enforces_ttl_and_evicts() {
    use hyperclix_core::proximity::BleDevice;

    let (mut st, _shutdown) = DaemonState::new(None);
    st.cache_ble_device(BleDevice::from_address("aa:bb:cc:dd:ee:ff", "random"));
    assert!(
        st.cached_ble_device("AA:BB:CC:DD:EE:FF", Duration::from_secs(180))
            .is_some()
    );
    assert!(
        st.cached_ble_device("aa:bb:cc:dd:ee:ff", Duration::ZERO)
            .is_none()
    );
    st.evict_ble_cache("aa:bb:cc:dd:ee:ff");
    assert!(
        st.cached_ble_device("AA:BB:CC:DD:EE:FF", Duration::from_secs(180))
            .is_none()
    );
}
