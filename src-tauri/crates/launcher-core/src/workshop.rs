//! Port of `src/electron/workshop-items.ts`: batched UGC details paging. The
//! page fetch is handed in so this stays testable (and the app wires the Steam
//! FFI call in).

use std::collections::HashMap;

/// What freshness checks and progress messages need from an item.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkshopItemSummary {
    pub title: String,
    pub time_updated: u64,
}

/// `WorkshopIdSchema` from ipc-schemas.ts: 1–20 ASCII digits. Every id that
/// reaches a filesystem path must pass this first.
pub fn is_workshop_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
}

/// Steam returns at most this many items per UGC query.
pub const WORKSHOP_QUERY_PAGE_SIZE: usize = 50;

/// Summaries keyed by workshop id. An item Steam did not return maps to an
/// empty summary — the same answer getItem gives for it. A page whose query
/// failed leaves its ids out entirely, so the caller can ask per item.
pub fn query_workshop_items<F>(
    mut get_items: F,
    ids: &[String],
) -> HashMap<String, WorkshopItemSummary>
where
    F: FnMut(&[u64]) -> Result<Vec<Option<(u64, String, u64)>>, String>,
{
    let mut summaries = HashMap::new();
    for page in ids.chunks(WORKSHOP_QUERY_PAGE_SIZE) {
        let page_ids: Vec<u64> = page.iter().filter_map(|s| s.parse().ok()).collect();
        match get_items(&page_ids) {
            Ok(items) => {
                for id in page {
                    summaries.insert(id.clone(), WorkshopItemSummary::default());
                }
                for (id, title, time_updated) in items.into_iter().flatten() {
                    summaries.insert(id.to_string(), WorkshopItemSummary { title, time_updated });
                }
            }
            Err(e) => {
                eprintln!("Batched workshop query failed for {} items: {e}", page.len());
            }
        }
    }
    summaries
}
