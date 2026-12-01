//! DZSA Launcher migration: locate `<Documents>/dzsalauncher/settings.json` and
//! turn it into typed data. Port of `src/electron/dzsa-import.ts` + the fs side
//! of `dzsa-import-io.ts` — same trust levels: `detect` returns counts and
//! presence flags only, `read` returns the full snapshot after the user opted in.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

const DZSA_DIR_NAME: &str = "dzsalauncher";
const DZSA_SETTINGS_FILE: &str = "settings.json";

/// A server DZSA remembers, exactly as its ServerEndpoint serialises.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DzsaEndpoint {
    pub ip: String,
    pub port: u16,
}

/// One `latestjoined` entry; `joined` is kept as the raw ISO-8601 string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DzsaJoinEntry {
    pub endpoint: DzsaEndpoint,
    /// ISO-8601 string as Newtonsoft wrote it, or None when unreadable.
    pub joined: Option<String>,
}

/// The subset of DZSA settings.json worth migrating.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DzsaSettingsSnapshot {
    /// Absolute path of the file this snapshot was read from.
    pub source_path: String,
    /// -> settings.dayzPath
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dayz_path: Option<String>,
    /// -> settings.profileName
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ingame_name: Option<String>,
    /// -> settings.launchParameters
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_parameters: Option<String>,
    /// Read for the preview only: Beans has no saved server password to import it into.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_password: Option<String>,
    /// -> settings.launchParameters suffix (appended, their `-mod=` extra list).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_mods: Option<String>,
    /// -> settings.windowMode
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<bool>,
    /// -> settings.noPause
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_pause: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_splash: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_benchmark: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_debug: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discord_presence: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_ping: Option<u64>,
    pub favourites: Vec<DzsaEndpoint>,
    pub hidden: Vec<DzsaEndpoint>,
    pub latest_joined: Vec<DzsaJoinEntry>,
}

/// What a migration prompt may show without reading a single user value.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DzsaImportPreview {
    pub found: bool,
    pub settings_path: String,
    pub favourites: usize,
    pub hidden: usize,
    pub join_history: usize,
    pub has_dayz_path: bool,
    pub has_ingame_name: bool,
    pub has_launch_parameters: bool,
    pub has_server_password: bool,
    /// These two are the values, not presence flags, and deliberately so: they
    /// are the only imported settings that change how the game starts, and a
    /// prompt that hides them behind "launch options" turns the game windowed
    /// without ever naming it. Booleans about the player's own preferences —
    /// nothing like the paths and passwords the flags above keep back.
    pub starts_windowed: bool,
    pub no_pause: bool,
}

pub fn dzsa_settings_path(documents_dir: &Path) -> PathBuf {
    documents_dir.join(DZSA_DIR_NAME).join(DZSA_SETTINGS_FILE)
}

fn read_dzsa_json(settings_path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(settings_path).ok()?;
    // DZSA itself swallows a corrupt settings.json into fresh Settings; so do we.
    serde_json::from_str(&text).ok()
}

/// Detect a DZSA install and describe what is importable — counts and presence
/// flags only, never the values.
pub fn detect_dzsa_import(documents_dir: &Path) -> DzsaImportPreview {
    let settings_path = dzsa_settings_path(documents_dir);
    let mut preview = DzsaImportPreview {
        found: false,
        settings_path: settings_path.to_string_lossy().into_owned(),
        ..Default::default()
    };

    let Ok(meta) = std::fs::metadata(&settings_path) else {
        return preview;
    };
    if !meta.is_file() || meta.len() == 0 {
        return preview;
    }

    let Some(snapshot) = parse_dzsa_snapshot(
        read_dzsa_json(&settings_path).as_ref(),
        &preview.settings_path,
    ) else {
        return preview;
    };

    preview.found = true;
    preview.favourites = snapshot.favourites.len();
    preview.hidden = snapshot.hidden.len();
    preview.join_history = snapshot.latest_joined.len();
    preview.has_dayz_path = snapshot.dayz_path.is_some();
    preview.has_ingame_name = snapshot.ingame_name.is_some();
    preview.has_launch_parameters = snapshot.additional_parameters.is_some();
    preview.has_server_password = snapshot.last_password.is_some();
    preview.starts_windowed = snapshot.window.unwrap_or(false);
    preview.no_pause = snapshot.no_pause.unwrap_or(false);
    preview
}

/// Read the full importable snapshot. `None` when no readable settings.json
/// exists — the caller should have run `detect_dzsa_import` first anyway.
pub fn read_dzsa_import(documents_dir: &Path) -> Option<DzsaSettingsSnapshot> {
    let settings_path = dzsa_settings_path(documents_dir);
    parse_dzsa_snapshot(
        read_dzsa_json(&settings_path).as_ref(),
        &settings_path.to_string_lossy(),
    )
}

/// Coerce one JSON value into a DzsaEndpoint. DZSA serialises ports as JSON
/// numbers; anything outside 1-65535 is corrupt data, not a server.
fn as_endpoint(value: &Value) -> Option<DzsaEndpoint> {
    let ip = value.get("ip")?.as_str()?;
    if ip.trim().is_empty() || ip.len() > 253 {
        return None;
    }
    let port = value.get("port")?.as_u64()?;
    if port == 0 || port > 65535 {
        return None;
    }
    Some(DzsaEndpoint {
        ip: ip.trim().to_owned(),
        port: port as u16,
    })
}

fn as_endpoint_list(value: Option<&Value>) -> Vec<DzsaEndpoint> {
    let mut seen = std::collections::HashSet::new();
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(as_endpoint)
        .filter(|e| seen.insert((e.ip.clone(), e.port)))
        .collect()
}

fn as_join_list(value: Option<&Value>) -> Vec<DzsaJoinEntry> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let endpoint = as_endpoint(item.get("endpoint")?)?;
            // Newtonsoft writes ISO-8601; keep strings that parse, null otherwise.
            let joined = item
                .get("joined")
                .and_then(Value::as_str)
                .filter(|s| chrono_like_valid(s))
                .map(str::to_owned);
            Some(DzsaJoinEntry { endpoint, joined })
        })
        .collect()
}

/// Loose stand-in for the TS `Date.parse` check: accepts ISO-8601-looking values.
fn chrono_like_valid(s: &str) -> bool {
    // Year-month-day + time separator. Anything DZSA writes passes; garbage does not.
    let b = s.as_bytes();
    b.len() >= 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn as_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

fn as_bool(value: Option<&Value>) -> Option<bool> {
    value.and_then(Value::as_bool)
}

fn as_positive_int(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

/// Turn a parsed settings.json value into the migration snapshot. Returns None
/// when `raw` is not an object — a corrupt file means "no import".
pub fn parse_dzsa_snapshot(raw: Option<&Value>, source_path: &str) -> Option<DzsaSettingsSnapshot> {
    let data = raw?.as_object()?;
    Some(DzsaSettingsSnapshot {
        source_path: source_path.to_owned(),
        dayz_path: as_string(data.get("dayzpath")),
        ingame_name: as_string(data.get("ingamename")),
        additional_parameters: as_string(data.get("additionalparameters")),
        last_password: as_string(data.get("lastpassword")),
        additional_mods: as_string(data.get("additionalmods")),
        window: as_bool(data.get("window")),
        no_pause: as_bool(data.get("nopause")),
        no_splash: as_bool(data.get("nosplash")),
        no_benchmark: as_bool(data.get("nobenchmark")),
        script_debug: as_bool(data.get("scriptdebug")),
        discord_presence: as_bool(data.get("discordPresence")),
        max_ping: as_positive_int(data.get("maxping")),
        favourites: as_endpoint_list(data.get("favourites")),
        hidden: as_endpoint_list(data.get("hidden")),
        latest_joined: as_join_list(data.get("latestjoined")),
    })
}
