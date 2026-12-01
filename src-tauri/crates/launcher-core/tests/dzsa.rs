//! Ported from `src/electron/dzsa-import.spec.ts` — same cases against the
//! Rust parser, plus fs-level detect/read tests.

use launcher_core::dzsa::*;
use serde_json::json;

fn snapshot(raw: serde_json::Value) -> Option<DzsaSettingsSnapshot> {
    parse_dzsa_snapshot(Some(&raw), "/docs/dzsalauncher/settings.json")
}

#[test]
fn returns_none_for_non_object_input() {
    assert!(parse_dzsa_snapshot(None, "x").is_none());
    assert!(snapshot(json!("garbage")).is_none());
    assert!(snapshot(json!([1, 2])).is_none());
}

#[test]
fn maps_dzsa_jsonproperty_names_onto_snapshot_fields() {
    let s = snapshot(json!({
        "dayzpath": "D:\\Steam\\steamapps\\common\\DayZ",
        "ingamename": "Beans",
        "additionalparameters": "-dologs",
        "lastpassword": "pw",
        "additionalmods": "@Extra",
        "window": true,
        "nopause": true,
        "nosplash": true,
        "nobenchmark": false,
        "scriptdebug": false,
        "discordPresence": true,
        "maxping": 150,
        "favourites": [{ "ip": "51.68.10.20", "port": 27016 }],
    }))
    .unwrap();

    assert_eq!(s.dayz_path.as_deref(), Some("D:\\Steam\\steamapps\\common\\DayZ"));
    assert_eq!(s.ingame_name.as_deref(), Some("Beans"));
    assert_eq!(s.additional_parameters.as_deref(), Some("-dologs"));
    assert_eq!(s.last_password.as_deref(), Some("pw"));
    assert_eq!(s.additional_mods.as_deref(), Some("@Extra"));
    assert_eq!(s.window, Some(true));
    assert_eq!(s.no_pause, Some(true));
    assert_eq!(s.no_splash, Some(true));
    assert_eq!(s.no_benchmark, Some(false));
    assert_eq!(s.script_debug, Some(false));
    assert_eq!(s.discord_presence, Some(true));
    assert_eq!(s.max_ping, Some(150));
    assert_eq!(
        s.favourites,
        [DzsaEndpoint { ip: "51.68.10.20".into(), port: 27016 }]
    );
}

#[test]
fn deduplicates_and_drops_malformed_endpoints() {
    let s = snapshot(json!({
        "favourites": [
            { "ip": "1.2.3.4", "port": 2302 },
            { "ip": "1.2.3.4", "port": 2302 },
            { "ip": "", "port": 2302 },
            { "ip": "5.6.7.8", "port": 0 },
            { "ip": "5.6.7.8", "port": 70000 },
            { "ip": "5.6.7.8", "port": 2302.5 },
            "garbage",
            { "ip": "9.8.7.6", "port": 2402 },
        ],
    }))
    .unwrap();

    assert_eq!(
        s.favourites,
        [
            DzsaEndpoint { ip: "1.2.3.4".into(), port: 2302 },
            DzsaEndpoint { ip: "9.8.7.6".into(), port: 2402 },
        ]
    );
}

#[test]
fn keeps_parseable_join_dates_and_drops_entries_without_endpoint() {
    let s = snapshot(json!({
        "latestjoined": [
            { "joined": "2026-10-16T18:51:41.1234567+02:00", "endpoint": { "ip": "1.2.3.4", "port": 2302 } },
            { "joined": "not-a-date", "endpoint": { "ip": "5.6.7.8", "port": 2402 } },
            { "joined": "2026-01-01T00:00:00" },
            { "endpoint": { "ip": "9.9.9.9", "port": 2302 } },
        ],
    }))
    .unwrap();

    assert_eq!(s.latest_joined.len(), 3);
    assert_eq!(
        s.latest_joined[0].joined.as_deref(),
        Some("2026-10-16T18:51:41.1234567+02:00")
    );
    assert_eq!(s.latest_joined[1].joined, None);
    assert_eq!(
        s.latest_joined[2].endpoint,
        DzsaEndpoint { ip: "9.9.9.9".into(), port: 2302 }
    );
}

// --- filesystem side ---------------------------------------------------------------

#[test]
fn detect_reports_not_found_when_missing() {
    let dir = tempdir();
    let preview = detect_dzsa_import(dir.path());

    assert!(!preview.found);
    assert_eq!(preview.favourites, 0);
}

#[test]
fn detect_reports_counts_only_and_read_returns_values() {
    let dir = tempdir();
    let dzsa_dir = dir.path().join("dzsalauncher");
    std::fs::create_dir_all(&dzsa_dir).unwrap();
    std::fs::write(
        dzsa_dir.join("settings.json"),
        r#"{
            "dayzpath": "/games/DayZ",
            "ingamename": "Survivor",
            "lastpassword": "secret",
            "favourites": [{"ip": "1.2.3.4", "port": 27016}],
            "latestjoined": [{"joined": "2026-01-01T00:00:00Z", "endpoint": {"ip": "1.2.3.4", "port": 27016}}]
        }"#,
    )
    .unwrap();

    let preview = detect_dzsa_import(dir.path());
    assert!(preview.found);
    assert_eq!(preview.favourites, 1);
    assert_eq!(preview.join_history, 1);
    assert!(preview.has_dayz_path);
    assert!(preview.has_server_password);

    let snapshot = read_dzsa_import(dir.path()).unwrap();
    assert_eq!(snapshot.last_password.as_deref(), Some("secret"));
    assert_eq!(snapshot.ingame_name.as_deref(), Some("Survivor"));
}

#[test]
fn detect_treats_corrupt_json_as_not_found() {
    let dir = tempdir();
    let dzsa_dir = dir.path().join("dzsalauncher");
    std::fs::create_dir_all(&dzsa_dir).unwrap();
    std::fs::write(dzsa_dir.join("settings.json"), "{ not json").unwrap();

    assert!(!detect_dzsa_import(dir.path()).found);
}

// Minimal tempdir helper — avoids a dev-dependency for three tests.
struct TempDir(std::path::PathBuf);

fn tempdir() -> TempDir {
    let path = std::env::temp_dir().join(format!(
        "launcher-core-test-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&path).unwrap();
    TempDir(path)
}

impl TempDir {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
