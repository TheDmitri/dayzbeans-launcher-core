//! Ported vectors from `event-reminder-policy.spec.ts`,
//! `mod-update-tracker.spec.ts`, `deep-sleep-policy.spec.ts`,
//! `workshop-items.spec.ts` + coverage of the dayz/mods/protocol/discord/
//! updater modules.

use std::collections::HashMap;

use launcher_core::dayz::*;
use launcher_core::deepsleep::*;
use launcher_core::discord_presence::*;
use launcher_core::mods::*;
use launcher_core::protocol::*;
use launcher_core::reminders::*;
use launcher_core::tracker::*;
use launcher_core::updater::*;
use launcher_core::workshop::*;

// ---------------------------------------------------------------- reminders

const START_ISO: &str = "2026-10-31T20:00:00Z";

fn start_ms() -> i64 {
    parse_iso_ms(START_ISO).unwrap()
}

fn reminder() -> EventReminder {
    EventReminder {
        event_id: "e1".into(),
        title: "Night raid".into(),
        server_name: Some("Beans PvE".into()),
        server_id: None,
        start_at: START_ISO.into(),
        notified: None,
    }
}

#[test]
fn schedules_for_30_min_before_start() {
    let now = start_ms() - 2 * 3_600_000;
    assert_eq!(
        plan_reminder(&reminder(), now),
        ReminderPlan::Schedule { in_ms: 2 * 3_600_000 - REMIND_BEFORE_MS }
    );
}

#[test]
fn caps_long_waits() {
    let now = start_ms() - 60 * 24 * 3_600_000;
    assert_eq!(plan_reminder(&reminder(), now), ReminderPlan::Schedule { in_ms: MAX_TIMER_MS });
}

#[test]
fn notifies_inside_window_and_shortly_after_missed_start() {
    assert_eq!(plan_reminder(&reminder(), start_ms() - 10 * 60_000), ReminderPlan::NotifyNow);
    assert_eq!(plan_reminder(&reminder(), start_ms() + LATE_GRACE_MS as i64 - 1), ReminderPlan::NotifyNow);
}

#[test]
fn drops_reminder_missed_through_shutdown() {
    assert_eq!(plan_reminder(&reminder(), start_ms() + LATE_GRACE_MS as i64 + 1), ReminderPlan::Drop);
}

#[test]
fn keeps_fired_then_drops() {
    let fired = EventReminder { notified: Some(true), ..reminder() };
    assert_eq!(plan_reminder(&fired, start_ms() + 60_000), ReminderPlan::Keep);
    assert_eq!(plan_reminder(&fired, start_ms() + KEEP_AFTER_START_MS as i64 + 1), ReminderPlan::Drop);
}

#[test]
fn drops_garbage_dates() {
    let mut r = reminder();
    r.start_at = "soon".into();
    assert_eq!(plan_reminder(&r, start_ms()), ReminderPlan::Drop);
}

#[test]
fn iso_without_seconds_and_non_ascii_input() {
    assert_eq!(parse_iso_ms("2026-11-07T20:00Z"), parse_iso_ms("2026-11-07T20:00:00Z"));
    assert!(parse_iso_ms("2026-11-07T20:00Z").is_some());
    assert_eq!(parse_iso_ms("2026-11-07T21:00+01:00"), parse_iso_ms("2026-11-07T20:00Z"));
    // Multi-byte characters at the slice offsets used to panic.
    assert_eq!(parse_iso_ms("2026-11-0\u{e9}T20:00:00Z"), None);
    assert_eq!(parse_iso_ms("2026-11-07T2\u{e9}:00:00Z"), None);
    assert_eq!(parse_iso_ms("\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}"), None);
}

#[test]
fn words_notification_from_time_left() {
    assert_eq!(
        reminder_text(&reminder(), start_ms() - REMIND_BEFORE_MS as i64).1,
        "Night raid on Beans PvE starts in 30 min."
    );
    assert_eq!(reminder_text(&reminder(), start_ms()).1, "Night raid on Beans PvE is starting now.");
    assert_eq!(
        reminder_text(&reminder(), start_ms() + 10 * 60_000).1,
        "Night raid on Beans PvE started 10 min ago."
    );
}

#[test]
fn plan_on_set_skips_os_notification_inside_window() {
    assert_eq!(plan_on_set(&reminder(), start_ms() - 10 * 60_000), ReminderPlan::MarkNotified);
    assert_eq!(
        plan_on_set(&reminder(), start_ms() - 2 * 3_600_000),
        ReminderPlan::Schedule { in_ms: 2 * 3_600_000 - REMIND_BEFORE_MS }
    );
}

#[test]
fn reconcile_takes_new_title_and_start() {
    let now = start_ms() - 2 * 24 * 3_600_000;
    let mut stored = HashMap::new();
    stored.insert("e1".to_string(), reminder());
    let moved = "2026-10-31T22:00:00.000Z";
    let result = reconcile_reminders(
        stored,
        &[FreshEvent {
            event_id: "e1".into(),
            title: "Night raid II".into(),
            start_at: moved.into(),
            server_name: None,
            server_id: Some(7),
        }],
        true,
        now,
    );
    assert_eq!(result.updated, vec!["e1"]);
    let r = &result.reminders["e1"];
    assert_eq!(r.title, "Night raid II");
    assert_eq!(r.start_at, "2026-10-31T22:00:00.000Z");
    assert_eq!(r.server_id, Some(7));
}

#[test]
fn reconcile_rearms_fired_reminder_when_event_moved_later() {
    let mut stored = HashMap::new();
    stored.insert("e1".to_string(), EventReminder { notified: Some(true), ..reminder() });
    let later = "2026-10-31T23:00:00.000Z"; // start + 3h
    let result = reconcile_reminders(
        stored,
        &[FreshEvent {
            event_id: "e1".into(),
            title: "Night raid".into(),
            start_at: later.into(),
            server_name: None,
            server_id: None,
        }],
        true,
        start_ms() - 20 * 60_000,
    );
    assert_eq!(result.reminders["e1"].notified, Some(false));
}

#[test]
fn reconcile_reports_nothing_when_nothing_changed() {
    let now = start_ms() - 2 * 24 * 3_600_000;
    let mut stored = HashMap::new();
    stored.insert("e1".to_string(), reminder());
    let result = reconcile_reminders(
        stored,
        &[FreshEvent {
            event_id: "e1".into(),
            title: "Night raid".into(),
            start_at: START_ISO.into(),
            server_name: Some("Beans PvE".into()),
            server_id: None,
        }],
        true,
        now,
    );
    assert!(result.updated.is_empty());
    assert!(result.dropped.is_empty());
}

#[test]
fn reconcile_drops_missing_event_only_when_list_is_complete() {
    let now = start_ms() - 2 * 24 * 3_600_000;
    let mut stored = HashMap::new();
    stored.insert("e1".to_string(), reminder());
    assert_eq!(reconcile_reminders(stored.clone(), &[], true, now).dropped, vec!["e1"]);
    assert!(reconcile_reminders(stored.clone(), &[], false, now).reminders.contains_key("e1"));
    assert!(reconcile_reminders(stored.clone(), &[], true, start_ms() - EVENTS_WINDOW_MS as i64 - 60_000).dropped.is_empty());
    assert!(reconcile_reminders(stored, &[], true, start_ms() + 60_000).dropped.is_empty());
}

#[test]
fn notification_click_routes_to_event_and_server() {
    let with_server = EventReminder { server_id: Some(42), ..reminder() };
    assert_eq!(open_request_for(&with_server), serde_json::json!({ "eventId": "e1", "serverId": 42 }));
    assert_eq!(open_request_for(&reminder()), serde_json::json!({ "eventId": "e1" }));
}

// ----------------------------------------------------------------- tracker

const ID: &str = "1559212036";

fn idle() -> ObservedState {
    ObservedState { is_installed: true, is_downloading: false, needs_update_flag: false }
}
fn downloading() -> ObservedState {
    ObservedState { is_installed: true, is_downloading: true, needs_update_flag: false }
}

#[test]
fn metadata_only_once_grace_is_over() {
    let t = ModUpdateTracker::new();
    t.note_download_requested(ID, 0);
    t.note_download_requested(ID, RETRIGGER_QUIET_MS);
    assert!(!t.observe_state(ID, idle(), METADATA_ONLY_GRACE_MS - 1));
    assert!(t.observe_state(ID, idle(), METADATA_ONLY_GRACE_MS));
    // Judged once, then forgotten.
    assert!(!t.observe_state(ID, idle(), METADATA_ONLY_GRACE_MS + 1000));
}

#[test]
fn no_judgement_on_single_unanswered_request() {
    let t = ModUpdateTracker::new();
    t.note_download_requested(ID, 0);
    assert!(!t.observe_state(ID, idle(), METADATA_ONLY_GRACE_MS * 2));
}

/// A clock stepped back (NTP, manual change) must not underflow the u64 ages.
#[test]
fn clock_stepping_back_does_not_panic() {
    let t = ModUpdateTracker::new();
    t.note_download_requested(ID, 1_000_000);
    t.note_download_requested(ID, 10);
    assert!(!t.observe_state(ID, idle(), 0));
    assert!(!t.observe_state(ID, downloading(), 5));
}

#[test]
fn re_request_too_soon_tells_nothing() {
    let t = ModUpdateTracker::new();
    t.note_download_requested(ID, 0);
    t.note_download_requested(ID, 500);
    assert!(!t.observe_state(ID, idle(), METADATA_ONLY_GRACE_MS));
}

#[test]
fn re_request_gets_own_quiet_period() {
    let t = ModUpdateTracker::new();
    t.note_download_requested(ID, 0);
    t.note_download_requested(ID, METADATA_ONLY_GRACE_MS - 1000);
    assert!(!t.observe_state(ID, idle(), METADATA_ONLY_GRACE_MS));
    assert!(t.observe_state(ID, idle(), METADATA_ONLY_GRACE_MS - 1000 + RETRIGGER_QUIET_MS));
}

#[test]
fn never_metadata_only_once_retrigger_gets_it_going() {
    let t = ModUpdateTracker::new();
    t.note_download_requested(ID, 0);
    t.observe_state(ID, idle(), RETRIGGER_QUIET_MS - 1);
    t.note_download_requested(ID, RETRIGGER_QUIET_MS);
    assert!(!t.observe_state(ID, downloading(), RETRIGGER_QUIET_MS + 2_000));
    assert!(!t.observe_state(ID, idle(), METADATA_ONLY_GRACE_MS * 2));
}

#[test]
fn real_download_never_metadata_only() {
    let t = ModUpdateTracker::new();
    t.note_download_requested(ID, 0);
    assert!(!t.observe_state(ID, downloading(), 5_000));
    assert!(!t.observe_state(ID, idle(), METADATA_ONLY_GRACE_MS + 5_000));
}

#[test]
fn queued_item_is_activity() {
    let t = ModUpdateTracker::new();
    t.note_download_requested(ID, 0);
    let queued = ObservedState { needs_update_flag: true, ..idle() };
    assert!(!t.observe_state(ID, queued, 10_000));
    assert!(!t.observe_state(ID, idle(), METADATA_ONLY_GRACE_MS * 2));
}

#[test]
fn grace_not_restarted_by_retriggers() {
    let t = ModUpdateTracker::new();
    t.note_download_requested(ID, 0);
    t.observe_state(ID, idle(), 10_000);
    t.note_download_requested(ID, 20_000);
    t.note_download_requested(ID, 30_000);
    assert!(t.observe_state(ID, idle(), METADATA_ONLY_GRACE_MS));
}

#[test]
fn unwatched_request_is_forgotten_not_judged() {
    let t = ModUpdateTracker::new();
    t.note_download_requested(ID, 0);
    assert!(!t.observe_state(ID, idle(), REQUEST_EXPIRY_MS + 1));
}

#[test]
fn no_pending_request_ignored() {
    let t = ModUpdateTracker::new();
    assert!(!t.observe_state(ID, idle(), METADATA_ONLY_GRACE_MS * 10));
}

#[test]
fn waits_while_not_installed() {
    let t = ModUpdateTracker::new();
    t.note_download_requested(ID, 0);
    t.note_download_requested(ID, RETRIGGER_QUIET_MS);
    let not_installed = ObservedState { is_installed: false, ..idle() };
    assert!(!t.observe_state(ID, not_installed, METADATA_ONLY_GRACE_MS));
}

#[test]
fn acknowledgement_only_moves_forward() {
    let dir = tempfile_dir();
    let store = launcher_core::store::JsonStore::open(dir.join("s.json")).unwrap();
    let t = ModUpdateTracker::new();
    t.acknowledge_timestamp(ID, 2000, &store);
    t.acknowledge_timestamp(ID, 1000, &store);
    assert_eq!(t.acknowledged_timestamp(ID, &store), 2000);
}

#[test]
fn acknowledgements_survive_restart() {
    let dir = tempfile_dir();
    {
        let store = launcher_core::store::JsonStore::open(dir.join("s.json")).unwrap();
        let t = ModUpdateTracker::new();
        t.acknowledge_timestamp(ID, 1_700_000_000, &store);
    }
    let store = launcher_core::store::JsonStore::open(dir.join("s.json")).unwrap();
    let t = ModUpdateTracker::new();
    assert_eq!(t.acknowledged_timestamp(ID, &store), 1_700_000_000);
    assert_eq!(t.acknowledged_timestamp("other", &store), 0);
}

#[test]
fn empty_timestamp_ignored() {
    let dir = tempfile_dir();
    let store = launcher_core::store::JsonStore::open(dir.join("s.json")).unwrap();
    let t = ModUpdateTracker::new();
    t.acknowledge_timestamp(ID, 0, &store);
    assert_eq!(t.acknowledged_timestamp(ID, &store), 0);
}

/// A fresh directory per call. Tests run in parallel threads of one process, so the pid
/// alone is shared, and the clock is no better: Windows ticks in 100 ns steps, so two
/// threads could get the same name and share (then delete) each other's files.
fn tempfile_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "dzl-test-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// --------------------------------------------------------------- deep sleep

fn base() -> DeepSleepInputs {
    DeepSleepInputs {
        focused: false,
        hidden_to_tray: false,
        away_ms: 60_000,
        game_running_checks: 0,
        join_active: false,
    }
}

#[test]
fn sleeps_once_dayz_seen_running_twice() {
    assert!(!should_deep_sleep(DeepSleepInputs { game_running_checks: 1, ..base() }));
    assert!(should_deep_sleep(DeepSleepInputs { game_running_checks: 2, ..base() }));
}

#[test]
fn never_sleeps_while_player_uses_window() {
    assert!(!should_deep_sleep(DeepSleepInputs { focused: true, game_running_checks: 5, ..base() }));
}

#[test]
fn never_sleeps_during_join() {
    assert!(!should_deep_sleep(DeepSleepInputs { game_running_checks: 5, join_active: true, ..base() }));
}

#[test]
fn minimised_window_without_game_is_left_alone() {
    assert!(!should_deep_sleep(DeepSleepInputs { away_ms: 10 * TRAY_IDLE_BEFORE_SLEEP_MS, ..base() }));
}

#[test]
fn sleeps_tray_window_left_long_enough() {
    let tray = DeepSleepInputs { hidden_to_tray: true, ..base() };
    assert!(!should_deep_sleep(DeepSleepInputs { away_ms: TRAY_IDLE_BEFORE_SLEEP_MS - 1, ..tray }));
    assert!(should_deep_sleep(DeepSleepInputs { away_ms: TRAY_IDLE_BEFORE_SLEEP_MS, ..tray }));
}

#[test]
fn wake_url_keeps_route_and_flags_wake() {
    let entry = "file:///C:/app/browser/index.html";
    assert_eq!(
        wake_url(entry, "file:///C:/app/browser/#/servers?map=chernarus"),
        "file:///C:/app/browser/index.html?wake=1#/servers?map=chernarus"
    );
    assert_eq!(wake_url(entry, "file:///C:/app/browser/"), "file:///C:/app/browser/index.html?wake=1");
    assert_eq!(wake_url("http://localhost:4200", "http://localhost:4200/#/mods"), "http://localhost:4200?wake=1#/mods");
    assert_eq!(
        wake_url("http://localhost:4200/?x=1", "http://localhost:4200/?x=1#/a"),
        "http://localhost:4200/?x=1&wake=1#/a"
    );
}

// ---------------------------------------------------------------- workshop

fn item(id: u64, time_updated: u64) -> Option<(u64, String, u64)> {
    Some((id, format!("Mod {id}"), time_updated))
}

#[test]
fn asks_steam_once_per_page_not_per_item() {
    let ids: Vec<String> = (0..WORKSHOP_QUERY_PAGE_SIZE + 3).map(|i| (1000 + i).to_string()).collect();
    let mut calls = 0;
    let summaries = query_workshop_items(
        |page: &[u64]| {
            calls += 1;
            Ok(page.iter().map(|id| item(*id, 1_700_000_000)).collect())
        },
        &ids,
    );
    assert_eq!(calls, 2);
    assert_eq!(summaries.len(), ids.len());
    assert_eq!(
        summaries.get("1002"),
        Some(&WorkshopItemSummary { title: "Mod 1002".into(), time_updated: 1_700_000_000 })
    );
}

#[test]
fn keys_by_returned_id_whatever_the_order() {
    let get = |_: &[u64]| Ok(vec![item(2, 200), None, item(1, 100)]);
    let summaries = query_workshop_items(get, &["1".into(), "2".into(), "3".into()]);
    assert_eq!(summaries.get("1").unwrap().time_updated, 100);
    assert_eq!(summaries.get("2").unwrap().time_updated, 200);
    assert_eq!(summaries.get("3"), Some(&WorkshopItemSummary::default()));
}

#[test]
fn failed_page_leaves_ids_out() {
    let summaries = query_workshop_items(|_: &[u64]| Err("offline".into()), &["1".into(), "2".into()]);
    assert!(summaries.is_empty());
}

// -------------------------------------------------------------------- dayz

#[test]
fn splits_launch_params_with_quotes() {
    assert_eq!(
        split_launch_params("-nosplash -profiles=\"C:\\My Dir\\DayZ\" -name=\"Surv ivor\""),
        vec!["-nosplash", "-profiles=C:\\My Dir\\DayZ", "-name=Surv ivor"]
    );
    assert!(split_launch_params("   ").is_empty());
}

#[test]
fn redacts_password_in_logs() {
    let args = vec!["-connect=1.2.3.4".to_string(), "-password=hunter2".to_string(), "-mod=@cf".to_string()];
    let log = redact_args_for_log(&args);
    assert!(log.contains("-password=<redacted>"));
    assert!(!log.contains("hunter2"));
    assert!(log.contains("-connect=1.2.3.4"));
}

#[test]
fn validates_and_fixes_dayz_path() {
    // A wrong exe next to a real DayZ_BE.exe corrects to the dir.
    let dir = tempfile_dir().join("DayZ");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("DayZ_BE.exe"), b"x").unwrap();
    std::fs::write(dir.join("DayZ_x64.exe"), b"x").unwrap();

    let v = validate_and_fix_dayz_path(dir.join("DayZ_x64.exe").to_str().unwrap(), launcher_core::vdf::Edition::Stable);
    assert!(v.valid);
    assert_eq!(v.corrected_path.unwrap(), dir);

    // Pointing at the right exe is already valid.
    let v = validate_and_fix_dayz_path(dir.join("DayZ_BE.exe").to_str().unwrap(), launcher_core::vdf::Edition::Stable);
    assert!(v.valid);
    assert_eq!(v.corrected_path.unwrap(), dir);

    // Pointing at the DayZ dir itself is valid.
    let v = validate_and_fix_dayz_path(dir.to_str().unwrap(), launcher_core::vdf::Edition::Stable);
    assert!(v.valid);

    // A dir with no DayZ_BE.exe is not.
    let v = validate_and_fix_dayz_path(tempfile_dir().to_str().unwrap(), launcher_core::vdf::Edition::Stable);
    assert!(!v.valid);
}

/// A wrong exe under `steamapps/common` is fixed up to the edition's own
/// folder (`DayZ Exp` for Experimental), and a non-ASCII path before `common`
/// (İ lowercases to a longer string) no longer shifts the slice.
#[test]
fn fixes_up_wrong_exe_to_the_edition_folder() {
    let common = tempfile_dir().join("\u{130}stanbul").join("steamapps").join("common");
    let exp = common.join("DayZ Exp");
    let other = common.join("Other");
    std::fs::create_dir_all(&exp).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(exp.join("DayZ_BE.exe"), b"x").unwrap();
    std::fs::write(other.join("Game.exe"), b"x").unwrap();

    let v = validate_and_fix_dayz_path(
        other.join("Game.exe").to_str().unwrap(),
        launcher_core::vdf::Edition::Experimental,
    );
    assert!(v.valid);
    assert_eq!(v.corrected_path.unwrap(), exp);
}

#[test]
fn profile_name_from_entries() {
    assert_eq!(profile_name_from_entry("Survivor_settings.dayzprofile"), Some("Survivor".into()));
    assert_eq!(profile_name_from_entry("Survivor.core.xml"), Some("Survivor".into()));
    assert_eq!(profile_name_from_entry("Survivor.dayz_preset_user.xml"), Some("Survivor".into()));
    assert_eq!(profile_name_from_entry("Survivor.dayz_preset_custom1.xml"), Some("Survivor".into()));
    assert_eq!(profile_name_from_entry("news.DayZProfile"), None);
    // Characters whose lowercase has another byte length (İ, the Kelvin sign).
    assert_eq!(profile_name_from_entry("\u{130}zmir_settings.dayzprofile"), Some("\u{130}zmir".into()));
    assert_eq!(profile_name_from_entry("\u{212a}elvin.dayz_preset_user.xml"), Some("\u{212a}elvin".into()));
}

#[test]
fn clone_profile_copies_suffix_files() {
    let dir = tempfile_dir().join("profiles");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Old_settings.dayzprofile"), b"a").unwrap();
    std::fs::write(dir.join("Old.core.xml"), b"b").unwrap();
    std::fs::write(dir.join("SomeoneElse_settings.dayzprofile"), b"c").unwrap();
    std::fs::write(dir.join("news.DayZProfile"), b"d").unwrap();

    let dir_s = dir.to_str().unwrap().to_string();
    let store = launcher_core::store::JsonStore::open(tempfile_dir().join("s.json")).unwrap();
    let res = clone_dayz_profile(&store, "Old", &dir_s, "New Name");
    assert_eq!(res.get("success").unwrap().as_bool(), Some(true));
    assert!(dir.join("New Name_settings.dayzprofile").exists());
    assert!(dir.join("New Name.core.xml").exists());

    // Same-name clone is refused.
    let res = clone_dayz_profile(&store, "Old", &dir_s, "Old");
    assert_eq!(res.get("success").unwrap().as_bool(), Some(false));
}

/// The source name matches on-disk files case-insensitively; when the case
/// differs on a letter of another byte length (Kelvin sign vs `k`), the suffix
/// must still be cut at the file's own offset.
#[test]
fn clone_profile_with_non_ascii_case_difference() {
    let dir = tempfile_dir().join("profiles-\u{130}");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("\u{212a}elvin_settings.dayzprofile"), b"a").unwrap();
    std::fs::write(dir.join("\u{212a}elvin.core.xml"), b"b").unwrap();

    let store = launcher_core::store::JsonStore::open(tempfile_dir().join("s.json")).unwrap();
    let res = clone_dayz_profile(&store, "kelvin", dir.to_str().unwrap(), "New");
    assert_eq!(res.get("success").unwrap().as_bool(), Some(true), "{res}");
    assert!(dir.join("New_settings.dayzprofile").exists());
    assert!(dir.join("New.core.xml").exists());
}

#[test]
fn validates_profile_names() {
    assert!(validate_profile_name("").is_err());
    assert!(validate_profile_name("a").is_ok());
    assert!(validate_profile_name("bad/name").is_err());
    assert!(validate_profile_name(&"x".repeat(33)).is_err());
    assert!(validate_profile_name("dot.").is_err());
}

// -------------------------------------------------------------------- mods

#[test]
fn decodes_item_state_bits() {
    let s = decode_item_state(item_state::SUBSCRIBED | item_state::INSTALLED);
    assert!(s.subscribed && s.installed);
    assert!(!s.downloading && !s.needs_update);
}

#[test]
fn freshness_uses_timestamps_not_flags_only() {
    // Installed, workshop newer than disk: needs update even without the flag.
    let f = assess_freshness(FreshnessInput {
        state: item_state::SUBSCRIBED | item_state::INSTALLED,
        installed_at_secs: 1_000,
        workshop_updated_secs: 2_000,
        acknowledged_secs: 0,
        bytes_downloaded: 0,
        bytes_total: 0,
    });
    assert!(f.needs_update);
    assert!(!f.is_up_to_date);

    // Same but acknowledged: metadata-only edit, counts as up to date.
    let f = assess_freshness(FreshnessInput {
        state: item_state::SUBSCRIBED | item_state::INSTALLED,
        installed_at_secs: 1_000,
        workshop_updated_secs: 2_000,
        acknowledged_secs: 2_000,
        bytes_downloaded: 0,
        bytes_total: 0,
    });
    assert!(!f.needs_update);
    assert!(f.is_up_to_date);

    // Downloading is never up to date.
    let f = assess_freshness(FreshnessInput {
        state: item_state::SUBSCRIBED | item_state::INSTALLED | item_state::DOWNLOADING,
        installed_at_secs: 1_000,
        workshop_updated_secs: 0,
        acknowledged_secs: 0,
        bytes_downloaded: 5,
        bytes_total: 10,
    });
    assert!(f.is_downloading);
    assert!(!f.is_up_to_date);
    assert_eq!(f.progress, 50);
}

#[test]
fn link_naming_matches_platform_convention() {
    let dir = std::path::PathBuf::from("/games/DayZ");
    let p = link_path_for(&dir, 1559212036);
    if cfg!(windows) {
        assert_eq!(p, dir.join("!dzbl").join("@1559212036"));
    } else {
        assert_eq!(p, dir.join("@1559212036"));
    }
    assert_eq!(mod_arg_entry(&dir, 1559212036), "@1559212036");
    let local = local_link_path(&dir, "@dzbl_local_test");
    if cfg!(windows) {
        assert_eq!(local, dir.join("!dzbl-local").join("@dzbl_local_test"));
    } else {
        assert_eq!(local, dir.join("@dzbl_local_test"));
    }
}

/// Linux layout (links in the DayZ root, made with symlink); Windows keeps them
/// in !dzbl and is covered by `directory_links`.
#[cfg(unix)]
#[test]
fn owned_links_lists_workshop_and_local() {
    let dir = tempfile_dir();
    let workshop = dir.join("@1559212036");
    let local = dir.join("@dzbl_local_test");
    let other = dir.join("addons");
    std::fs::create_dir_all(&other).unwrap();
    let target = tempfile_dir().join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, &workshop).unwrap();
    std::os::unix::fs::symlink(&target, &local).unwrap();
    let owned = list_owned_links(&dir);
    assert!(owned.contains(&workshop) && owned.contains(&local));
    assert!(!owned.contains(&other));

    // A dangling link is an orphan.
    let dangling = dir.join("@999999");
    std::os::unix::fs::symlink(dir.join("gone"), &dangling).unwrap();
    assert!(find_orphans(&dir).contains(&dangling));
}

#[test]
fn download_sessions_track_and_cancel() {
    let s = DownloadSessions::new();
    assert!(s.begin(1, 1000));
    assert!(!s.begin(1, 2000)); // already active
    assert!(s.cancel(1));
    assert!(s.is_cancelled(1));
    assert!(s.active().is_empty());
    // A stale session is taken over.
    assert!(s.begin(1, 40 * 60_000));
    assert!(!s.is_cancelled(1));
}

// ---------------------------------------------------------------- protocol

#[test]
fn parses_allowed_protocol_urls() {
    let a = parse_protocol_url("dayzbeans://server/connect/1.2.3.4:2302").unwrap();
    assert_eq!(a.action, "server");
    assert_eq!(a.params, vec!["connect", "1.2.3.4:2302"]);

    let a = parse_protocol_url("dayzbeans://mod/subscribe/1559212036").unwrap();
    assert_eq!(a.action, "mod");

    let a = parse_protocol_url("dayzbeans://navigate/servers?map=chernarus&x=1").unwrap();
    assert_eq!(a.params, vec!["servers"]);
    assert_eq!(a.query.get("map").unwrap(), "chernarus");
    assert_eq!(a.query.get("x").unwrap(), "1");

    assert!(parse_protocol_url("dayzbeans://event/42").is_some());
    assert!(parse_protocol_url("dayzbeans://article/7").is_some());
}

#[test]
fn rejects_unknown_and_malformed_protocol_urls() {
    assert!(parse_protocol_url("dayzbeans://delete/everything").is_none());
    assert!(parse_protocol_url("dayzbeans://server/connect/").is_none());
    assert!(parse_protocol_url("dayzbeans://mod/subscribe/abc").is_none());
    assert!(parse_protocol_url("https://evil.com").is_none());
    assert!(parse_protocol_url("dayzbeans://server/connect/../etc").is_none());
    // query cannot inject proto keys
    let a = parse_protocol_url("dayzbeans://navigate/servers?__proto__=x").unwrap();
    assert!(!a.query.contains_key("__proto__"));
}

// ------------------------------------------------------------------ discord

#[test]
fn presence_states_render() {
    let data = serde_json::json!({
        "state": "playing",
        "serverName": "Beans PvP — wipe day",
        "serverIp": "1.2.3.4",
        "serverPort": 2302,
        "playerCount": 30,
        "maxPlayers": 60
    });
    let p = build_presence(&data, false, 1000);
    assert_eq!(p["details"], "Playing DayZ");
    assert_eq!(p["state"], "Beans PvP — wipe day");
    let buttons = p["buttons"].as_array().unwrap();
    assert!(buttons.iter().any(|b| b["label"] == "Join Server"));

    // hidden server details: generic state, no join button
    let p = build_presence(&data, true, 1000);
    assert_eq!(p["state"], "30/60 players");
    let buttons = p["buttons"].as_array().unwrap();
    assert!(!buttons.iter().any(|b| b["label"] == "Join Server"));

    // premium server shows its name in the large image text when not hidden
    let data = serde_json::json!({ "state": "playing", "serverName": "Premium", "isPremiumServer": true });
    let p = build_presence(&data, false, 1000);
    assert_eq!(p["largeImageText"], "Premium");
    let p = build_presence(&data, true, 1000);
    assert_eq!(p["largeImageText"], "DayZ Beans Launcher");
}

#[test]
fn ipc_activity_is_the_raw_discord_shape() {
    let data = serde_json::json!({ "state": "browsing" });
    let a = to_ipc_activity(&build_presence(&data, false, 1000), 2000);
    assert_eq!(a["details"], "Browsing Servers");
    assert_eq!(a["timestamps"]["start"], 1000);
    assert_eq!(a["assets"]["large_image"], "dayz_beans_launcher");
    assert_eq!(a["assets"]["small_text"], "DayZ");
    assert_eq!(a["created_at"], 2000);
    assert_eq!(a["buttons"][0]["label"], "Get DayZ Beans Launcher");
    // None of the library-side camelCase keys reach the socket
    for key in ["startTimestamp", "largeImageKey", "largeImageText", "smallImageKey", "smallImageText"] {
        assert!(a.get(key).is_none(), "{key} leaked");
    }
}

// ----------------------------------------------------------------- updater

#[test]
fn compares_versions_like_the_ts() {
    assert_eq!(compare_versions("1.6.1", "1.6.0"), 1);
    assert_eq!(compare_versions("1.6.1", "1.6.1"), 0);
    assert_eq!(compare_versions("1.6.1", "1.7.0"), -1);
    assert_eq!(compare_versions("v1.6.1", "1.6.10"), -1);
}

#[test]
fn update_manifest_parses_backend_dto() {
    let dto: LauncherVersionDto = serde_json::from_str(
        r#"{"version":"1.7.0","downloadUrl":"https://x/y.AppImage","changelog":"stuff","fileSize":123,"fileChecksum":"ab12","mandatory":true,"isNewerThanCurrent":true}"#,
    )
    .unwrap();
    assert_eq!(dto.version, "1.7.0");
    assert!(dto.mandatory);
    assert_eq!(dto.file_checksum, "ab12");
}

#[test]
fn download_path_sanitizes_version() {
    let p = download_path("1.7.0-beta/../x", "linux");
    assert!(p.to_string_lossy().contains("DayZBeansLauncher-1.7.0-beta"));
    assert!(p.to_string_lossy().ends_with(".AppImage"));
    let w = download_path("1.7.0", "windows");
    assert!(w.to_string_lossy().ends_with(".exe"));
}

#[test]
fn download_path_is_per_user_not_shared_temp() {
    let p = download_path("1.7.0", "linux");
    if let Some(cache) = dirs::cache_dir() {
        assert!(p.starts_with(cache), "{} should live in the user cache", p.display());
    }
}

#[test]
fn self_update_swaps_the_file_by_rename() {
    let root = std::env::temp_dir().join(format!("dzbl-selfupdate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let (new, current) = (root.join("dl.AppImage"), root.join("Launcher.AppImage"));
    std::fs::write(&new, b"new build").unwrap();
    std::fs::write(&current, b"old").unwrap();
    // Keep the old file open, like the running AppImage: its inode must not change under us.
    let held = std::fs::read(&current).unwrap();

    replace_file_atomically(&new, &current).unwrap();
    assert_eq!(std::fs::read(&current).unwrap(), b"new build");
    assert_eq!(held, b"old");
    assert!(!root.join("Launcher.AppImage.new").exists(), "no staging file left behind");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&current).unwrap().permissions().mode() & 0o777, 0o755);
    }
    let _ = std::fs::remove_dir_all(&root);
}

mod appimage_env {
    use launcher_core::platform::appimage_env_scrub;

    fn get<'a>(edits: &'a [(String, Option<String>)], k: &str) -> Option<&'a Option<String>> {
        edits.iter().find(|(key, _)| key == k).map(|(_, v)| v)
    }

    #[test]
    fn strips_the_mount_from_lists_and_drops_mount_vars() {
        let vars = vec![
            ("PATH".to_string(), "/tmp/.mount_x/usr/bin:/usr/bin:/bin".to_string()),
            ("XDG_DATA_DIRS".to_string(), "/tmp/.mount_x/usr/share:/usr/share".to_string()),
            ("LD_LIBRARY_PATH".to_string(), "/tmp/.mount_x/usr/lib".to_string()),
            ("GST_PLUGIN_SYSTEM_PATH_1_0".to_string(), "/tmp/.mount_x/usr/lib/gstreamer-1.0".to_string()),
            ("APPIMAGE".to_string(), "/home/u/launcher.AppImage".to_string()),
            ("HOME".to_string(), "/home/u".to_string()),
            ("DISPLAY".to_string(), ":0".to_string()),
            ("OTHER".to_string(), "/tmp/.mount_xyz/not-ours".to_string()),
        ];
        let edits = appimage_env_scrub(vars, "/tmp/.mount_x/");
        assert_eq!(get(&edits, "PATH"), Some(&Some("/usr/bin:/bin".to_string())));
        assert_eq!(get(&edits, "XDG_DATA_DIRS"), Some(&Some("/usr/share".to_string())));
        assert_eq!(get(&edits, "LD_LIBRARY_PATH"), Some(&None));
        assert_eq!(get(&edits, "GST_PLUGIN_SYSTEM_PATH_1_0"), Some(&None));
        assert_eq!(get(&edits, "APPIMAGE"), Some(&None));
        assert_eq!(get(&edits, "HOME"), None);
        assert_eq!(get(&edits, "DISPLAY"), None);
        assert_eq!(get(&edits, "OTHER"), None, "a sibling mount is not ours");
    }

    #[test]
    fn no_appdir_no_edits() {
        let vars = vec![("PATH".to_string(), "/usr/bin".to_string())];
        assert!(appimage_env_scrub(vars, "").is_empty());
    }
}

mod link_paths {
    use launcher_core::platform::strip_verbatim_prefix;

    #[test]
    fn junction_targets_compare_as_plain_paths() {
        assert_eq!(strip_verbatim_prefix(r"\\?\C:\Steam\workshop\1559212036"), r"C:\Steam\workshop\1559212036");
        assert_eq!(strip_verbatim_prefix(r"\??\D:\Games\x"), r"D:\Games\x");
        assert_eq!(strip_verbatim_prefix(r"\\?\UNC\nas\share\x"), r"\\nas\share\x");
        assert_eq!(strip_verbatim_prefix("/home/u/.steam/x"), "/home/u/.steam/x");
    }

    /// A scanned directory is what the UI persists as `settings.profilesPath`,
    /// and from there it becomes `-profiles=`. `canonicalize` returns verbatim
    /// paths on Windows, which the engine cannot parse — the scan must hand
    /// back a plain path.
    #[test]
    fn scanned_profile_directories_are_plain() {
        let dir = std::env::temp_dir().join(format!(
            "dzbl-profile-scan-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Brbap_settings.DayZProfile"), b"x").unwrap();

        let store =
            launcher_core::store::JsonStore::open(dir.join("config.json")).unwrap();
        store
            .set(
                "settings.profilesPath",
                Some(serde_json::json!(dir.to_string_lossy())),
            )
            .unwrap();

        let scanned = launcher_core::dayz::scan_dayz_profiles(&store);
        let found = scanned["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "Brbap")
            .expect("the profile written above is scanned");

        let directory = found["directory"].as_str().unwrap();
        assert!(
            !directory.starts_with(r"\\?\") && !directory.starts_with(r"\??\"),
            "scan leaked a verbatim path: {directory}"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    /// `isDefaultDirectory` decides whether the UI persists a `-profiles=` path
    /// at all, so a profile sitting in the default directory must be flagged
    /// default. The precondition is read off the disk rather than by matching
    /// the reported directory string: the bug this guards against corrupts that
    /// very string, which would make a string-matched test vacuously pass.
    /// Skipped where the default location holds no profiles (clean CI runners).
    #[test]
    fn a_profile_in_the_default_directory_is_flagged_default() {
        let dir = std::env::temp_dir().join(format!(
            "dzbl-default-dir-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store =
            launcher_core::store::JsonStore::open(dir.join("config.json")).unwrap();

        let scanned = launcher_core::dayz::scan_dayz_profiles(&store);
        let default_path = scanned["defaultProfilesPath"].as_str().unwrap();

        assert!(
            !default_path.starts_with(r"\\?\"),
            "the reported default path is verbatim: {default_path}"
        );

        // Does the default directory actually hold a profile, on disk?
        let has_profile_on_disk = std::fs::read_dir(default_path)
            .map(|entries| {
                entries.flatten().any(|e| {
                    launcher_core::dayz::profile_name_from_entry(
                        &e.file_name().to_string_lossy(),
                    )
                    .is_some()
                })
            })
            .unwrap_or(false);

        if has_profile_on_disk {
            let flagged = scanned["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["isDefaultDirectory"] == true);
            assert!(
                flagged,
                "{default_path} holds a profile on disk, yet no scanned profile \
                 was flagged default — the UI will persist a -profiles= path it \
                 should leave empty. Scanned: {}",
                scanned["profiles"]
            );
        }

        let _ = std::fs::remove_dir_all(dir);
    }
}

mod update_integrity {
    use launcher_core::updater::{is_https_url, manifest_checksum, sha256_file, UpdateCheckResult};

    fn result(checksum: Option<&str>) -> UpdateCheckResult {
        UpdateCheckResult {
            update_available: true,
            current_version: "1.0.0".into(),
            latest_version: Some("1.1.0".into()),
            download_url: Some("https://example.com/x.exe".into()),
            release_notes: None,
            is_mandatory: None,
            file_size: None,
            checksum: checksum.map(str::to_string),
            error: None,
            install_kind: None,
            self_update: None,
            package_manager_hint: None,
        }
    }

    #[test]
    fn hashes_in_process() {
        let dir = std::env::temp_dir().join(format!("dzbl-sha-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("blob");
        std::fs::write(&f, b"abc").unwrap();
        assert_eq!(
            sha256_file(&f).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_or_malformed_checksum_is_no_checksum() {
        assert_eq!(manifest_checksum(&result(None)), None);
        assert_eq!(manifest_checksum(&result(Some(""))), None);
        assert_eq!(manifest_checksum(&result(Some("abc"))), None);
        let ok = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD";
        assert_eq!(manifest_checksum(&result(Some(ok))), Some(ok.to_ascii_lowercase()));
    }

    #[test]
    fn only_https_installers() {
        assert!(is_https_url("https://cdn.example.com/DayZBeansLauncher-1.2.0.exe"));
        assert!(!is_https_url("http://cdn.example.com/x.exe"));
        assert!(!is_https_url("file:///C:/x.exe"));
        assert!(!is_https_url("-K/etc/passwd"));
        assert!(!is_https_url("https://a b"));
    }
}

/// The real link calls, on the real filesystem: junctions on Windows, symlinks
/// elsewhere. Runs natively on each OS (the Windows run is what catches a
/// junction that remove_file cannot delete, or a `\\?\` target that never
/// compares equal).
mod directory_links {
    use launcher_core::platform::{create_directory_link, exists_or_link, remove_directory_link, strip_verbatim_prefix};

    #[test]
    fn create_read_replace_and_remove_a_link() {
        let root = std::env::temp_dir().join(format!("dzbl-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (a, b, link) = (root.join("a"), root.join("b"), root.join("@link"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("meta.cpp"), "x").unwrap();

        create_directory_link(&a, &link).unwrap();
        assert!(link.join("meta.cpp").is_file(), "the link resolves to its target");
        let target = std::fs::read_link(&link).unwrap();
        assert_eq!(strip_verbatim_prefix(&target.to_string_lossy()), a.to_string_lossy());

        // Re-pointing an existing link replaces it (the dangling-junction case)
        create_directory_link(&b, &link).unwrap();
        assert!(!link.join("meta.cpp").exists());

        remove_directory_link(&link).unwrap();
        assert!(!exists_or_link(&link), "the link is gone");
        assert!(a.join("meta.cpp").is_file(), "its old target is untouched");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_real_folder_at_the_link_name_is_refused_not_deleted() {
        let root = std::env::temp_dir().join(format!("dzbl-links-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (a, link) = (root.join("a"), root.join("@handcopied"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&link).unwrap();
        std::fs::write(link.join("mod.cpp"), "mine").unwrap();

        assert!(create_directory_link(&a, &link).is_err());
        assert!(link.join("mod.cpp").is_file(), "the player's folder survives");
        let _ = std::fs::remove_dir_all(&root);
    }
}

mod update_feed {
    use launcher_core::updater::update_check_url;

    #[test]
    fn the_tauri_build_asks_for_tauri_releases_only() {
        let url = update_check_url("https://api.example.com/api", "1.6.1", "windows", Some("ab cd"));
        assert_eq!(
            url,
            "https://api.example.com/api/launcher/latest/windows/compare/1.6.1?runtime=tauri&anonymousId=ab%20cd"
        );
        assert!(update_check_url("https://api.example.com/api", "1.6.1", "linux", None).ends_with("?runtime=tauri"));
    }
}

mod update_feed_runtime {
    use launcher_core::updater::{is_tauri_release, LauncherVersionDto};

    fn manifest(runtime: Option<&str>) -> LauncherVersionDto {
        let mut v = serde_json::json!({
            "version": "1.7.0", "downloadUrl": "https://x/setup.exe", "changelog": "",
            "fileChecksum": "ab", "isNewerThanCurrent": true,
        });
        if let Some(r) = runtime {
            v["runtime"] = serde_json::json!(r);
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn only_a_release_marked_tauri_is_an_update() {
        assert!(is_tauri_release(&manifest(Some("TAURI"))));
        assert!(!is_tauri_release(&manifest(Some("ELECTRON"))));
        // An older backend: no runtime field, and the release is the Electron one
        assert!(!is_tauri_release(&manifest(None)));
    }
}
