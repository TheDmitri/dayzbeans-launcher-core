//! The launcher's anonymous install identity — port of `electron/anonymous-id.ts`.
//! 64 hex chars, random by construction, persisted in the shared config store.
//! The id stays stable across renderer cache wipes and is readable before the
//! webview boots (the update check needs it).

use rand::RngCore;

use crate::store::JsonStore;

/// Key in the shared config, same as the Electron build used.
pub const ANONYMOUS_ID_KEY: &str = "anonymousId";

fn is_valid(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The id for this install, generated and persisted on first call.
///
/// `legacy_id` carries the renderer's old localStorage value so an existing
/// install keeps the identity the backend already knows it by.
pub fn get_anonymous_id(store: &JsonStore, legacy_id: Option<&str>) -> String {
    if let Some(serde_json::Value::String(stored)) = store.get(ANONYMOUS_ID_KEY) {
        if is_valid(&stored) {
            return stored.to_lowercase();
        }
    }

    let adopted = match legacy_id {
        Some(id) if is_valid(id) => id.to_lowercase(),
        _ => {
            let mut bytes = [0u8; 32];
            rand::rng().fill_bytes(&mut bytes);
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }
    };

    let _ = store.set(
        ANONYMOUS_ID_KEY,
        Some(serde_json::Value::String(adopted.clone())),
    );
    adopted
}

/// The stored id, or None when none exists yet. Never generates or writes one.
pub fn peek_anonymous_id(store: &JsonStore) -> Option<String> {
    match store.get(ANONYMOUS_ID_KEY) {
        Some(serde_json::Value::String(stored)) if is_valid(&stored) => {
            Some(stored.to_lowercase())
        }
        _ => None,
    }
}
