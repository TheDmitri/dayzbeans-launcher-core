//! Port of `src/electron/protocol-handler.ts`'s `parseProtocolUrl`: the
//! `dayzbeans://` allowlist. Registration and window raising live in the app.

use serde::Serialize;
use std::collections::HashMap;

pub const PROTOCOL_NAME: &str = "dayzbeans";
const URL_PREFIX: &str = "dayzbeans://";

/// Nothing legitimate approaches this — a hostile page must not drive
/// megabyte-long URLs into the parser.
const MAX_URL_LENGTH: usize = 2048;

const MAX_QUERY_ENTRIES: usize = 8;
const MAX_QUERY_VALUE_LENGTH: usize = 256;
const MAX_ROUTE_SEGMENTS: usize = 4;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolAction {
    pub action: String,
    pub params: Vec<String>,
    pub query: HashMap<String, String>,
    pub raw_url: String,
}

fn is_host_and_port(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '_' | '-'))
}

fn is_numeric_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 20 && s.chars().all(|c| c.is_ascii_digit())
}

fn is_route_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Percent-decode one segment — decoding must not turn one segment into two.
fn decode_segment(segment: &str) -> String {
    let decoded = percent_decode(segment);
    if decoded.contains('/') || decoded.contains('\\') || decoded == ".." {
        String::new()
    } else {
        decoded
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h = (bytes[i + 1] as char).to_digit(16);
            let l = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (h, l) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    // '+' is a literal plus in path segments (form-encoding only in query).
    String::from_utf8_lossy(&out).into_owned()
}

fn decode_query(q: &str) -> String {
    percent_decode(&q.replace('+', " "))
}

/// Parse a `dayzbeans://` URL into an action, or None if it isn't one we accept.
pub fn parse_protocol_url(url: &str) -> Option<ProtocolAction> {
    if url.len() > MAX_URL_LENGTH {
        return None;
    }
    let rest = url.strip_prefix(URL_PREFIX)?;
    let (path_part, query_part) = match rest.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (rest, None),
    };
    let segments: Vec<String> = path_part
        .split('/')
        .filter(|s| !s.is_empty())
        .map(decode_segment)
        .collect();
    if segments.is_empty() {
        return None;
    }
    let action = segments[0].clone();
    let params: Vec<String> = segments[1..].to_vec();

    let ok = match action.as_str() {
        "server" => params.len() <= 2
            && matches!(params.first().map(String::as_str), Some("connect") | Some("view"))
            && params.get(1).map(|t| is_host_and_port(t)).unwrap_or(false),
        "mod" => params.len() <= 2
            && matches!(params.first().map(String::as_str), Some("subscribe") | Some("view"))
            && params.get(1).map(|id| is_numeric_id(id)).unwrap_or(false),
        "article" | "event" => {
            params.len() <= 1 && params.first().map(|p| is_numeric_id(p)).unwrap_or(false)
        }
        "navigate" => {
            params.len() <= MAX_ROUTE_SEGMENTS
                && !params.is_empty()
                && params.iter().all(|s| is_route_segment(s))
        }
        _ => false,
    };
    if !ok {
        return None;
    }

    let mut query = HashMap::new();
    if let Some(q) = query_part {
        for (i, pair) in q.split('&').enumerate() {
            if i >= MAX_QUERY_ENTRIES {
                break;
            }
            let (key, value) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            let key = decode_query(key);
            if matches!(key.as_str(), "__proto__" | "constructor" | "prototype") {
                continue;
            }
            let key: String = key.chars().take(64).collect();
            let value: String = decode_query(value).chars().take(MAX_QUERY_VALUE_LENGTH).collect();
            query.insert(key, value);
        }
    }

    Some(ProtocolAction { action, params, query, raw_url: url.to_string() })
}
