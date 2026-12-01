//! On-disk storage for the offline server-list snapshot — port of
//! `electron/snapshot-store.ts`. A plain file in the app data dir, written
//! atomically (temp + rename), read once at startup.

use std::path::Path;

use serde::{Deserialize, Serialize};

pub const SNAPSHOT_FILENAME: &str = "server-snapshot.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotEnvelope {
    pub format_version: i64,
    /// When the launcher fetched it (epoch ms).
    pub fetched_at: i64,
    /// When the backend generated it (ISO-8601).
    #[serde(default)]
    pub generated_at: String,
    /// Server ETag, replayed as If-None-Match on the next fetch.
    pub etag: Option<String>,
    #[serde(default)]
    pub limit: i64,
    /// Opaque snapshot JSON, exactly as received.
    pub payload: String,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotStat {
    pub exists: bool,
    pub bytes: u64,
    pub fetched_at: Option<i64>,
    pub generated_at: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteResult {
    pub success: bool,
    pub bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Write the snapshot atomically: temp file + rename, so a truncated write can
/// never become the snapshot the launcher reads at boot.
pub fn write_snapshot(path: &Path, envelope: &SnapshotEnvelope) -> WriteResult {
    let tmp = tmp_path(path);
    let result = (|| -> std::io::Result<usize> {
        let bytes = serde_json::to_vec(envelope)?;
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, path)?;
        Ok(bytes.len())
    })();
    match result {
        Ok(bytes) => WriteResult {
            success: true,
            bytes,
            error: None,
        },
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            WriteResult {
                success: false,
                bytes: 0,
                error: Some(e.to_string()),
            }
        }
    }
}

/// Read the snapshot, or None when there is no usable one. A corrupt file is
/// deleted: it can never become valid, and re-failing on every boot is worse
/// than falling back to the well-understood "no snapshot yet" state.
pub fn read_snapshot(path: &Path) -> Option<SnapshotEnvelope> {
    let raw = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<SnapshotEnvelope>(&raw) {
        Ok(env) if usable(&env) => Some(env),
        _ => {
            let _ = std::fs::remove_file(path);
            None
        }
    }
}

/// Already absent is the desired end state.
pub fn clear_snapshot(path: &Path) -> bool {
    let _ = std::fs::remove_file(path);
    true
}

/// Size and age without parsing the body for the UI — the stat read is cheap,
/// the envelope read is bounded by the file itself.
pub fn stat_snapshot(path: &Path) -> SnapshotStat {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let env = read_snapshot(path);
            SnapshotStat {
                exists: true,
                bytes: meta.len(),
                fetched_at: env.as_ref().map(|e| e.fetched_at),
                generated_at: env.and_then(|e| {
                    if e.generated_at.is_empty() {
                        None
                    } else {
                        Some(e.generated_at)
                    }
                }),
            }
        }
        Err(_) => SnapshotStat::default(),
    }
}

fn usable(env: &SnapshotEnvelope) -> bool {
    !env.payload.is_empty()
}

fn tmp_path(path: &Path) -> std::path::PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(".tmp");
    p.into()
}
