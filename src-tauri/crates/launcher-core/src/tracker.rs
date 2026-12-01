//! Port of `src/electron/mod-update-tracker.ts`: recognising metadata-only
//! workshop edits (Steam shows nothing to download, so the launch wait must not
//! wait forever) and the acknowledged-version store that survives restarts.

use std::collections::HashMap;
use std::sync::Mutex;

/// How long Steam gets to show any sign of a download before the edit is
/// called metadata-only.
pub const METADATA_ONLY_GRACE_MS: u64 = 45_000;
/// Minimum quiet period between the original request and a re-request.
pub const RETRIGGER_QUIET_MS: u64 = 10_000;
/// A request older than this without fresh observation is forgotten.
pub const REQUEST_EXPIRY_MS: u64 = 10 * 60_000;

/// Store key under which acknowledged workshop versions persist.
pub const ACKNOWLEDGED_KEY: &str = "modAcknowledgedWorkshopTimestamps";

#[derive(Default)]
struct Request {
    requested_at: u64,
    last_observed_at: u64,
    saw_activity: bool,
    retriggered_at: Option<u64>,
}

/// In-memory tracker state — the acknowledged map persists via JsonStore.
pub struct ModUpdateTracker {
    requests: Mutex<HashMap<String, Request>>,
    last_workshop_timestamps: Mutex<HashMap<String, u64>>,
    grace_ms: Mutex<u64>,
}

impl Default for ModUpdateTracker {
    fn default() -> Self {
        Self {
            requests: Mutex::new(HashMap::new()),
            last_workshop_timestamps: Mutex::new(HashMap::new()),
            grace_ms: Mutex::new(METADATA_ONLY_GRACE_MS),
        }
    }
}

pub struct ObservedState {
    pub is_installed: bool,
    pub is_downloading: bool,
    pub needs_update_flag: bool,
}

impl ModUpdateTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Shortens the grace period; the e2e suite uses it so a scenario does not
    /// wait 45 s. Port of `setMetadataOnlyGraceMs`.
    pub fn set_metadata_only_grace_ms(&self, ms: u64) {
        *self.grace_ms.lock().unwrap_or_else(|e| e.into_inner()) = ms;
    }

    fn retrigger_quiet_ms(&self) -> u64 {
        RETRIGGER_QUIET_MS.min(*self.grace_ms.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Record that a download was asked for at `now`. Ages saturate: a clock
    /// stepped back (NTP, manual change) must not underflow the u64 math.
    pub fn note_download_requested(&self, workshop_id: &str, now: u64) {
        let mut requests = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = requests.get_mut(workshop_id) {
            if now.saturating_sub(existing.last_observed_at) < REQUEST_EXPIRY_MS {
                if existing.retriggered_at.is_none()
                    && now.saturating_sub(existing.requested_at) >= self.retrigger_quiet_ms()
                {
                    existing.retriggered_at = Some(now);
                }
                return;
            }
        }
        requests.insert(
            workshop_id.to_string(),
            Request { requested_at: now, last_observed_at: now, saw_activity: false, retriggered_at: None },
        );
    }

    /// True when the mod's workshop edit is metadata-only: asked for and never
    /// showed activity, even after a quiet re-request.
    pub fn observe_state(&self, workshop_id: &str, state: ObservedState, now: u64) -> bool {
        let mut requests = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        let Some(request) = requests.get_mut(workshop_id) else {
            return false;
        };
        if now.saturating_sub(request.last_observed_at) > REQUEST_EXPIRY_MS {
            requests.remove(workshop_id);
            return false;
        }
        request.last_observed_at = now;
        if state.is_downloading || state.needs_update_flag {
            request.saw_activity = true;
            return false;
        }
        if request.saw_activity {
            requests.remove(workshop_id);
            return false;
        }
        if !state.is_installed || now.saturating_sub(request.requested_at) < *self.grace_ms.lock().unwrap_or_else(|e| e.into_inner()) {
            return false;
        }
        match request.retriggered_at {
            Some(r) if now.saturating_sub(r) >= self.retrigger_quiet_ms() => {
                requests.remove(workshop_id);
                true
            }
            _ => false,
        }
    }

    pub fn note_workshop_timestamp(&self, workshop_id: &str, timestamp: u64) {
        if timestamp > 0 {
            self.last_workshop_timestamps
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(workshop_id.to_string(), timestamp);
        }
    }

    pub fn last_workshop_timestamp(&self, workshop_id: &str) -> u64 {
        self.last_workshop_timestamps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(workshop_id)
            .copied()
            .unwrap_or(0)
    }

    /// The newest workshop version known to need no download for this mod, or 0.
    pub fn acknowledged_timestamp(&self, workshop_id: &str, store: &crate::store::JsonStore) -> u64 {
        store
            .get(ACKNOWLEDGED_KEY)
            .and_then(|v| v.as_object().cloned())
            .and_then(|m| m.get(workshop_id).and_then(|v| v.as_u64()))
            .unwrap_or(0)
    }

    /// Record that this workshop version needs no download. Only moves forward.
    pub fn acknowledge_timestamp(
        &self,
        workshop_id: &str,
        timestamp: u64,
        store: &crate::store::JsonStore,
    ) {
        if timestamp == 0 {
            return;
        }
        let mut all = store
            .get(ACKNOWLEDGED_KEY)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if all.get(workshop_id).and_then(|v| v.as_u64()).unwrap_or(0) >= timestamp {
            return;
        }
        all.insert(workshop_id.to_string(), serde_json::json!(timestamp));
        let _ = store.set(ACKNOWLEDGED_KEY, Some(serde_json::Value::Object(all)));
    }
}
