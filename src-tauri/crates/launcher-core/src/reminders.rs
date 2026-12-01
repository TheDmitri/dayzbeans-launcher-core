//! Port of `src/electron/event-reminder-policy.ts` — pure reminder planning.
//! The store writes and timer scheduling live in the app crate; this decides
//! what should happen.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Notify this long before the event starts.
pub const REMIND_BEFORE_MS: u64 = 30 * 60_000;
/// Still worth a "started N min ago" notification when the launcher opens late.
pub const LATE_GRACE_MS: u64 = 15 * 60_000;
/// Keep a fired reminder this long after the start.
pub const KEEP_AFTER_START_MS: u64 = 6 * 3_600_000;
/// JS setTimeout overflows above 2^31-1 ms; longer waits are re-planned on wake.
pub const MAX_TIMER_MS: u64 = (1u64 << 31) - 1;
/// The Events category lists events live now or starting within this window.
pub const EVENTS_WINDOW_MS: u64 = 7 * 24 * 3_600_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventReminder {
    pub event_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<u64>,
    /// ISO instant of the event start.
    pub start_at: String,
    /// Set once the notification has been shown (or deliberately skipped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified: Option<bool>,
}

/// Minimal RFC3339/ISO8601 → epoch-ms. Handles `YYYY-MM-DDTHH:MM[:SS[.fff]](Z|±HH:MM)`.
pub fn parse_iso_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    // ASCII only, so every byte slice below is on a char boundary (multi-byte
    // input used to panic); 16 is `YYYY-MM-DDTHH:MM`, seconds being optional.
    if !s.is_ascii() || s.len() < 16 {
        return None;
    }
    let (date_part, time_part) = s.split_at(10);
    if date_part.len() != 10 || &date_part[4..5] != "-" || &date_part[7..8] != "-" {
        return None;
    }
    let year: i64 = date_part[0..4].parse().ok()?;
    let month: i64 = date_part[5..7].parse().ok()?;
    let day: i64 = date_part[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // days since epoch — civil date algorithm.
    let days = days_from_civil(year, month, day);

    // Skip the 'T' (or space) separating date and time.
    let mut t = match time_part.strip_prefix(['T', ' ']) {
        Some(t) => t,
        None => return None,
    };
    let mut offset_min: i64 = 0;
    if let Some(pos) = t.find(['+', '-']) {
        let off = &t[pos..];
        t = &t[..pos];
        let sign: i64 = if off.starts_with('-') { -1 } else { 1 };
        let digits: String = off[1..].chars().filter(|c| c.is_ascii_digit()).collect();
        let hh: i64 = digits.get(0..2).and_then(|d| d.parse().ok()).unwrap_or(0);
        let mm: i64 = digits.get(2..4).and_then(|d| d.parse().ok()).unwrap_or(0);
        offset_min = sign * (hh * 60 + mm);
    } else if let Some(stripped) = t.strip_suffix('Z') {
        t = stripped;
    }
    if t.len() < 5 {
        return None;
    }
    let hh: i64 = t[0..2].parse().ok()?;
    if &t[2..3] != ":" {
        return None;
    }
    let mm: i64 = t[3..5].parse().ok()?;
    let ss: i64 = if t.len() >= 8 && &t[5..6] == ":" {
        t[6..8].parse().unwrap_or(0)
    } else {
        0
    };
    let ms = (days * 86_400 + (hh - offset_min.div_euclid(60)) * 3_600
        + (mm - offset_min.rem_euclid(60)) * 60
        + ss)
        * 1_000;
    Some(ms)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[derive(Debug, PartialEq)]
pub enum ReminderPlan {
    NotifyNow,
    Schedule { in_ms: u64 },
    Keep,
    Drop,
    /// planOnSet's variant: inside the window at click time, toast is enough.
    MarkNotified,
}

pub fn plan_reminder(reminder: &EventReminder, now_ms: i64) -> ReminderPlan {
    let Some(start) = parse_iso_ms(&reminder.start_at) else {
        return ReminderPlan::Drop;
    };
    if reminder.notified == Some(true) {
        return if now_ms > start + KEEP_AFTER_START_MS as i64 {
            ReminderPlan::Drop
        } else {
            ReminderPlan::Keep
        };
    }
    if now_ms > start + LATE_GRACE_MS as i64 {
        return ReminderPlan::Drop;
    }
    let notify_at = start - REMIND_BEFORE_MS as i64;
    if now_ms >= notify_at {
        return ReminderPlan::NotifyNow;
    }
    ReminderPlan::Schedule { in_ms: (notify_at - now_ms).min(MAX_TIMER_MS as i64) as u64 }
}

/// Plan for a reminder the player has just set: an event already inside the
/// 30-min window doesn't get an OS notification on top of the click.
pub fn plan_on_set(reminder: &EventReminder, now_ms: i64) -> ReminderPlan {
    match plan_reminder(reminder, now_ms) {
        ReminderPlan::NotifyNow => ReminderPlan::MarkNotified,
        other => other,
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FreshEvent {
    pub event_id: String,
    pub title: String,
    pub start_at: String,
    #[serde(default)]
    pub server_name: Option<String>,
    #[serde(default)]
    pub server_id: Option<u64>,
}

#[derive(Debug, Default)]
pub struct ReconcileResult {
    pub reminders: HashMap<String, EventReminder>,
    /// Ids whose title, start or server changed: they must be re-planned.
    pub updated: Vec<String>,
    /// Ids removed because the event is gone.
    pub dropped: Vec<String>,
}

/// Bring stored reminders in line with fresh event data.
pub fn reconcile_reminders(
    stored: HashMap<String, EventReminder>,
    fresh: &[FreshEvent],
    complete: bool,
    now_ms: i64,
) -> ReconcileResult {
    let by_id: HashMap<&str, &FreshEvent> =
        fresh.iter().map(|e| (e.event_id.as_str(), e)).collect();
    let mut reminders = HashMap::new();
    let mut updated = Vec::new();
    let mut dropped = Vec::new();

    for (id, reminder) in stored {
        if let Some(event) = by_id.get(id.as_str()) {
            let Some(new_start) = parse_iso_ms(&event.start_at) else {
                reminders.insert(id, reminder);
                continue;
            };
            let start_at = iso_string(new_start);
            let mut next = EventReminder {
                title: event.title.clone(),
                start_at: start_at.clone(),
                server_name: event.server_name.clone().or(reminder.server_name.clone()),
                server_id: event.server_id.or(reminder.server_id),
                ..reminder.clone()
            };
            let moved = start_at != iso_string(parse_iso_ms(&reminder.start_at).unwrap_or(0));
            if moved && reminder.notified == Some(true) && now_ms < new_start - REMIND_BEFORE_MS as i64 {
                next.notified = Some(false);
            }
            let changed = moved
                || next.title != reminder.title
                || next.server_name != reminder.server_name
                || next.server_id != reminder.server_id
                || next.notified != reminder.notified;
            if changed {
                updated.push(id.clone());
            }
            reminders.insert(id, next);
            continue;
        }

        let start = parse_iso_ms(&reminder.start_at);
        let should_be_listed = start
            .map(|s| now_ms < s && s - now_ms <= EVENTS_WINDOW_MS as i64)
            .unwrap_or(false);
        if complete && should_be_listed {
            dropped.push(id);
        } else {
            reminders.insert(id, reminder);
        }
    }
    ReconcileResult { reminders, updated, dropped }
}

/// What a click on a reminder's notification asks the renderer to open.
pub fn open_request_for(reminder: &EventReminder) -> serde_json::Value {
    match reminder.server_id {
        Some(id) => serde_json::json!({ "eventId": reminder.event_id, "serverId": id }),
        None => serde_json::json!({ "eventId": reminder.event_id }),
    }
}

/// Notification text for a reminder fired at `now_ms`.
pub fn reminder_text(reminder: &EventReminder, now_ms: i64) -> (String, String) {
    let start = parse_iso_ms(&reminder.start_at).unwrap_or(0);
    // JS Math.round: halves go up (floor(x + 0.5)).
    let minutes = ((start - now_ms) as f64 / 60_000.0 + 0.5).floor() as i64;
    let where_ = reminder
        .server_name
        .as_deref()
        .map(|s| format!(" on {s}"))
        .unwrap_or_default();
    let when = if minutes > 1 {
        format!("starts in {minutes} min")
    } else if minutes >= -1 {
        "is starting now".to_string()
    } else {
        format!("started {} min ago", -minutes)
    };
    ("Event reminder".to_string(), format!("{}{where_} {when}.", reminder.title))
}

/// Epoch-ms rendered back as `YYYY-MM-DDTHH:MM:SS.mmmZ` (UTC).
pub fn iso_string(ms: i64) -> String {
    // Render back as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
