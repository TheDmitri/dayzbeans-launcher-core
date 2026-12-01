//! Store + identity tests: dot-notation semantics and anonymous id rules.

use launcher_core::identity::*;
use launcher_core::store::JsonStore;
use serde_json::json;

fn store() -> (JsonStore, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "launcher-store-test-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    (JsonStore::open(&path).unwrap(), dir)
}

#[test]
fn round_trips_flat_and_dotted_keys() {
    let (s, dir) = store();

    s.set("theme", Some(json!("dark"))).unwrap();
    s.set("settings.windowMode", Some(json!(true))).unwrap();

    assert_eq!(s.get("theme"), Some(json!("dark")));
    assert_eq!(s.get("settings.windowMode"), Some(json!(true)));

    // Reopen: written to disk.
    let reopened = JsonStore::open(dir.join("config.json")).unwrap();
    assert_eq!(reopened.get("settings.windowMode"), Some(json!(true)));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn set_with_none_deletes() {
    let (s, dir) = store();
    s.set("k", Some(json!(1))).unwrap();
    s.set("k", None).unwrap();

    assert_eq!(s.get("k"), None);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn corrupt_config_file_starts_empty_but_can_be_written() {
    let (s, dir) = store();
    std::fs::write(dir.join("config.json"), "{oops").unwrap();

    let reopened = JsonStore::open(dir.join("config.json")).unwrap();
    assert_eq!(reopened.get("k"), None);
    reopened.set("k", Some(json!("v"))).unwrap();
    assert_eq!(JsonStore::open(dir.join("config.json")).unwrap().get("k"), Some(json!("v")));

    let _ = std::fs::remove_dir_all(dir);
    drop(s);
}

#[test]
fn anonymous_id_is_64_hex_and_stable() {
    let (s, dir) = store();

    let id = get_anonymous_id(&s, None);
    assert_eq!(id.len(), 64);
    assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    // Second call returns the stored value.
    assert_eq!(get_anonymous_id(&s, None), id);
    assert_eq!(peek_anonymous_id(&s).as_deref(), Some(id.as_str()));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn anonymous_id_adopts_a_valid_legacy_id() {
    let (s, dir) = store();
    let legacy = "a".repeat(64);

    assert_eq!(get_anonymous_id(&s, Some(&legacy)), legacy);
    // A later call without the legacy arg keeps the adopted id.
    assert_eq!(get_anonymous_id(&s, None), legacy);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn anonymous_id_ignores_an_invalid_legacy_id() {
    let (s, dir) = store();

    let id = get_anonymous_id(&s, Some("not-hex"));
    assert_ne!(id, "not-hex");
    assert_eq!(id.len(), 64);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn peek_never_writes() {
    let (s, dir) = store();

    assert_eq!(peek_anonymous_id(&s), None);
    assert_eq!(s.get(ANONYMOUS_ID_KEY), None);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_config_saved_with_a_utf8_bom_still_loads() {
    let dir = std::env::temp_dir().join(format!("dzbl-store-bom-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    std::fs::write(&path, "\u{feff}{\"anonymousId\":\"abc\",\"settings\":{\"profileName\":\"Survivor\"}}").unwrap();
    let store = launcher_core::store::JsonStore::open(&path).unwrap();
    assert_eq!(store.get("anonymousId"), Some(serde_json::json!("abc")));
    assert_eq!(store.get("settings.profileName"), Some(serde_json::json!("Survivor")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_sets_all_land_on_disk() {
    let (s, dir) = store();
    let s = std::sync::Arc::new(s);
    let handles: Vec<_> = (0..8)
        .map(|t| {
            let s = s.clone();
            std::thread::spawn(move || {
                for i in 0..25 {
                    s.set(&format!("t{t}.k{i}"), Some(json!(i))).unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let reopened = JsonStore::open(dir.join("config.json")).unwrap();
    for t in 0..8 {
        for i in 0..25 {
            assert_eq!(reopened.get(&format!("t{t}.k{i}")), Some(json!(i)));
        }
    }
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "no tmp files left behind");
    let _ = std::fs::remove_dir_all(dir);
}
