//! Port of `mod-management.ts` + the Workshop-freshness rules from
//! `steam-service.ts` / `workshop-items.ts`: link names, item state decoding,
//! freshness decision, and the shared download-session bookkeeping.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;

use crate::platform;
use crate::vdf::DAYZ_APP_ID;

// ---------------------------------------------------------------------------
// Steam Workshop item state bits (ISteamUGC::GetItemState)
// ---------------------------------------------------------------------------

pub mod item_state {
    pub const SUBSCRIBED: u32 = 1;
    pub const LEGACY_ITEM: u32 = 2;
    pub const INSTALLED: u32 = 4;
    pub const NEEDS_UPDATE: u32 = 8;
    pub const DOWNLOADING: u32 = 16;
    pub const DOWNLOAD_PENDING: u32 = 32;
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemStateDecoded {
    pub subscribed: bool,
    pub installed: bool,
    pub downloading: bool,
    pub download_pending: bool,
    pub needs_update: bool,
    pub legacy_item: bool,
}

pub fn decode_item_state(state: u32) -> ItemStateDecoded {
    ItemStateDecoded {
        subscribed: state & item_state::SUBSCRIBED != 0,
        installed: state & item_state::INSTALLED != 0,
        downloading: state & item_state::DOWNLOADING != 0,
        download_pending: state & item_state::DOWNLOAD_PENDING != 0,
        needs_update: state & item_state::NEEDS_UPDATE != 0,
        legacy_item: state & item_state::LEGACY_ITEM != 0,
    }
}

// ---------------------------------------------------------------------------
// Freshness: what Steam's flags alone cannot tell us
// ---------------------------------------------------------------------------

/// The launch gate: state flags + timestamps folded into the verdict the
/// renderer displays. Mirrors the Electron checks exactly.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FreshnessInput {
    /// GetItemState bits.
    pub state: u32,
    /// Folder mtime on disk (seconds, Unix) — when the bits say installed.
    pub installed_at_secs: u64,
    /// Workshop `timeUpdated` from item details (seconds, Unix); 0 = unknown.
    pub workshop_updated_secs: u64,
    /// Timestamp the metadata-only tracker already acknowledged; 0 = none.
    pub acknowledged_secs: u64,
    /// Bytes Steam reports as downloaded vs needed.
    pub bytes_downloaded: u64,
    pub bytes_total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Freshness {
    pub is_installed: bool,
    pub is_downloading: bool,
    pub needs_update: bool,
    pub is_up_to_date: bool,
    pub progress: u32,
}

pub fn assess_freshness(input: FreshnessInput) -> Freshness {
    let s = decode_item_state(input.state);
    let is_installed = s.installed;
    let is_downloading = s.downloading || s.download_pending;

    // Needs-update: flag, or workshop newer than what sits on disk and not yet
    // acknowledged as metadata-only.
    let workshop_newer = input.workshop_updated_secs > 0
        && input.installed_at_secs > 0
        && input.workshop_updated_secs > input.installed_at_secs
        && input.workshop_updated_secs > input.acknowledged_secs;
    let needs_update = (is_installed && (s.needs_update || workshop_newer))
        && !is_downloading;

    let is_up_to_date = is_installed
        && !is_downloading
        && !(s.needs_update && input.workshop_updated_secs > input.installed_at_secs)
        && !workshop_newer;

    let progress = if input.bytes_total > 0 {
        ((input.bytes_downloaded * 100) / input.bytes_total).min(100) as u32
    } else if is_downloading {
        0
    } else {
        100
    };

    Freshness { is_installed, is_downloading, needs_update, is_up_to_date, progress }
}

// ---------------------------------------------------------------------------
// Mod link naming — must stay consistent between link creation and -mod argv
// ---------------------------------------------------------------------------

/// Linux: `@<workshopId>` symlinks directly inside the DayZ folder.
/// Windows: junctions under `<dayz>\!dzbl` so the mods stay grouped.
pub fn mod_link_name(workshop_id: u64) -> String {
    format!("@{workshop_id}")
}

/// Directory all Windows junctions live in.
pub fn windows_link_dir(dayz_dir: &Path) -> PathBuf {
    dayz_dir.join("!dzbl")
}

/// The link a given workshop id gets under `dayz_dir` on this platform.
pub fn link_path_for(dayz_dir: &Path, workshop_id: u64) -> PathBuf {
    if platform::is_windows() {
        windows_link_dir(dayz_dir).join(mod_link_name(workshop_id))
    } else {
        dayz_dir.join(mod_link_name(workshop_id))
    }
}

/// The `-mod=` list entry for one mod — the link *name*, since DayZ resolves
/// it relative to its own folder.
pub fn mod_arg_entry(dayz_dir: &Path, workshop_id: u64) -> String {
    link_path_for(dayz_dir, workshop_id)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| mod_link_name(workshop_id))
}

/// Windows junction for a local server mod lives under `!dzbl-local`,
/// Linux uses the `@dzbl_local_*` names straight in the DayZ dir.
pub fn local_link_path(dayz_dir: &Path, link_name: &str) -> PathBuf {
    if platform::is_windows() {
        dayz_dir.join("!dzbl-local").join(link_name)
    } else {
        dayz_dir.join(link_name)
    }
}

// ---------------------------------------------------------------------------
// Download sessions (mod-management.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPhase {
    Subscribing,
    WaitingDownload,
    Verifying,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug)]
struct Session {
    workshop_id: u64,
    phase: SessionPhase,
    started_ms: u64,
    cancelled: bool,
}

#[derive(Default)]
pub struct DownloadSessions {
    sessions: Mutex<HashMap<u64, Session>>,
}

impl DownloadSessions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start tracking a workshop download. Returns false when one is already
    /// active for this mod — unless it has been stale for 30 minutes, in which
    /// case the new request takes over.
    pub fn begin(&self, workshop_id: u64, now_ms: u64) -> bool {
        const STALE_MS: u64 = 30 * 60_000;
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match sessions.get(&workshop_id) {
            Some(s)
                if !matches!(s.phase, SessionPhase::Done | SessionPhase::Failed | SessionPhase::Cancelled)
                    && now_ms.saturating_sub(s.started_ms) < STALE_MS => false,
            _ => {
                sessions.insert(
                    workshop_id,
                    Session { workshop_id, phase: SessionPhase::Subscribing, started_ms: now_ms, cancelled: false },
                );
                true
            }
        }
    }

    pub fn set_phase(&self, workshop_id: u64, phase: SessionPhase) {
        if let Some(s) = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&workshop_id) {
            s.phase = phase;
        }
    }

    pub fn cancel(&self, workshop_id: u64) -> bool {
        if let Some(s) = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&workshop_id) {
            s.cancelled = true;
            s.phase = SessionPhase::Cancelled;
            return true;
        }
        false
    }

    pub fn is_cancelled(&self, workshop_id: u64) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&workshop_id)
            .map(|s| s.cancelled)
            .unwrap_or(false)
    }

    pub fn active(&self) -> Vec<u64> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|s| !matches!(s.phase, SessionPhase::Done | SessionPhase::Failed | SessionPhase::Cancelled))
            .map(|s| s.workshop_id)
            .collect()
    }

    pub fn finish(&self, workshop_id: u64, ok: bool) {
        self.set_phase(workshop_id, if ok { SessionPhase::Done } else { SessionPhase::Failed });
    }
}

// ---------------------------------------------------------------------------
// Link housekeeping — Linux side is symlinks; Windows junctions handled in app
// ---------------------------------------------------------------------------

/// Links inside `dayz_dir` the launcher owns: `@<digits>` on Linux, everything
/// under `!dzbl` + `!dzbl-local` on Windows.
pub fn list_owned_links(dayz_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if platform::is_windows() {
        for dir in [windows_link_dir(dayz_dir), dayz_dir.join("!dzbl-local")] {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                // Reparse points only (junctions/symlinks): a real file or
                // folder under !dzbl is not ours. The creation path already
                // refuses to replace one ("a manually installed mod"), and
                // orphan cleanup must not delete it either — it used to list
                // every entry, so a player's own file dropped in !dzbl was
                // classified as an orphan and removed at startup.
                // symlink_metadata does not follow, so a dangling link is
                // still seen as a link (and stays cleanup-eligible).
                out.extend(
                    entries
                        .flatten()
                        .filter(|e| {
                            std::fs::symlink_metadata(e.path())
                                .map(|m| m.file_type().is_symlink())
                                .unwrap_or(false)
                        })
                        .map(|e| e.path()),
                );
            }
        }
    } else if let Ok(entries) = std::fs::read_dir(dayz_dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let is_workshop = name
                .strip_prefix('@')
                .map(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
                .unwrap_or(false);
            if is_workshop || name.starts_with("@dzbl_local_") {
                out.push(e.path());
            }
        }
    }
    out
}

/// A link is valid when it resolves to an existing directory.
pub fn link_valid(link: &Path) -> bool {
    // symlink_metadata fails on dangling targets; follow the link instead.
    std::fs::metadata(link).map(|m| m.is_dir()).unwrap_or(false)
}

/// Links pointing at workshop content under `content_path` for `workshop_id`
/// whose name doesn't match, or dangling links — safe to remove.
pub fn find_orphans(dayz_dir: &Path) -> Vec<PathBuf> {
    list_owned_links(dayz_dir)
        .into_iter()
        .filter(|l| !link_valid(l))
        .collect()
}

/// Steam's workshop content dir for DayZ stable.
pub fn workshop_content_dir(steam_root: &Path, app_id: u64) -> PathBuf {
    // <steam>/steamapps/workshop/content/<appId>
    steam_root.join("steamapps").join("workshop").join("content").join(app_id.to_string())
}

/// Where a subscribed+installed item lives under a Steam library.
pub fn item_install_path(library_root: &Path, workshop_id: u64) -> PathBuf {
    library_root
        .join("steamapps")
        .join("workshop")
        .join("content")
        .join(DAYZ_APP_ID)
        .join(workshop_id.to_string())
}

#[cfg(all(test, windows))]
mod windows_link_tests {
    use super::{find_orphans, list_owned_links, windows_link_dir};

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("dzbl-links-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A junction, a real file and a real folder sit under !dzbl: only the
    /// junction is the launcher's to clean up. The file and folder are what a
    /// player puts there by hand, and startup cleanup used to delete the file
    /// (anything that is not a resolving directory was an "orphan").
    #[test]
    fn real_files_under_dzbl_are_not_ours_to_delete() {
        let root = scratch("reals");
        let dayz = root.join("DayZ");
        let dzbl = windows_link_dir(&dayz);
        let target = root.join("workshop").join("123456789");
        std::fs::create_dir_all(dzbl.join("!dzbl-local")).unwrap();
        std::fs::create_dir_all(&target).unwrap();

        junction::create(&target, dzbl.join("Some Mod")).unwrap();
        std::fs::write(dzbl.join("notes.txt"), b"the player put this here").unwrap();
        std::fs::create_dir_all(dzbl.join("RealFolder")).unwrap();

        let listed = list_owned_links(&dayz);
        let names: Vec<String> = listed
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["Some Mod".to_string()],
            "only the junction is owned"
        );

        // And none of the three is an orphan: the junction resolves, the real
        // entries are not ours to judge.
        assert!(find_orphans(&dayz).is_empty());

        let _ = junction::delete(dzbl.join("Some Mod"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A dangling junction (Steam removed the mod behind our back) is still
    /// listed as ours — the cleanup pass exists for exactly this one.
    #[test]
    fn a_dangling_junction_stays_an_orphan() {
        let root = scratch("dangling");
        let dayz = root.join("DayZ");
        let dzbl = windows_link_dir(&dayz);
        std::fs::create_dir_all(&dzbl).unwrap();
        junction::create(&root.join("gone"), dzbl.join("@123")).unwrap();

        let orphans = find_orphans(&dayz);
        assert_eq!(orphans.len(), 1, "the dangling junction only");
        // Not removed here: find_orphans classifies, the caller deletes. Asked
        // with `exists()` the answer would always be false: that follows the
        // reparse point to the target, which is exactly what is missing here.
        assert!(dzbl.join("@123").symlink_metadata().is_ok());

        let _ = junction::delete(dzbl.join("@123"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
