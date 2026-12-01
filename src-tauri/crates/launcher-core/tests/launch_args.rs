//! Launch argument tests: which password reaches the game.

use launcher_core::dayz::extra_launch_args;
use launcher_core::store::JsonStore;
use serde_json::json;

fn store_with_saved_password(saved: &str) -> (JsonStore, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "launcher-args-test-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let store = JsonStore::open(dir.join("config.json")).unwrap();
    store.set("settings.serverPassword", Some(json!(saved))).unwrap();
    (store, dir)
}

fn password_arg(args: &[String]) -> Option<&str> {
    args.iter().find_map(|a| a.strip_prefix("-password="))
}

#[test]
fn password_typed_for_the_server_wins_over_the_saved_one() {
    let (store, dir) = store_with_saved_password("imported-from-dzsa");
    let args = extra_launch_args(&store, Some(" typed-now "));
    assert_eq!(password_arg(&args), Some("typed-now"));
    let _ = std::fs::remove_dir_all(dir);
}

/// The saved Settings password used to be sent to any server joined without
/// one, leaking it to unrelated servers.
#[test]
fn saved_password_is_never_sent_to_another_server() {
    let (store, dir) = store_with_saved_password("saved");
    assert_eq!(password_arg(&extra_launch_args(&store, None)), None);
    assert_eq!(password_arg(&extra_launch_args(&store, Some("  "))), None);
    let _ = std::fs::remove_dir_all(dir);
}

/// Configs written before the profile scan stopped leaking verbatim paths hold
/// a `\\?\` prefix. Passing that to `-profiles=` leaves the engine unable to
/// reach its profile directory, and the game hangs on the loading screen when
/// joining a server — BattlEye initialises out of that directory.
#[cfg(not(target_os = "linux"))]
#[test]
fn profiles_arg_is_never_a_verbatim_path() {
    let (store, dir) = store_with_saved_password("");
    // A directory that really exists, because extra_launch_args skips one that
    // does not. This used to name a developer's own Documents folder, so it only
    // ever passed on that machine and failed on every CI runner.
    let profiles_dir = dir.join("DayZ");
    std::fs::create_dir_all(&profiles_dir).unwrap();
    let plain = profiles_dir.to_string_lossy().into_owned();
    store
        .set("settings.profilesPath", Some(json!(format!(r"\\?\{plain}"))))
        .unwrap();

    let args = extra_launch_args(&store, None);
    let profiles = args
        .iter()
        .find_map(|a| a.strip_prefix("-profiles="))
        .expect("a configured profiles path is passed to the game");

    assert_eq!(profiles, plain, "the \\\\?\\ prefix is stripped on the way out");
    let _ = std::fs::remove_dir_all(dir);
}

/// The other half of the same guard: a path that no longer exists is dropped
/// rather than handed over, so the engine falls back to its default profile
/// location instead of hanging on the loading screen. Without this case the
/// test above passed purely because the hard-coded directory happened to exist.
#[cfg(not(target_os = "linux"))]
#[test]
fn a_profiles_path_that_is_gone_is_not_passed_to_the_game() {
    let (store, dir) = store_with_saved_password("");
    let missing = dir.join("was-moved-or-deleted");
    store
        .set(
            "settings.profilesPath",
            Some(json!(missing.to_string_lossy().into_owned())),
        )
        .unwrap();

    let args = extra_launch_args(&store, None);
    assert!(
        args.iter().all(|a| !a.starts_with("-profiles=")),
        "a missing profiles directory must not reach the engine, got {args:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}
