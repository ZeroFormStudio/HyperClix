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
async fn connect_guard_cancels_stale_without_clobbering_new_attempt() {
    let (state, _shutdown) = DaemonState::new(None);
    let state = Arc::new(Mutex::new(state));

    // Simulate attempt 1
    let (tx1, rx1) = watch::channel(false);
    let seq1 = {
        let mut st = state.lock().await;
        st.connect_cancel = Some(tx1);
        st.connect_seq = 1;
        1
    };
    let guard1 = ConnectGuard {
        state: state.clone(),
        seq: seq1,
        cleared: false,
    };

    // Attempt 2 replaces attempt 1 and cancels attempt 1
    let (tx2, rx2) = watch::channel(false);
    let seq2 = {
        let mut st = state.lock().await;
        if let Some(prev) = st.connect_cancel.replace(tx2) {
            prev.send_replace(true);
        }
        st.connect_seq = 2;
        2
    };
    let guard2 = ConnectGuard {
        state: state.clone(),
        seq: seq2,
        cleared: false,
    };

    assert!(*rx1.borrow(), "attempt 1 must be cancelled by attempt 2");
    assert!(!*rx2.borrow(), "attempt 2 must still be active");

    // Dropping guard1 must NOT clear attempt 2's cancel handle
    drop(guard1);
    assert!(
        state.lock().await.connect_cancel.is_some(),
        "stale guard1 drop must not clobber attempt 2"
    );

    // Finishing guard2 clears connect_cancel cleanly
    guard2.finish().await;
    assert!(state.lock().await.connect_cancel.is_none());
}

#[tokio::test]
async fn boot_reconnect_yields_to_manual_connect_and_manual_preempts_boot() {
    let (state, _shutdown) = DaemonState::new(None);
    let state = Arc::new(Mutex::new(state));

    // Boot auto-reconnect acquires the connect slot when idle.
    let (boot_guard, boot_rx) = begin_connect_attempt(&state, ConnectOrigin::BootReconnect)
        .await
        .expect("boot reconnect should start while idle");
    assert!(!*boot_rx.borrow());

    // A concurrent manual connect atomically stops boot_reconnect and cancels the in-flight boot attempt.
    let (manual_guard, manual_rx) = begin_connect_attempt(&state, ConnectOrigin::Manual)
        .await
        .expect("manual connect must preempt boot reconnect");
    assert!(
        *boot_rx.borrow(),
        "in-flight boot attempt must be cancelled"
    );
    assert!(!*manual_rx.borrow(), "manual attempt must stay active");
    assert!(*state.lock().await.boot_reconnect_stop.borrow());

    // Any subsequent boot attempt must yield without cancelling the active manual attempt.
    assert!(
        begin_connect_attempt(&state, ConnectOrigin::BootReconnect)
            .await
            .is_none()
    );
    assert!(!*manual_rx.borrow(), "manual attempt must not be cancelled");

    drop(boot_guard);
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
async fn stale_teardown_session_if_does_not_clobber_newer_session() {
    let (state, _shutdown) = DaemonState::new(None);
    let state = Mutex::new(state);

    let (stop_tx, stop_rx) = watch::channel(false);
    let watcher = tokio::spawn(std::future::pending::<()>());
    {
        let mut st = state.lock().await;
        st.session_id = 2;
        st.active = Some(ActiveSession::detached_for_test(
            stop_tx,
            watcher.abort_handle(),
        ));
    }

    // Stale disconnect from session 1 must NOT touch session 2's resources.
    assert!(
        !HyperClixDaemon::teardown_state_if(&state, Some(1)).await,
        "stale session_id must be ignored"
    );
    {
        let st = state.lock().await;
        assert_eq!(st.session_id, 2);
        let active = st
            .active
            .as_ref()
            .expect("stale teardown must preserve active session");
        assert!(
            active.receiver_stop.is_some(),
            "stale teardown must preserve receiver_stop"
        );
        assert!(
            !*stop_rx.borrow(),
            "stale teardown must not signal receiver_stop"
        );
        assert!(
            active.session_watcher.is_some(),
            "stale teardown must preserve session_watcher"
        );
    }
    assert!(!watcher.is_finished());

    // Matching teardown for session 2 cleanly stops and detaches resources.
    assert!(
        HyperClixDaemon::teardown_state_if(&state, Some(2)).await,
        "matching session_id must tear down"
    );
    {
        let st = state.lock().await;
        assert_eq!(st.session_id, 3);
        assert!(st.active.is_none());
        assert!(*stop_rx.borrow());
    }
    let _ = watcher.await;

    // Duplicate late teardown for session 2 is now ignored too.
    assert!(!HyperClixDaemon::teardown_state_if(&state, Some(2)).await);
}

#[test]
fn load_daemon_settings_from_parses_temp_json() {
    let dir = std::env::temp_dir().join(format!("hyperclixd-cfg-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");

    // Missing file -> defaults
    let def = load_daemon_settings_from(&path);
    assert_eq!(def, DaemonSettings::default());

    // Valid custom received_dir + extra UI-only fields ignored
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

    // Whitespace-padded path -> trimmed
    std::fs::write(&path, r#"{"received_dir":"  /tmp/trimmed-inbox  "}"#).unwrap();
    assert_eq!(
        resolve_received_dir(&load_daemon_settings_from(&path).received_dir).unwrap(),
        PathBuf::from("/tmp/trimmed-inbox")
    );

    // Empty or whitespace-only -> default received_dir
    std::fs::write(&path, r#"{"received_dir":"   "}"#).unwrap();
    assert_eq!(
        resolve_received_dir(&load_daemon_settings_from(&path).received_dir).unwrap(),
        paths::received_dir()
    );

    // Malformed JSON -> defaults
    std::fs::write(&path, "{not valid json").unwrap();
    assert_eq!(load_daemon_settings_from(&path), DaemonSettings::default());

    // Tilde expansion and explicit flags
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
