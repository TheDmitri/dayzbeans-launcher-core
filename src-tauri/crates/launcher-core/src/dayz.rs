//! Port of `src/electron/dayz-launcher.ts` + `dayz-profiles.ts`: install
//! detection/validation, launch-argv building, process spawn, profile scan and
//! clone. The store is passed in so the pure parts stay testable.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::platform;
use crate::store::JsonStore;
use crate::vdf::{self, Edition};

// ---------------------------------------------------------------------------
// Launch argv
// ---------------------------------------------------------------------------

const REDACTED_ARGS: &[&str] = &["-password"];

/// `-password=<redacted>` etc. — the argv as it may be logged.
pub fn redact_args_for_log(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            match REDACTED_ARGS
                .iter()
                .find(|name| arg.starts_with(&format!("{name}=")))
            {
                Some(name) => format!("{name}=<redacted>"),
                None => arg.clone(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Splits a user-typed launch parameter string into argv entries: whitespace
/// separates except inside double quotes; the quotes themselves are stripped.
pub fn split_launch_params(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_content = false;
    for ch in raw.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
            has_content = true;
            continue;
        }
        if !in_quotes && ch.is_whitespace() {
            if has_content {
                args.push(std::mem::take(&mut current));
                has_content = false;
            }
            continue;
        }
        current.push(ch);
        has_content = true;
    }
    if has_content {
        args.push(current);
    }
    args.into_iter().filter(|a| !a.is_empty()).collect()
}

// ---------------------------------------------------------------------------
// Path validation (validateAndFixDayZPath)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct PathValidation {
    pub valid: bool,
    pub corrected_path: Option<PathBuf>,
    pub error: Option<String>,
}

impl PathValidation {
    fn ok(corrected: PathBuf) -> Self {
        Self { valid: true, corrected_path: Some(corrected), error: None }
    }
    fn bad(error: impl Into<String>) -> Self {
        Self { valid: false, corrected_path: None, error: Some(error.into()) }
    }
}

/// The DayZ folder name from the app manifest, when `dir` is a library root,
/// its steamapps or steamapps/common.
fn read_install_dir_from_manifest(dir: &Path, edition: Edition) -> Option<String> {
    for library in [
        dir.to_path_buf(),
        dir.join(".."),
        dir.join("../.."),
    ] {
        if let Some(name) = platform::read_dayz_install_dir_name(&library, edition) {
            return Some(name);
        }
    }
    None
}

/// Validate and auto-fix a user-picked DayZ path. Mirrors the Electron original:
/// a wrong `.exe` is auto-corrected to its directory when DayZ_BE.exe sits there.
pub fn validate_and_fix_dayz_path(custom_path: &str, edition: Edition) -> PathValidation {
    if custom_path.is_empty() {
        return PathValidation::bad("No path provided");
    }
    let p = Path::new(custom_path);

    if custom_path.to_lowercase().ends_with(".exe") {
        let exe_name = p.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
        let dir = p.parent().map(Path::to_path_buf).unwrap_or_default();
        if exe_name.to_lowercase() == "dayz_be.exe" {
            return if p.exists() {
                PathValidation::ok(dir)
            } else {
                PathValidation::bad(format!("DayZ_BE.exe not found at: {custom_path}"))
            };
        }
        // Wrong exe — check for DayZ_BE.exe next to it.
        let correct = dir.join(vdf::DAYZ_EXECUTABLE);
        if correct.exists() {
            return PathValidation::ok(dir);
        }
        // Steam path? try <common>/DayZ/DayZ_BE.exe
        // ASCII lowercase keeps byte offsets: a full to_lowercase() changes the
        // length of some characters (İ, the Kelvin sign) and the slice of the
        // original below would land on the wrong byte, or panic mid-character.
        let dir_text = dir.to_string_lossy();
        let lower_dir = dir_text.to_ascii_lowercase();
        if lower_dir.contains("steamapps") && lower_dir.contains("common") {
            if let Some(idx) = lower_dir.find("common") {
                let common = dir_text[..idx + 6].to_string();
                let dayz = Path::new(&common).join(edition.default_install_dir()).join(vdf::DAYZ_EXECUTABLE);
                if dayz.exists() {
                    return PathValidation::ok(dayz.parent().unwrap().to_path_buf());
                }
            }
        }
        return PathValidation::bad(format!(
            "Wrong executable: {exe_name}. Expected DayZ_BE.exe. DayZ not found in {}",
            dir.display()
        ));
    }

    // A directory: the DayZ folder itself, or a library root / steamapps /
    // common above it (see dayZFoldersUnder).
    let install_dir = read_install_dir_from_manifest(p, edition)
        .unwrap_or_else(|| edition.default_install_dir().to_string());
    for dir in vdf::dayz_folders_under(&custom_path.to_string(), platform::sep(), &install_dir) {
        if Path::new(&dir).join(vdf::DAYZ_EXECUTABLE).exists() {
            return PathValidation::ok(PathBuf::from(dir));
        }
    }
    PathValidation::bad(format!("DayZ_BE.exe not found in: {custom_path}"))
}

/// `findDayZExecutable`: settings path first (auto-fixed + persisted), then
/// every Steam library's DayZ dir.
pub fn find_dayz_executable(store: &JsonStore, edition: Edition) -> Option<PathBuf> {
    let key = edition.settings_key();
    let has_user_path = store
        .get(key)
        .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
        .unwrap_or(false);

    if let Some(custom) = store.get(key).and_then(|v| v.as_str().map(String::from)) {
        let validation = validate_and_fix_dayz_path(&custom, edition);
        if validation.valid {
            let corrected = validation.corrected_path.clone().unwrap();
            if corrected.to_string_lossy() != custom {
                let _ = store.set(key, Some(json!(corrected.to_string_lossy())));
            }
            return Some(corrected.join(vdf::DAYZ_EXECUTABLE));
        }
        // A saved path that fails transiently is kept (drive unmounted…), and
        // detection falls through to the libraries.
    }

    for dir in platform::dayz_install_dir_candidates(edition) {
        let exe = dir.join(vdf::DAYZ_EXECUTABLE);
        if exe.exists() {
            // Persist only when the user never set a path themselves.
            if !has_user_path {
                let _ = store.set(key, Some(json!(dir.to_string_lossy())));
            }
            return Some(exe);
        }
    }
    None
}

/// verify-dayz-installation shape.
pub fn verify_dayz_installation(store: &JsonStore) -> Value {
    match find_dayz_executable(store, Edition::Stable) {
        Some(exe) => json!({
            "isInstalled": true,
            "executablePath": exe.to_string_lossy(),
            "needsConfiguration": false,
        }),
        None => {
            let leftover = platform::find_uninstalled_dayz_folder(Edition::Stable);
            json!({
                "isInstalled": false,
                "error": match &leftover {
                    Some(f) => format!("DayZ is not installed in Steam (only leftover files remain in {}).", f.display()),
                    None => "DayZ executable not found. Please set the path in settings.".to_string(),
                },
                "needsConfiguration": true,
                "reason": if leftover.is_some() { "uninstalled" } else { "not-found" },
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Profiles (dayz-profiles.ts)
// ---------------------------------------------------------------------------

const PROFILE_SUFFIXES: &[&str] = &[
    "_settings.dayzprofile",
    ".core.xml",
    ".dayz_preset_user.xml",
];

/// The Documents folder as the OS knows it — `app.getPath('documents')`:
/// the Known Folder on Windows (so a Documents moved to D:\ or into OneDrive
/// is found), the XDG user dir elsewhere.
fn documents_dir() -> PathBuf {
    dirs::document_dir().unwrap_or_else(|| platform::home_dir().join("Documents"))
}

/// `Documents/DayZ` — where the game writes profiles by default.
pub fn default_profiles_path() -> PathBuf {
    documents_dir().join("DayZ")
}

/// A profile directory resolved to its real location, in plain form.
///
/// `canonicalize` hands back Windows verbatim paths (`\\?\C:\…`). Those must
/// never leave this module: the DayZ engine cannot parse a verbatim
/// `-profiles=`, and they never compare equal to the plain
/// `default_profiles_path()` — which would mark every directory non-default and
/// make the UI persist the unusable path.
fn resolve_profile_dir(dir: &Path) -> PathBuf {
    let resolved = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    PathBuf::from(platform::strip_verbatim_prefix(&resolved.to_string_lossy()))
}

/// Profile name a directory entry belongs to, or None when it isn't a profile
/// file (engine-owned *.DayZProfile like chars/news are excluded by suffix).
/// `<name>.dayz_preset_<slot>.xml` presets count for any slot name.
pub fn profile_name_from_entry(entry: &str) -> Option<String> {
    // ASCII lowercase: the offsets below slice `entry`, so the copy must keep
    // its byte length (the suffixes matched are ASCII anyway).
    let lower = entry.to_ascii_lowercase();
    for suffix in ["_settings.dayzprofile", ".core.xml"] {
        if lower.ends_with(suffix) {
            let name = &entry[..entry.len() - suffix.len()];
            return (!name.is_empty()).then(|| name.to_string());
        }
    }
    if lower.ends_with(".xml") {
        if let Some(pos) = lower.find(".dayz_preset_") {
            let name = &entry[..pos];
            return (!name.is_empty()).then(|| name.to_string());
        }
    }
    None
}

/// `text` after `prefix` when it starts with it, compared case-insensitively
/// character by character so the remainder is sliced at `text`'s own offsets.
fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let mut rest = text.char_indices();
    for p in prefix.chars() {
        let (_, t) = rest.next()?;
        if t != p && !t.to_lowercase().eq(p.to_lowercase()) {
            return None;
        }
    }
    Some(rest.next().map_or("", |(i, _)| &text[i..]))
}

/// Every directory that may hold DayZ profiles, most authoritative first.
fn profile_directory_candidates(store: &JsonStore) -> Vec<PathBuf> {
    let home = platform::home_dir();
    let mut dirs = Vec::new();
    if let Some(p) = store.get("settings.profilesPath").and_then(|v| v.as_str().map(String::from)) {
        if !p.trim().is_empty() {
            dirs.push(PathBuf::from(p.trim()));
        }
    }
    dirs.push(default_profiles_path());
    dirs.push(home.join("Documents").join("DayZ"));
    dirs.push(home.join("OneDrive").join("Documents").join("DayZ"));
    // Linux/Proton prefix paths.
    for base in [
        home.join(".steam/steam"),
        home.join(".local/share/Steam"),
    ] {
        dirs.push(
            base.join("steamapps/compatdata/221100/pfx/drive_c/users/steamuser/Documents/DayZ"),
        );
    }
    dirs
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DayZProfile {
    pub name: String,
    pub directory: String,
    pub modified_at: u64,
    pub is_default_directory: bool,
}

fn scan_profiles(store: &JsonStore) -> (PathBuf, Vec<DayZProfile>) {
    let default_path = default_profiles_path();
    // Compared against resolved candidates, so it is resolved the same way: a
    // Documents folder reached through a junction would otherwise make the
    // default directory look non-default, and the UI would persist a
    // `-profiles=` path where it should persist nothing.
    let default_key = resolve_profile_dir(&default_path)
        .to_string_lossy()
        .to_lowercase();
    let mut seen_dirs = std::collections::HashSet::new();
    let mut profiles: Vec<DayZProfile> = Vec::new();

    for dir in profile_directory_candidates(store) {
        let resolved = resolve_profile_dir(&dir);
        let key = resolved.to_string_lossy().to_lowercase();
        if !seen_dirs.insert(key) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&resolved) else { continue };
        let mut names: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(pname) = profile_name_from_entry(&name) else { continue };
            let mtime = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let cur = names.entry(pname).or_insert(0);
            *cur = (*cur).max(mtime);
        }
        for (name, modified_at) in names {
            profiles.push(DayZProfile {
                name,
                directory: resolved.to_string_lossy().into_owned(),
                modified_at,
                // Linux never passes -profiles: every dir counts as default.
                is_default_directory: !platform::is_windows()
                    || resolved.to_string_lossy().to_lowercase() == default_key,
            });
        }
    }
    profiles.sort_by(|a, b| b.modified_at.cmp(&a.modified_at));
    (default_path, profiles)
}

/// Lists the DayZ profiles on disk, most recently played first.
pub fn scan_dayz_profiles(store: &JsonStore) -> Value {
    let (default_path, profiles) = scan_profiles(store);
    json!({
        "defaultProfilesPath": default_path.to_string_lossy(),
        "profiles": profiles,
    })
}

/// Where "the" profiles folder is: the selected profile's dir, else the most
/// recently used one's, else the configured/default path.
pub fn resolve_profiles_folder(store: &JsonStore) -> Value {
    let (_default_path, profiles) = scan_profiles(store);

    let selected = store
        .get("settings.profileName")
        .and_then(|v| v.as_str().map(|s| s.trim().to_lowercase()))
        .unwrap_or_default();
    let configured = store
        .get("settings.profilesPath")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();

    let folder = profiles
        .iter()
        .find(|p| !selected.is_empty() && p.name.to_lowercase() == selected)
        .map(|p| p.directory.clone())
        .or_else(|| profiles.first().map(|p| p.directory.clone()))
        .unwrap_or_else(|| {
            if configured.trim().is_empty() {
                default_profiles_path().to_string_lossy().into_owned()
            } else {
                configured.trim().to_string()
            }
        });

    json!({ "path": folder, "exists": Path::new(&folder).exists() })
}

const INVALID_NAME_CHARS: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
const MAX_PROFILE_NAME_LENGTH: usize = 32;

pub fn validate_profile_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Enter a name for the new profile.".into());
    }
    if trimmed.len() > MAX_PROFILE_NAME_LENGTH {
        return Err(format!("Profile names are limited to {MAX_PROFILE_NAME_LENGTH} characters."));
    }
    if trimmed.chars().any(|c| INVALID_NAME_CHARS.contains(&c) || c.is_control())
        || trimmed == "."
        || trimmed == ".."
    {
        return Err("A profile name cannot contain < > : \" / \\ | ? *".into());
    }
    if trimmed.ends_with(['.', ' ']) {
        return Err("A profile name cannot end with a dot or a space.".into());
    }
    Ok(())
}

/// Copies an existing profile's files under a new name (the only way to change
/// the in-game name without losing settings).
pub fn clone_dayz_profile(
    _store: &JsonStore,
    source_name: &str,
    source_directory: &str,
    new_name: &str,
) -> Value {
    let source = source_name.trim();
    let target = new_name.trim();

    if source.is_empty() {
        return json!({ "success": false, "error": "No source profile to copy from." });
    }
    if let Err(e) = validate_profile_name(target) {
        return json!({ "success": false, "error": e });
    }
    if source.eq_ignore_ascii_case(target) {
        return json!({ "success": false, "error": "The new name is the same as the profile it copies." });
    }

    let directory = if source_directory.trim().is_empty() {
        default_profiles_path()
    } else {
        PathBuf::from(source_directory.trim())
    };
    let directory = resolve_profile_dir(&directory);

    let entries = match std::fs::read_dir(&directory) {
        Ok(e) => e
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        Err(e) => {
            return json!({ "success": false, "error": format!("Cannot read {}: {e}", directory.display()) })
        }
    };

    let lower_target = target.to_lowercase();

    // Per-profile files of the source, on-disk suffix casing kept. Each entry is
    // kept with its own suffix: the source name's byte length is not the
    // prefix's on disk when the case differs on a non-ASCII letter.
    let to_copy: Vec<(&String, &str)> = entries
        .iter()
        .filter_map(|entry| {
            let rest = strip_prefix_ignore_case(entry, source)?;
            let suffix = rest.to_ascii_lowercase();
            (PROFILE_SUFFIXES.contains(&suffix.as_str())
                || (suffix.starts_with(".dayz_preset_") && suffix.ends_with(".xml")))
            .then_some((entry, rest))
        })
        .collect();

    if to_copy.is_empty() {
        return json!({
            "success": false,
            "error": format!("No profile files found for \"{source}\" in {}.", directory.display())
        });
    }

    let conflicts = entries.iter().any(|entry| {
        profile_name_from_entry(entry)
            .map(|n| n.to_lowercase() == lower_target)
            .unwrap_or(false)
    });
    if conflicts {
        return json!({
            "success": false,
            "error": format!("A profile named \"{target}\" already exists. Pick it in the list instead.")
        });
    }

    let mut copied: Vec<String> = Vec::new();
    for (entry, rest) in &to_copy {
        let destination = format!("{target}{rest}");
        if let Err(e) = std::fs::copy(
            directory.join(entry),
            directory.join(&destination),
        ) {
            // No half-cloned profile left behind.
            for c in &copied {
                let _ = std::fs::remove_file(directory.join(c));
            }
            return json!({ "success": false, "error": format!("Could not copy profile files: {e}") });
        }
        copied.push(destination);
    }

    // Resolved on both sides, as scan_profiles does: `directory` has been
    // through resolve_profile_dir, so comparing it with a raw
    // default_profiles_path() marks a Documents folder reached through a
    // junction (OneDrive redirects it) non-default, and the UI then persists a
    // `-profiles=` path where it should persist nothing.
    let default_key = resolve_profile_dir(&default_profiles_path())
        .to_string_lossy()
        .to_lowercase();
    json!({
        "success": true,
        "copiedFiles": copied,
        "profile": {
            "name": target,
            "directory": directory.to_string_lossy(),
            "modifiedAt": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            "isDefaultDirectory": !platform::is_windows()
                || directory.to_string_lossy().to_lowercase() == default_key,
        }
    })
}

/// Snapshot the profiles on disk before launch — drift detection compares
/// against it afterwards (in-game renames become new files on disk).
pub fn record_profile_snapshot(store: &JsonStore) {
    let scanned = scan_dayz_profiles(store);
    let names: Vec<String> = scanned
        .get("profiles")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|p| p.get("name").and_then(Value::as_str).map(|s| s.to_lowercase()))
                .collect()
        })
        .unwrap_or_default();
    let selected = store
        .get("settings.profileName")
        .and_then(|v| v.as_str().map(|s| s.trim().to_string()))
        .unwrap_or_default();
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let _ = store.set(
        "profileSnapshot",
        Some(json!({ "knownNames": names, "selectedName": selected, "at": at })),
    );
}

/// The profile DayZ created since the last launch, once.
pub fn detect_profile_drift(store: &JsonStore) -> Value {
    let Some(snapshot) = store.get("profileSnapshot") else {
        return Value::Null;
    };
    let known: std::collections::HashSet<String> = snapshot
        .get("knownNames")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default();
    let selected = snapshot
        .get("selectedName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let at = snapshot.get("at").and_then(Value::as_u64).unwrap_or(0);

    let scanned = scan_dayz_profiles(store);
    let profiles = scanned
        .get("profiles")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let created: Vec<&Value> = profiles
        .iter()
        .filter(|p| {
            let name = p.get("name").and_then(Value::as_str).unwrap_or("").to_lowercase();
            !known.contains(&name)
                && name != selected
                && p.get("modifiedAt").and_then(Value::as_u64).unwrap_or(0) + 60_000 >= at
        })
        .collect();
    if created.is_empty() {
        return Value::Null;
    }
    let _ = store.set("profileSnapshot", None);
    created.first().cloned().cloned().unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
// Launch
// ---------------------------------------------------------------------------

/// All settings-driven args after `-connect`/`-port`/`-mod`, matching the
/// Electron order exactly (password, launch params, -name, -profiles, -window,
/// -skipIntro/-noSplash, -noPause).
pub fn extra_launch_args(store: &JsonStore, server_password: Option<&str>) -> Vec<String> {
    let mut args = Vec::new();

    // Password: only the one sent for this server. The saved global
    // `settings.serverPassword` is no longer a fallback: the join payload says
    // nothing about whether the target is password-protected, so the fallback
    // sent that password to every server joined without one.
    let effective = server_password.map(str::trim).filter(|p| !p.is_empty());
    if let Some(pw) = effective {
        args.push(format!("-password={pw}"));
    }

    let custom_params = store
        .get("settings.launchParameters")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();
    let custom_list = split_launch_params(&custom_params);
    args.extend(custom_list.iter().cloned());

    let profile_name = store
        .get("settings.profileName")
        .and_then(|v| v.as_str().map(|s| s.trim().to_string()))
        .unwrap_or_default();
    if !profile_name.is_empty() {
        args.push(format!("-name={profile_name}"));
    }

    // -profiles only off Linux (Proton resolves its own prefix path).
    if !platform::is_linux() {
        if let Some(pp) = store
            .get("settings.profilesPath")
            .and_then(|v| v.as_str().map(|s| s.trim().to_string()))
        {
            // Existence-checked: a stale or hand-edited setting used to reach
            // the engine as-is, and DayZ hangs joining a server when it cannot
            // reach its profile (BattlEye lives under it) — silently, with
            // nothing in the launcher pointing at the setting. A missing
            // directory is skipped here, so the engine falls back to its own
            // default profile location, the same one a fresh install uses.
            if !pp.is_empty() && Path::new(&pp).is_dir() {
                // Stripped again on the way out: a config written before the
                // scan stopped leaking verbatim paths still holds a `\\?\`
                // prefix, and the engine hangs joining a server when it cannot
                // reach its profile (BattlEye lives under it).
                args.push(format!(
                    "-profiles={}",
                    platform::strip_verbatim_prefix(&pp)
                ));
            }
        }
    }

    if store.get("settings.windowMode").and_then(|v| v.as_bool()).unwrap_or(false) {
        args.push("-window".into());
    }
    // Electron parity, deliberate and surprising: dayz-launcher.ts only adds
    // these `if (customParamList.length === 0)`, so a single unrelated custom
    // parameter brings the intro back with nothing to explain why. Kept
    // identical so the two builds launch the same game; changing it is a
    // product call, not a port fix.
    if custom_list.is_empty() {
        args.push("-skipIntro".into());
        args.push("-noSplash".into());
    }
    if store.get("settings.noPause").and_then(|v| v.as_bool()).unwrap_or(false) {
        args.push("-noPause".into());
    }
    args
}
