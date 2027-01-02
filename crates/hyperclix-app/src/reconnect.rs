//! Unified startup and post-disconnect auto-reconnect scheduler with shared saved-device matching.
use crate::{
    config::{Config, SavedDevice},
    state::Peer,
};
use hyperclix_core::{BleDevice, LanEndpoint, SessionSummary};
use hyperclix_proto::messages::auth::AuthRejection;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, Instant},
};

/// Fast recovery curve: 3s -> 6s -> 12s -> 20s, then steady 30s LAN polling.
const BACKOFF_STEPS: &[Duration] = &[
    Duration::from_secs(3),
    Duration::from_secs(6),
    Duration::from_secs(12),
    Duration::from_secs(20),
    Duration::from_secs(30),
];
/// Minimum spacing between steady-state background BLE scans (duty-cycled to avoid radio contention).
const STEADY_BLE_INTERVAL: Duration = Duration::from_secs(60);
/// Coalesce targets due within this window into a single discovery round.
const DUE_COALESCE_WINDOW: Duration = Duration::from_millis(500);
/// Short LAN mDNS probe window for background polling.
pub(crate) const RECONNECT_LAN_SCAN: Duration = Duration::from_millis(2500);
/// BLE advertisement scan window for background polling.
pub(crate) const RECONNECT_BLE_SCAN: Duration = Duration::from_secs(4);
/// Brief pause before retrying after a cancelled round so manual scans/connects are not crowded.
const CANCEL_COOLDOWN: Duration = Duration::from_secs(3);

/// UI-facing reconnect status for an unconnected saved device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconnectPhase {
    Waiting,
    Attempting,
}

pub type ReconnectStates = BTreeMap<String, ReconnectPhase>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttemptOutcome {
    Connected,
    NotFound,
    TransientFailure,
    AuthRejected,
}

#[derive(Clone, Debug)]
pub(crate) struct DueRound {
    pub targets: Vec<SavedDevice>,
    pub allow_ble: bool,
}

#[derive(Clone, Copy, Debug)]
struct RetryEntry {
    attempts: u32,
    next_at: Instant,
}

/// Pure desired-state scheduler driven by `actor::run_actor`'s single timer.
#[derive(Default)]
pub(crate) struct ReconnectScheduler {
    entries: HashMap<String, RetryEntry>,
    suppressed: HashSet<String>,
    attempting: HashSet<String>,
    last_ble_scan: Option<Instant>,
    bluetooth_available: Option<bool>,
}

impl ReconnectScheduler {
    pub(crate) fn set_bluetooth_available(&mut self, available: bool) {
        self.bluetooth_available = Some(available);
    }

    pub(crate) fn has_transport(&self, cfg: &Config) -> bool {
        cfg.lan_adapter_id.is_some() || self.bluetooth_available != Some(false)
    }

    pub(crate) fn states(&self) -> ReconnectStates {
        self.entries
            .keys()
            .map(|id| {
                let phase = if self.attempting.contains(id) {
                    ReconnectPhase::Attempting
                } else {
                    ReconnectPhase::Waiting
                };
                (id.clone(), phase)
            })
            .collect()
    }

    pub(crate) fn is_attempting(&self, device_id: &str) -> bool {
        self.attempting.contains(device_id)
    }

    /// Reconcile desired auto-reconnect targets against current config, account, and active sessions.
    pub(crate) fn reconcile(
        &mut self,
        cfg: &Config,
        has_account: bool,
        connected: &[SessionSummary],
        now: Instant,
    ) {
        if !has_account {
            self.entries.clear();
            self.suppressed.clear();
            self.attempting.clear();
            return;
        }
        self.suppressed
            .retain(|id| cfg.saved_devices.iter().any(|d| d.id == *id));
        if !cfg.auto_connect || !self.has_transport(cfg) {
            self.entries.clear();
            self.attempting.clear();
            return;
        }

        let eligible: HashSet<&str> = cfg
            .saved_devices
            .iter()
            .filter(|saved| {
                saved.auto_connect
                    && !self.suppressed.contains(&saved.id)
                    && !connected.iter().any(|s| summary_matches_saved(s, saved))
            })
            .map(|saved| saved.id.as_str())
            .collect();

        self.entries.retain(|id, _| eligible.contains(id.as_str()));
        self.attempting.retain(|id| eligible.contains(id.as_str()));

        for id in eligible {
            self.entries.entry(id.to_owned()).or_insert(RetryEntry {
                attempts: 0,
                next_at: now + BACKOFF_STEPS[0],
            });
        }
    }

    /// Schedule fast recovery when a connected session drops unexpectedly.
    /// Returns `true` if auto-reconnect will handle this device.
    pub(crate) fn on_unexpected_disconnect(
        &mut self,
        summary: &SessionSummary,
        cfg: &Config,
        has_account: bool,
        now: Instant,
    ) -> bool {
        if !has_account || !cfg.auto_connect || !self.has_transport(cfg) {
            return false;
        }
        let Some(saved) = find_saved_for_summary(summary, &cfg.saved_devices) else {
            return false;
        };
        if !saved.auto_connect || self.suppressed.contains(&saved.id) {
            return false;
        }
        self.entries.insert(
            saved.id.clone(),
            RetryEntry {
                attempts: 0,
                next_at: now + BACKOFF_STEPS[0],
            },
        );
        true
    }

    /// Suppress auto-reconnect for a device during this app run (e.g. manual disconnect or pause).
    pub(crate) fn suppress_device(&mut self, device_id: &str) {
        if device_id.is_empty() {
            return;
        }
        self.suppressed.insert(device_id.to_owned());
        self.entries.remove(device_id);
        self.attempting.remove(device_id);
    }

    pub(crate) fn suppress_session(&mut self, summary: &SessionSummary, cfg: &Config) {
        if let Some(saved) = find_saved_for_summary(summary, &cfg.saved_devices) {
            self.suppress_device(&saved.id);
        }
        if !summary.device_id.is_empty() {
            self.suppress_device(&summary.device_id);
        }
    }

    pub(crate) fn unsuppress_device(&mut self, device_id: &str) {
        self.suppressed.remove(device_id);
    }

    pub(crate) fn unsuppress_matching_peer(
        &mut self,
        saved_devices: &[SavedDevice],
        device_id: Option<&str>,
        ble_address: Option<&str>,
        name: Option<&str>,
    ) {
        for saved in saved_devices {
            let id_match = device_id.is_some_and(|id| !id.is_empty() && saved.id == id);
            let ble_match = ble_address.is_some_and(|addr| {
                saved
                    .ble_address
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(addr))
            });
            let name_match = name
                .is_some_and(|n| !n.trim().is_empty() && saved.name.eq_ignore_ascii_case(n.trim()));
            if id_match || ble_match || name_match {
                self.suppressed.remove(&saved.id);
            }
        }
    }

    pub(crate) fn retry_now(
        &mut self,
        device_id: &str,
        cfg: &Config,
        has_account: bool,
        now: Instant,
    ) {
        self.suppressed.remove(device_id);
        if has_account
            && cfg.auto_connect
            && self.has_transport(cfg)
            && cfg
                .saved_devices
                .iter()
                .any(|d| d.id == device_id && d.auto_connect)
        {
            self.entries.insert(
                device_id.to_owned(),
                RetryEntry {
                    attempts: 0,
                    next_at: now,
                },
            );
        }
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        if !self.attempting.is_empty() {
            return None;
        }
        self.entries.values().map(|e| e.next_at).min()
    }

    /// Claim all due targets for one background discovery/connect round.
    pub(crate) fn take_due_round(&mut self, cfg: &Config, now: Instant) -> Option<DueRound> {
        if !self.attempting.is_empty() || !cfg.auto_connect || !self.has_transport(cfg) {
            return None;
        }
        let cutoff = now + DUE_COALESCE_WINDOW;
        let targets: Vec<SavedDevice> = cfg
            .saved_devices
            .iter()
            .filter(|d| self.entries.get(&d.id).is_some_and(|e| e.next_at <= cutoff))
            .cloned()
            .collect();
        if targets.is_empty() {
            return None;
        }

        let ble_ok = self.bluetooth_available != Some(false);
        let any_fast = targets.iter().any(|d| {
            self.entries.get(&d.id).is_some_and(|e| {
                usize::try_from(e.attempts).unwrap_or(usize::MAX) + 1 < BACKOFF_STEPS.len()
            })
        });
        let ble_elapsed = self
            .last_ble_scan
            .is_none_or(|last| now.saturating_duration_since(last) >= STEADY_BLE_INTERVAL);
        let allow_ble = ble_ok && (any_fast || ble_elapsed);

        self.attempting = targets.iter().map(|d| d.id.clone()).collect();
        Some(DueRound { targets, allow_ble })
    }

    /// Clear in-flight state when a background round is cancelled by user activity.
    pub(crate) fn cancel_in_flight(&mut self, now: Instant) {
        if self.attempting.is_empty() {
            return;
        }
        let defer_until = now + CANCEL_COOLDOWN;
        for id in self.attempting.drain() {
            if let Some(entry) = self.entries.get_mut(&id)
                && entry.next_at < defer_until
            {
                entry.next_at = defer_until;
            }
        }
    }

    /// Record outcomes for a completed round and advance per-device backoff timers.
    pub(crate) fn finish_round(
        &mut self,
        outcomes: &[(String, AttemptOutcome)],
        used_ble: bool,
        has_lan: bool,
        now: Instant,
    ) {
        self.attempting.clear();
        if used_ble {
            self.last_ble_scan = Some(now);
        }
        for (id, outcome) in outcomes {
            match outcome {
                AttemptOutcome::Connected => {
                    self.entries.remove(id);
                }
                AttemptOutcome::AuthRejected => {
                    self.suppress_device(id);
                }
                AttemptOutcome::NotFound | AttemptOutcome::TransientFailure => {
                    if let Some(entry) = self.entries.get_mut(id) {
                        entry.attempts = entry.attempts.saturating_add(1);
                        entry.next_at = now + next_delay(entry.attempts, has_lan);
                    }
                }
            }
        }
    }
}

fn next_delay(attempts: u32, has_lan: bool) -> Duration {
    let idx = usize::try_from(attempts).unwrap_or(usize::MAX);
    if idx + 1 < BACKOFF_STEPS.len() {
        BACKOFF_STEPS[idx]
    } else if has_lan {
        *BACKOFF_STEPS.last().unwrap()
    } else {
        STEADY_BLE_INTERVAL
    }
}

pub(crate) fn is_auth_rejection(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<AuthRejection>())
        || format!("{err:#}").contains("peer rejected account authentication")
}

/// Match a possibly BLE-truncated advertisement name against a full device name.
/// Exact case-insensitive equality always matches; prefix matching is restricted to
/// names long enough to have hit the BLE advertisement length limit (>= 12 bytes) so
/// short names like "Xiaomi 14" never falsely collide with "Xiaomi 14 Pro".
pub(crate) fn ble_name_matches_full(ble_name: &str, full_name: &str) -> bool {
    let a = ble_name.trim();
    let b = full_name.trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    let a_lower = a.to_ascii_lowercase();
    let b_lower = b.to_ascii_lowercase();
    a.len() >= 12 && b_lower.len() > a_lower.len() && b_lower.starts_with(&a_lower)
}

pub(crate) fn summary_matches_saved(summary: &SessionSummary, saved: &SavedDevice) -> bool {
    if !summary.device_id.is_empty() && summary.device_id == saved.id {
        return true;
    }
    if let (Some(a), Some(b)) = (&summary.ble_address, &saved.ble_address)
        && a.eq_ignore_ascii_case(b)
    {
        return true;
    }
    false
}

pub(crate) fn find_saved_for_summary<'a>(
    summary: &SessionSummary,
    saved_devices: &'a [SavedDevice],
) -> Option<&'a SavedDevice> {
    saved_devices
        .iter()
        .find(|saved| summary_matches_saved(summary, saved))
}

pub(crate) fn ble_matches_saved(ble: &BleDevice, saved: &SavedDevice) -> bool {
    if saved
        .ble_address
        .as_deref()
        .is_some_and(|addr| addr.eq_ignore_ascii_case(&ble.address))
    {
        return true;
    }
    ble.same_account == Some(true)
        && u32::from(ble.device_type) == saved.device_type
        && ble_name_matches_full(&ble.name, &saved.name)
}

pub(crate) fn lan_matches_saved(ep: &LanEndpoint, saved: &SavedDevice) -> bool {
    ep.same_account != Some(false)
        && ep.device_type == saved.device_type
        && !ep.name.trim().is_empty()
        && ep.name.trim().eq_ignore_ascii_case(saved.name.trim())
}

pub(crate) fn match_saved_ble<'a>(
    saved: &SavedDevice,
    ble: &'a [BleDevice],
) -> Option<&'a BleDevice> {
    saved
        .ble_address
        .as_deref()
        .and_then(|addr| ble.iter().find(|b| addr.eq_ignore_ascii_case(&b.address)))
        .or_else(|| ble.iter().find(|b| ble_matches_saved(b, saved)))
}

pub(crate) fn match_saved_lan<'a>(
    saved: &SavedDevice,
    lan: &'a [LanEndpoint],
    ble: Option<&BleDevice>,
    cfg: &Config,
) -> Option<&'a LanEndpoint> {
    cfg.lan_adapter_id.as_ref()?;
    ble.and_then(|b| b.advertising_id.as_deref())
        .and_then(|adv| {
            lan.iter()
                .find(|ep| ep.advertising_id.as_deref() == Some(adv))
        })
        .or_else(|| lan.iter().find(|ep| lan_matches_saved(ep, saved)))
}

pub(crate) fn match_saved_peer(
    saved: &SavedDevice,
    lan: &[LanEndpoint],
    ble: &[BleDevice],
    cfg: &Config,
) -> Option<(Peer, Option<String>)> {
    let dev = match_saved_ble(saved, ble);
    let ep = match_saved_lan(saved, lan, dev, cfg);
    let ble_addr = dev
        .map(|b| b.address.clone())
        .or_else(|| saved.ble_address.clone());
    Peer::nearby(ep, dev).map(|peer| (peer, ble_addr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperclix_core::{LinkKind, SessionState};
    use std::net::Ipv4Addr;

    fn saved_phone(id: &str, name: &str, ble: Option<&str>, auto_connect: bool) -> SavedDevice {
        SavedDevice {
            id: id.into(),
            name: name.into(),
            ble_address: ble.map(str::to_owned),
            device_type: 1,
            auto_connect,
        }
    }

    fn fake_summary(id: &str, ble: Option<&str>) -> SessionSummary {
        SessionSummary {
            session_id: format!("sess-{id}"),
            device_id: id.into(),
            display_name: "Phone".into(),
            market_name: String::new(),
            device_type: 1,
            link_kind: LinkKind::Lan,
            bind_target: None,
            local_ip: None,
            local_port: None,
            peer_ip: Some(Ipv4Addr::new(192, 168, 1, 10)),
            peer_port: Some(39880),
            ble_address: ble.map(str::to_owned),
            wifi_ssid: None,
            services: Vec::new(),
            battery: None,
            ringing: None,
            state: SessionState::Ready,
            clipboard_enabled: false,
            relay_enabled: false,
            calling_enabled: false,
            audio_handoff_enabled: false,
            supports_calling: false,
        }
    }

    fn fake_ble(
        addr: &str,
        name: &str,
        same_account: Option<bool>,
        adv: Option<&str>,
    ) -> BleDevice {
        BleDevice {
            adapter_address: String::new(),
            adapter_address_type: String::new(),
            address: addr.into(),
            address_type: "random".into(),
            name: name.into(),
            rssi: Some(-58),
            paired: false,
            same_account,
            device_type: 1,
            advertising_id: adv.map(str::to_owned),
        }
    }

    fn fake_lan(name: &str, same_account: Option<bool>, adv: Option<&str>) -> LanEndpoint {
        LanEndpoint {
            ip: Ipv4Addr::new(192, 0, 2, 10),
            port: 39880,
            name: name.into(),
            device_type: 1,
            instance: format!("{name}._lyra-mdns._udp.local."),
            advertising_id: adv.map(str::to_owned),
            same_account,
        }
    }

    #[test]
    fn eligibility_respects_flags_connected_state_and_user_suppression() {
        let t0 = Instant::now();
        let cfg = Config {
            auto_connect: true,
            lan_adapter_id: Some("eth0".into()),
            saved_devices: vec![
                saved_phone("d1", "Phone 1", Some("AA:BB:CC:DD:EE:01"), true),
                saved_phone("d2", "Phone 2", None, true),
                saved_phone("d3", "Phone 3", None, false),
            ],
            ..Config::default()
        };
        let mut sched = ReconnectScheduler::default();
        sched.reconcile(&cfg, true, &[fake_summary("d1", None)], t0);
        assert_eq!(sched.states().len(), 1);
        assert_eq!(sched.states().get("d2"), Some(&ReconnectPhase::Waiting));

        // User-initiated disconnect suppresses d1 even after it disconnects.
        sched.suppress_session(&fake_summary("d1", None), &cfg);
        sched.reconcile(&cfg, true, &[], t0);
        assert!(!sched.states().contains_key("d1"));
        assert!(!sched.on_unexpected_disconnect(&fake_summary("d1", None), &cfg, true, t0));

        // Unsuppressing restores eligibility.
        sched.unsuppress_device("d1");
        assert!(sched.on_unexpected_disconnect(&fake_summary("d1", None), &cfg, true, t0));
        assert_eq!(sched.states().get("d1"), Some(&ReconnectPhase::Waiting));

        // Disabling global auto_connect clears all pending work.
        let disabled = Config {
            auto_connect: false,
            ..cfg
        };
        sched.reconcile(&disabled, true, &[], t0);
        assert!(sched.states().is_empty());
        assert!(sched.next_deadline().is_none());
    }

    #[test]
    fn backoff_progresses_to_steady_polling_and_duty_cycles_ble() {
        let t0 = Instant::now();
        let cfg = Config {
            auto_connect: true,
            lan_adapter_id: Some("wlan0".into()),
            saved_devices: vec![saved_phone("d1", "Phone", None, true)],
            ..Config::default()
        };
        let mut sched = ReconnectScheduler::default();
        sched.set_bluetooth_available(true);
        sched.reconcile(&cfg, true, &[], t0);

        let mut now = t0;
        let expected_waits = [3, 6, 12, 20, 30, 30];
        let expected_ble = [true, true, true, true, false, true];
        for (wait_secs, expect_ble) in expected_waits.into_iter().zip(expected_ble) {
            let dl = sched.next_deadline().expect("scheduled deadline");
            assert_eq!(dl.duration_since(now), Duration::from_secs(wait_secs));
            now = dl;
            let round = sched.take_due_round(&cfg, now).expect("due round");
            assert_eq!(round.allow_ble, expect_ble, "wait={wait_secs}s");
            assert_eq!(sched.states().get("d1"), Some(&ReconnectPhase::Attempting));
            sched.finish_round(
                &[("d1".into(), AttemptOutcome::NotFound)],
                round.allow_ble,
                true,
                now,
            );
            assert_eq!(sched.states().get("d1"), Some(&ReconnectPhase::Waiting));
        }

        // BLE-only configuration uses 60s steady-state interval with BLE enabled every tick.
        let ble_only_cfg = Config {
            lan_adapter_id: None,
            ..cfg
        };
        let dl = sched.next_deadline().unwrap();
        now = dl;
        let round = sched.take_due_round(&ble_only_cfg, now).unwrap();
        sched.finish_round(
            &[("d1".into(), AttemptOutcome::NotFound)],
            round.allow_ble,
            false,
            now,
        );
        assert_eq!(
            sched.next_deadline().unwrap().duration_since(now),
            STEADY_BLE_INTERVAL
        );
    }

    #[test]
    fn auth_rejection_suppresses_device_while_unexpected_disconnect_resets_backoff() {
        let t0 = Instant::now();
        let cfg = Config {
            auto_connect: true,
            lan_adapter_id: Some("eth0".into()),
            saved_devices: vec![saved_phone("d1", "Phone", None, true)],
            ..Config::default()
        };
        let mut sched = ReconnectScheduler::default();
        sched.reconcile(&cfg, true, &[], t0);

        let now = sched.next_deadline().unwrap();
        let _ = sched.take_due_round(&cfg, now).unwrap();
        sched.finish_round(
            &[("d1".into(), AttemptOutcome::AuthRejected)],
            false,
            true,
            now,
        );
        assert!(sched.states().is_empty());
        assert!(sched.next_deadline().is_none());

        // Manual retry clears suppression and schedules immediately.
        sched.retry_now("d1", &cfg, true, now);
        assert_eq!(sched.next_deadline(), Some(now));
        let _ = sched.take_due_round(&cfg, now).unwrap();
        sched.finish_round(
            &[("d1".into(), AttemptOutcome::Connected)],
            false,
            true,
            now,
        );
        assert!(sched.states().is_empty());

        // Subsequent unexpected disconnect restarts from the fast 3s step.
        assert!(sched.on_unexpected_disconnect(&fake_summary("d1", None), &cfg, true, now));
        assert_eq!(
            sched.next_deadline().unwrap().duration_since(now),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn matching_handles_rotated_ble_mac_truncated_name_and_advertising_id() {
        let cfg = Config {
            lan_adapter_id: Some("radio".into()),
            wifi_adapter_id: Some("radio".into()),
            ..Config::default()
        };
        let saved = saved_phone(
            "dev1",
            "Linglitel的Xiaomi 14 Ultra",
            Some("AA:BB:CC:DD:EE:01"),
            true,
        );
        // Rotated BLE MAC with truncated advertisement name + same_account + matching advertising_id on LAN.
        let wrong_account = fake_ble("AA:BB:CC:DD:EE:99", "Linglitel的Xiao", Some(false), None);
        let rotated = fake_ble(
            "AA:BB:CC:DD:EE:02",
            "Linglitel的Xiao",
            Some(true),
            Some("deadbeef"),
        );
        let renamed_lan = fake_lan("Renamed Phone", Some(true), Some("deadbeef"));

        assert!(match_saved_peer(&saved, &[], &[wrong_account], &cfg).is_none());
        let (peer, ble_addr) =
            match_saved_peer(&saved, &[renamed_lan], &[rotated], &cfg).expect("matched peer");
        assert_eq!(ble_addr.as_deref(), Some("AA:BB:CC:DD:EE:02"));
        assert!(matches!(peer, Peer::Nearby { lan: Some(_), .. }));

        // LAN disabled omits LAN endpoint even when advertising_id matches.
        let no_lan_cfg = Config {
            lan_adapter_id: None,
            ..cfg
        };
        let rotated = fake_ble(
            "AA:BB:CC:DD:EE:02",
            "Linglitel的Xiao",
            Some(true),
            Some("deadbeef"),
        );
        let renamed_lan = fake_lan("Renamed Phone", Some(true), Some("deadbeef"));
        let (peer, _) =
            match_saved_peer(&saved, &[renamed_lan], &[rotated], &no_lan_cfg).expect("ble peer");
        assert!(matches!(peer, Peer::Nearby { lan: None, .. }));
    }

    #[test]
    fn ble_prefix_matching_rejects_short_name_collisions() {
        assert!(ble_name_matches_full("Xiaomi 14", "xiaomi 14"));
        assert!(!ble_name_matches_full("Xiaomi 14", "Xiaomi 14 Pro"));
        assert!(ble_name_matches_full(
            "Linglitel的Xiao",
            "Linglitel的Xiaomi 14 Ultra"
        ));
    }

    #[test]
    fn detects_auth_rejection_in_direct_and_stringified_errors() {
        let direct = anyhow::Error::new(AuthRejection::Code(7));
        let wrapped = anyhow::anyhow!("handshake failed: peer rejected account authentication");
        let other = anyhow::anyhow!("LAN physical sync timed out");
        assert!(is_auth_rejection(&direct));
        assert!(is_auth_rejection(&wrapped));
        assert!(!is_auth_rejection(&other));
    }
}
