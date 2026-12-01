//! Reads the Electron build's `localStorage` so a player moving to this one keeps
//! what they built up: favourites, join history, notes, language, filters.
//!
//! The renderer keeps those in `localStorage`, which under Electron lives in
//! Chromium's profile (`%APPDATA%/dayz-bean-launcher/Local Storage/leveldb`) and
//! which WebView2 cannot read. `renderer-storage-handoff.ts` solves this for
//! launchers that export it into `config.json` themselves — but that export shipped
//! after v1.6.1, so every player on a released Electron build has nothing in
//! `config.json` to import. Reading their LevelDB directly is what spares them an
//! intermediate Electron release.
//!
//! electron-builder leaves `%APPDATA%` alone on uninstall (`deleteAppDataOnUninstall`
//! is not set), so the directory is still there when the NSIS hooks have removed the
//! Electron install and this build starts for the first time.
//!
//! ## On-disk shape
//!
//! Chromium stores one record per entry, keyed `_<origin>\0\x01<name>`, the name in
//! ASCII. The value carries a one-byte encoding tag: `\x01` for Latin-1/UTF-8 and
//! `\x00` for UTF-16LE. Entries live in the `.ldb` tables *and* in the write-ahead
//! log, and recently written keys are often only in the log — reading the tables
//! alone misses exactly the entries a player changed last.

use rusty_leveldb::LdbIterator;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The entries worth carrying over. Mirrors `HANDOFF_KEYS` in
/// `src/renderer-storage-handoff.ts`; keep the two in step.
pub const HANDOFF_KEYS: &[&str] = &[
    "dayz-launcher-state",
    "dayz-launch-language",
    "dayz-launcher-settings",
    "dayz-launcher-favorites",
    "dayz-launcher-favorites-v2",
    "dayz-launcher-server-notes",
    "dayz_server_history",
    "dayz_favorite_servers",
    "dayz_last_server",
    "dayz-direct-connect-recents",
    "dayz-launcher-view-modes",
    "dayz-launcher-mods-density",
    "dayz_mod_usage_tracking",
];

/// The `config.json` key the snapshot travels in (`HANDOFF_STORE_KEY`).
pub const HANDOFF_STORE_KEY: &str = "rendererLocalStorage";

/// Chromium's per-entry key prefix, after the origin.
const ORIGIN_END: [u8; 2] = [0x00, 0x01];

/// `<config>/<name>/Local Storage/leveldb` for the Electron userData names the
/// build has used. Mirrors the list in `migrate_legacy_electron_data`.
pub fn leveldb_dir(config_dir: &Path) -> Option<PathBuf> {
    ["dayz-bean-launcher", "Day(Z) Beans Launcher"]
        .iter()
        .map(|n| config_dir.join(n).join("Local Storage").join("leveldb"))
        .find(|d| d.join("CURRENT").is_file())
}

/// The entry name in `_<origin>\0\x01<name>`, or None when the record is not a
/// localStorage entry (`META:<origin>`, version markers).
///
/// The origin is not matched against a fixed string: the observed one is `file://`,
/// but a build that loaded the renderer over a custom scheme would store another,
/// and an entry is just as readable either way.
fn entry_name(key: &[u8]) -> Option<&str> {
    let rest = key.strip_prefix(b"_")?;
    let at = rest
        .windows(2)
        .position(|w| w == ORIGIN_END)?;
    std::str::from_utf8(&rest[at + 2..]).ok()
}

/// Chromium's value encoding: `\x01` Latin-1 (one byte per char, used when
/// every char is ≤ U+00FF), `\x00` UTF-16LE. Tag 1 is not UTF-8: "Café" is
/// stored as `43 61 66 E9`, which UTF-8 decoding rejects.
fn decode_value(value: &[u8]) -> Option<String> {
    match value.split_first() {
        Some((1, rest)) => Some(rest.iter().map(|&b| b as char).collect()),
        Some((0, rest)) => {
            if rest.len() % 2 != 0 {
                return None;
            }
            let units: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| u16::from_le_bytes(*p))
                .collect();
            String::from_utf16(&units).ok()
        }
        _ => None,
    }
}

/// Copy the database aside before opening it.
///
/// Opening recovers the write-ahead log and can compact, so it must never run on
/// the player's own directory — and a copy also sidesteps `LOCK` if anything still
/// holds it. Only the database's own files are copied, not its subdirectories.
fn copy_db(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            std::fs::copy(entry.path(), dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// Every handoff entry present in the database at `leveldb_dir`.
///
/// Returns an empty map rather than an error whenever the database cannot be read:
/// a player whose profile is unreadable must still get a launcher that starts, just
/// without their old favourites.
pub fn read_handoff(leveldb_dir: &Path, scratch: &Path) -> BTreeMap<String, String> {
    // Unique per call: the fixed name `dzbl-legacy-localstorage` let two
    // launcher processes starting at once race on one directory (one
    // remove_dir_all'd under the other's mid-read), and let anything on a
    // multi-user machine pre-plant that name — or a symlink at it — steering
    // the copy into a chosen location. A random suffix is neither guessable
    // nor worth stealing: cleaned up below on both exits.
    use rand::RngCore;
    let mut nonce = [0u8; 16];
    rand::rng().fill_bytes(&mut nonce);
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let copy = scratch.join(format!("dzbl-legacy-localstorage-{}-{suffix}", std::process::id()));
    let _ = std::fs::remove_dir_all(&copy);
    if copy_db(leveldb_dir, &copy).is_err() {
        return BTreeMap::new();
    }
    let out = read_copy(&copy);
    let _ = std::fs::remove_dir_all(&copy);
    out
}

/// The read itself, on the copy.
///
/// Wrapped in `catch_unwind` because this parses a file written by another program,
/// on the startup path: a truncated log or a table from a newer format must leave
/// the player with a launcher that starts, not a panic before the window exists.
fn read_copy(copy: &Path) -> BTreeMap<String, String> {
    let copy = copy.to_path_buf();
    std::panic::catch_unwind(move || {
        let options = rusty_leveldb::Options {
            create_if_missing: false,
            ..Default::default()
        };
        let Ok(mut db) = rusty_leveldb::DB::open(&copy, options) else {
            return BTreeMap::new();
        };
        let Ok(mut it) = db.new_iter() else {
            return BTreeMap::new();
        };
        let mut out = BTreeMap::new();
        it.seek_to_first();
        while it.valid() {
            if let Some((k, v)) = it.current() {
                if let Some(name) = entry_name(&k) {
                    if HANDOFF_KEYS.contains(&name) {
                        if let Some(value) = decode_value(&v) {
                            out.insert(name.to_string(), value);
                        }
                    }
                }
            }
            it.advance();
        }
        out
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_entry_name_whatever_the_origin() {
        let mut key = b"_file://".to_vec();
        key.extend_from_slice(&ORIGIN_END);
        key.extend_from_slice(b"dayz-launcher-favorites-v2");
        assert_eq!(entry_name(&key), Some("dayz-launcher-favorites-v2"));

        // A renderer served over a custom scheme stores another origin; the entry
        // is read the same way rather than against a hard-coded "file://".
        let mut other = b"_app://./".to_vec();
        other.extend_from_slice(&ORIGIN_END);
        other.extend_from_slice(b"dayz_server_history");
        assert_eq!(entry_name(&other), Some("dayz_server_history"));
    }

    #[test]
    fn ignores_records_that_are_not_entries() {
        assert_eq!(entry_name(b"META:file://"), None);
        assert_eq!(entry_name(b"VERSION"), None);
        assert_eq!(entry_name(b"_file://"), None);
    }

    #[test]
    fn decodes_both_encodings_chromium_writes() {
        assert_eq!(decode_value(b"\x01{\"a\":1}").as_deref(), Some("{\"a\":1}"));

        let mut utf16 = vec![0x00];
        for unit in "héllo".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_value(&utf16).as_deref(), Some("héllo"));

        // An odd byte count cannot be UTF-16: dropped, not misread.
        assert_eq!(decode_value(b"\x00abc"), None);
        assert_eq!(decode_value(b""), None);
    }

    #[test]
    fn tag_one_is_latin1_not_utf8() {
        // A favourite named "Café": Chromium stores é as the single byte E9.
        assert_eq!(
            decode_value(b"\x01[\"Caf\xE9\"]").as_deref(),
            Some("[\"Café\"]")
        );
    }
}

/// Reads the Electron profile on this machine, when there is one.
///
/// Ignored unless `DZBL_LEGACY_LOCALSTORAGE` points at a real `leveldb` directory,
/// so the suite stays hermetic; it is how the reader was checked against a database
/// Chromium actually wrote, rather than one the test built to its own assumptions.
#[cfg(test)]
mod real_profile {
    use super::*;

    #[test]
    fn reads_a_database_chromium_wrote() {
        let Some(dir) = std::env::var_os("DZBL_LEGACY_LOCALSTORAGE").map(PathBuf::from) else {
            eprintln!("DZBL_LEGACY_LOCALSTORAGE not set, skipping");
            return;
        };
        let before = std::fs::read_dir(&dir).unwrap().count();
        let found = read_handoff(&dir, &std::env::temp_dir());

        eprintln!("{} entries", found.len());
        for (k, v) in &found {
            eprintln!("  {k} = {} bytes, starts {:?}", v.len(), &v[..v.len().min(48)]);
        }
        assert!(!found.is_empty(), "no handoff entries read");
        for v in found.values() {
            assert!(!v.is_empty());
        }
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            before,
            "the player's own database must not be touched"
        );
    }
}
