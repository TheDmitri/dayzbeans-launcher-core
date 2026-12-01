//! Finding Steam, and the libraries it keeps on other drives.
//!
//! This path had no test of its own, which is uncomfortable for the one piece of
//! discovery every other feature stands on: get the library roots wrong and DayZ is
//! "not installed", mods are "not downloaded", and nothing else the launcher does
//! matters. The cases below are the shapes seen in the wild — a second drive, a
//! Steam that moved off `Program Files`, the old VDF format, and the escaping Steam
//! writes.

use launcher_core::vdf;

/// Windows separator, whatever the host running the suite.
const WIN: char = '\\';

#[test]
fn reads_every_library_root_in_the_modern_format() {
    // Steam writes this shape today: each library is a block with a "path" key.
    // The escaping is Steam's own — it doubles backslashes.
    let contents = r#"
"libraryfolders"
{
    "0"
    {
        "path"      "C:\\Program Files (x86)\\Steam"
        "label"     ""
        "apps"
        {
            "221100"    "19522048000"
        }
    }
    "1"
    {
        "path"      "D:\\SteamLibrary"
        "apps"
        {
            "221100"    "19522048000"
        }
    }
    "2"
    {
        "path"      "E:\\Games\\Steam"
    }
}
"#;
    assert_eq!(
        vdf::parse_library_folders_vdf(contents, WIN),
        vec![
            "C:\\Program Files (x86)\\Steam",
            "D:\\SteamLibrary",
            "E:\\Games\\Steam",
        ]
    );
}

/// The per-library "apps" block maps an index to a byte count, which is the same
/// shape as a legacy entry. Falling back to the legacy pattern when "path" keys
/// exist would turn those sizes into library roots.
#[test]
fn does_not_mistake_app_sizes_for_library_roots() {
    let contents = r#"
"libraryfolders"
{
    "0"
    {
        "path"      "D:\\SteamLibrary"
        "apps"
        {
            "221100"    "19522048000"
            "107410"    "8123456789"
        }
    }
}
"#;
    assert_eq!(
        vdf::parse_library_folders_vdf(contents, WIN),
        vec!["D:\\SteamLibrary"]
    );
}

/// A library label with an escaped quote (`5\" SSD`) must not end its token
/// early: that shifted every later pair, so "path" read the wrong value.
#[test]
fn escaped_quotes_in_a_label_do_not_shift_the_pairs() {
    let contents = r#"
"libraryfolders"
{
    "0"
    {
        "path"      "C:\\Program Files (x86)\\Steam"
        "label"     "5\" SSD"
    }
    "1"
    {
        "label"     "say \"hi\" \\"
        "path"      "D:\\"
    }
    "2"
    {
        "path"      "E:\\Games\\Steam"
    }
}
"#;
    assert_eq!(
        vdf::parse_library_folders_vdf(contents, WIN),
        vec!["C:\\Program Files (x86)\\Steam", "D:\\", "E:\\Games\\Steam"]
    );
}

/// The pre-2021 format a long-lived install can still carry.
#[test]
fn reads_the_legacy_format_too() {
    let contents = r#"
"LibraryFolders"
{
    "TimeNextStatsReport"       "1234567890"
    "ContentStatsID"            "-1234567890123456789"
    "1"                         "D:\\SteamLibrary"
    "2"                         "F:\\Games\\SteamLibrary"
}
"#;
    assert_eq!(
        vdf::parse_library_folders_vdf(contents, WIN),
        vec!["D:\\SteamLibrary", "F:\\Games\\SteamLibrary"]
    );
}

/// Only the numeric keys are roots: the bookkeeping entries beside them are not.
#[test]
fn ignores_the_bookkeeping_keys_of_the_legacy_format() {
    let contents = r#"
"LibraryFolders"
{
    "TimeNextStatsReport"       "1234567890"
    "ContentStatsID"            "-1234567890123456789"
}
"#;
    assert!(vdf::parse_library_folders_vdf(contents, WIN).is_empty());
}

/// A library on a drive the player has unplugged, or a typo in the file, must not
/// take the rest of the list down with it.
#[test]
fn one_unreadable_entry_does_not_lose_the_others() {
    let contents = r#"
"libraryfolders"
{
    "0" { "path"  "C:\\Program Files (x86)\\Steam" }
    "1" { "path"  "" }
    "2" { "path"  "Z:\\Detached" }
    "3" { "path"  "D:\\SteamLibrary" }
}
"#;
    let roots = vdf::parse_library_folders_vdf(contents, WIN);
    assert!(roots.contains(&"D:\\SteamLibrary".to_string()));
    assert!(roots.contains(&"Z:\\Detached".to_string()));
}

/// The folder under `steamapps/common` comes from the app manifest, not a guess:
/// a library that renamed it would otherwise be missed.
#[test]
fn reads_the_install_folder_from_the_app_manifest() {
    let manifest = r#"
"AppState"
{
    "appid"     "221100"
    "name"      "DayZ"
    "installdir"    "DayZ"
}
"#;
    assert_eq!(
        vdf::parse_app_manifest_install_dir(manifest).as_deref(),
        Some("DayZ")
    );

    let renamed = r#""AppState" { "InstallDir"  "DayZ Experimental" }"#;
    assert_eq!(
        vdf::parse_app_manifest_install_dir(renamed).as_deref(),
        Some("DayZ Experimental")
    );
}

/// What the launcher tries when the player browses to a folder by hand: the folder
/// itself, and the usual nestings under it. Someone who picks their library root
/// rather than the game folder must still be understood.
#[test]
fn covers_the_nestings_a_browsed_folder_may_have() {
    let found = vdf::dayz_folders_under("D:\\SteamLibrary", WIN, "DayZ");
    assert_eq!(
        found,
        vec![
            "D:\\SteamLibrary",
            "D:\\SteamLibrary\\DayZ",
            "D:\\SteamLibrary\\common\\DayZ",
            "D:\\SteamLibrary\\steamapps\\common\\DayZ",
        ]
    );
}

/// Steam hands paths back with forward slashes (the registry's SteamPath is written
/// that way), while everything else on Windows uses backslashes. The two spellings
/// of one folder are one folder.
#[test]
fn one_folder_in_two_spellings_is_one_folder() {
    let deduped = vdf::dedupe_paths(
        vec![
            "D:/SteamLibrary".to_string(),
            "D:\\SteamLibrary".to_string(),
            "D:\\steamlibrary\\".to_string(),
            "E:\\Other".to_string(),
        ],
        WIN,
    );
    assert_eq!(deduped, vec!["D:/SteamLibrary", "E:\\Other"]);
}
