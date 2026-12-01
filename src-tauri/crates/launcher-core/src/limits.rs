//! Input bounds the Electron main process enforced with zod
//! (`src/electron/types/ipc-schemas.ts`). Rust's types already rule out the
//! shape errors; these are the value limits on top.

/// `MAX_PING_BATCH` — servers per `ping-servers-gamedig` call.
pub const MAX_PING_BATCH: usize = 5000;
/// `MAX_WORKSHOP_BATCH` — ids per `steam-get-workshop-items-batch` call.
pub const MAX_WORKSHOP_BATCH: usize = 1000;
/// `SNAPSHOT_MAX_BYTES` — the server-list snapshot payload.
pub const SNAPSHOT_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Concurrency bounds of `ping-servers-gamedig`.
pub const MAX_PING_CONCURRENCY: usize = 64;
/// `TimeoutMsSchema` upper bound.
pub const MAX_TIMEOUT_MS: u64 = 60_000;

/// `TimeoutMsSchema` (1..=60 000 ms), with the handler's default when absent.
pub fn timeout_ms(requested: Option<u64>, default_ms: u64) -> u64 {
    requested.unwrap_or(default_ms).clamp(1, MAX_TIMEOUT_MS)
}

/// Ping fan-out, 1..=64 (default 20 like the Electron service).
pub fn ping_concurrency(requested: Option<u32>) -> usize {
    (requested.unwrap_or(20) as usize).clamp(1, MAX_PING_CONCURRENCY)
}

/// `HostSchema` for the join target: 1–255 chars, nothing that could split or
/// start an argument (`-connect=` is a fixed prefix, but stay strict).
pub fn is_join_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 255
        && !host.starts_with('-')
        && !host.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// `HostSchema.regex(/^[A-Za-z0-9.-]+$/)` — what the system `ping` may get.
/// A leading `-` would be read as an option.
pub fn is_ping_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 255
        && !host.starts_with('-')
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// `localServerKey`: 32 lowercase hex chars, never a path.
pub fn is_local_server_key(key: &str) -> bool {
    key.len() == 32 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `PortSchema` from a JSON number: 1..=65535, no silent truncation.
pub fn port_from_u64(v: u64) -> Option<u16> {
    u16::try_from(v).ok().filter(|p| *p != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_timeouts_and_concurrency() {
        assert_eq!(timeout_ms(None, 3000), 3000);
        assert_eq!(timeout_ms(Some(0), 3000), 1);
        assert_eq!(timeout_ms(Some(10_000_000), 3000), MAX_TIMEOUT_MS);
        assert_eq!(ping_concurrency(None), 20);
        assert_eq!(ping_concurrency(Some(0)), 1);
        assert_eq!(ping_concurrency(Some(1_000_000)), 64);
    }

    #[test]
    fn hosts() {
        assert!(is_join_host("1.2.3.4"));
        assert!(is_join_host("play.example.com"));
        assert!(!is_join_host(""));
        assert!(!is_join_host("-mod=evil"));
        assert!(!is_join_host("1.2.3.4 -mod=x"));
        assert!(!is_join_host(&"a".repeat(256)));
        assert!(is_ping_host("1.2.3.4"));
        assert!(!is_ping_host("-i0.2"));
        assert!(!is_ping_host("a;b"));
    }

    #[test]
    fn keys_and_ports() {
        assert!(is_local_server_key("0123456789abcdef0123456789abcdef"));
        assert!(!is_local_server_key("../../etc/passwd"));
        assert!(!is_local_server_key("0123456789ABCDEF0123456789ABCDEF"));
        assert_eq!(port_from_u64(2302), Some(2302));
        assert_eq!(port_from_u64(0), None);
        assert_eq!(port_from_u64(70_000), None);
    }
}
