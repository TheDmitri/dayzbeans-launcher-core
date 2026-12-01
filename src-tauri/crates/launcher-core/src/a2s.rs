//! Steam server query (A2S) packets for DayZ: requests, split-reply
//! reassembly, A2S_INFO decoding and the DayZ binary payload inside A2S_RULES.
//!
//! Direct port of `src/electron/a2s/dayz-a2s-codec.ts` — see that file for why
//! gamedig's fixed-width decoder was not usable. All reads are bounds-checked
//! and capped: replies come from whatever answers on a UDP port.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

/// Ceilings for what a reply may make us hold. Real DayZ rules replies are 0.3-2 KB.
pub mod limits {
    /// Packets in one split reply.
    pub const MAX_PACKETS: u8 = 16;
    /// Bytes of one reassembled reply.
    pub const MAX_BYTES: usize = 64 * 1024;
    /// Mods kept from one server. The payload's own count is a single byte.
    pub const MAX_MODS: usize = 255;
    /// Characters kept from a server-supplied string (names, map, version).
    pub const MAX_TEXT: usize = 256;
}

/// The Steam app ids a DayZ server reports in its A2S_INFO GameID.
pub const DAYZ_APP_ID_STABLE: u32 = 221100;
pub const DAYZ_APP_ID_EXPERIMENTAL: u32 = 1024020;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GameEdition {
    Stable,
    Experimental,
}

/// Which client a server needs, from the app id in its A2S_INFO. Unknown means stable.
pub fn edition_from_app_id(app_id: Option<u32>) -> GameEdition {
    match app_id {
        Some(DAYZ_APP_ID_EXPERIMENTAL) => GameEdition::Experimental,
        _ => GameEdition::Stable,
    }
}

const HEADER_SINGLE: i32 = -1;
const HEADER_SPLIT: i32 = -2;

const TYPE_CHALLENGE: u8 = 0x41;
const TYPE_INFO: u8 = 0x49;
const TYPE_RULES: u8 = 0x45;

const NO_CHALLENGE: [u8; 4] = [0xff; 4];
const INFO_PAYLOAD: &[u8] = b"Source Engine Query\0";

/// Raised for any reply that is truncated, oversized or not what was asked for.
#[derive(Debug)]
pub struct A2sDecodeError(pub &'static str);

impl fmt::Display for A2sDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for A2sDecodeError {}

type DecodeResult<T> = Result<T, A2sDecodeError>;

// --------------------------------------------------------------------------------------
// Requests
// --------------------------------------------------------------------------------------

/// A2S_INFO request. Servers since 2020 answer the first one with a challenge to echo.
pub fn info_request(challenge: Option<&[u8]>) -> Vec<u8> {
    let tail = challenge.unwrap_or(&[]);
    let mut out = Vec::with_capacity(5 + INFO_PAYLOAD.len() + tail.len());
    out.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x54]);
    out.extend_from_slice(INFO_PAYLOAD);
    out.extend_from_slice(tail);
    out
}

/// A2S_RULES request; the first one carries -1 and is answered with a challenge.
pub fn rules_request(challenge: Option<&[u8]>) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x56]);
    out.extend_from_slice(challenge.unwrap_or(&NO_CHALLENGE));
    out
}

// --------------------------------------------------------------------------------------
// Reply framing
// --------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub enum A2sReply {
    Challenge([u8; 4]),
    Info,
    Rules,
}

/// Reads the type of a complete single-packet reply (`FF FF FF FF <type> ...`);
/// None for anything else. The body stays in `packet` — callers slice `[5..]`.
pub fn classify_reply(packet: &[u8]) -> Option<A2sReply> {
    if packet.len() < 5 || read_i32(packet, 0) != HEADER_SINGLE {
        return None;
    }
    match packet[4] {
        TYPE_CHALLENGE if packet.len() >= 9 => Some(A2sReply::Challenge(
            packet[5..9].try_into().unwrap(),
        )),
        TYPE_INFO => Some(A2sReply::Info),
        TYPE_RULES => Some(A2sReply::Rules),
        _ => None,
    }
}

/// Reassembles a split reply (Source format: id, total, number, max size).
///
/// `push` takes every datagram received for one request. It returns the full
/// packet once a single-packet reply or the last fragment arrives, and `Ok(None)`
/// while fragments are missing. Compressed (bzip2) replies are refused: DayZ does
/// not send them, and nothing here should decompress attacker-sized input.
#[derive(Default)]
pub struct SplitAssembler {
    parts: BTreeMap<u8, Vec<u8>>,
    total: u8,
    id: Option<i32>,
    bytes: usize,
}

impl SplitAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, datagram: &[u8]) -> DecodeResult<Option<Vec<u8>>> {
        if datagram.len() < 4 {
            return Err(A2sDecodeError("datagram too short"));
        }
        let header = read_i32(datagram, 0);
        if header == HEADER_SINGLE {
            if datagram.len() > limits::MAX_BYTES {
                return Err(A2sDecodeError("reply too large"));
            }
            return Ok(Some(datagram.to_vec()));
        }
        if header != HEADER_SPLIT {
            return Err(A2sDecodeError("not an A2S reply"));
        }
        if datagram.len() < 12 {
            return Err(A2sDecodeError("split header truncated"));
        }

        let id = read_i32(datagram, 4);
        if id < 0 {
            // high bit set
            return Err(A2sDecodeError("bzip2-compressed split replies are not supported"));
        }
        let total = datagram[8];
        let number = datagram[9];
        if total == 0 || total > limits::MAX_PACKETS || number >= total {
            return Err(A2sDecodeError("split reply announces an impossible packet count"));
        }
        match self.id {
            None => {
                self.id = Some(id);
                self.total = total;
            }
            Some(existing) if existing != id || self.total != total => {
                // A fragment of some other reply (a retransmission of an older
                // request): ignore it.
                return Ok(None);
            }
            _ => {}
        }
        if self.parts.contains_key(&number) {
            return Ok(None);
        }

        let payload = &datagram[12..];
        self.bytes += payload.len();
        if self.bytes > limits::MAX_BYTES {
            return Err(A2sDecodeError("reply too large"));
        }
        self.parts.insert(number, payload.to_vec());
        if self.parts.len() < self.total as usize {
            return Ok(None);
        }

        let mut out = Vec::with_capacity(self.bytes);
        for i in 0..self.total {
            out.extend_from_slice(&self.parts[&i]);
        }
        Ok(Some(out))
    }
}

// --------------------------------------------------------------------------------------
// A2S_INFO
// --------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct A2sInfo {
    pub name: String,
    pub map: String,
    pub folder: String,
    pub game: String,
    pub players: u8,
    pub max_players: u8,
    pub password_protected: bool,
    pub version: String,
    /// Port players connect on (EDF 0x80). None when the server does not send it.
    pub game_port: Option<u16>,
    /// App id from the 64-bit GameID (EDF 0x01): 221100 stable, 1024020 Experimental.
    pub app_id: Option<u32>,
    pub keywords: Vec<String>,
}

/// Decodes an A2S_INFO body (the bytes after the 0x49 type byte).
pub fn parse_info(body: &[u8]) -> DecodeResult<A2sInfo> {
    let mut reader = Reader::new(body);
    reader.u8()?; // protocol
    let name = reader.cstring()?;
    let map = reader.cstring()?;
    let folder = reader.cstring()?;
    let game = reader.cstring()?;
    reader.u16()?; // 16-bit app id, truncated for DayZ
    let players = reader.u8()?;
    let max_players = reader.u8()?;
    reader.u8()?; // bots
    reader.u8()?; // server type
    reader.u8()?; // environment
    let password_protected = reader.u8()? == 1;
    reader.u8()?; // VAC
    let version = reader.cstring()?;

    let mut game_port = None;
    let mut app_id = None;
    let mut keywords = Vec::new();
    if reader.remaining() > 0 {
        let edf = reader.u8()?;
        if edf & 0x80 != 0 {
            game_port = Some(reader.u16()?);
        }
        if edf & 0x10 != 0 {
            reader.skip(8)?; // server SteamID
        }
        if edf & 0x40 != 0 {
            reader.u16()?; // SourceTV port
            reader.cstring()?; // SourceTV name
        }
        if edf & 0x20 != 0 {
            keywords = reader
                .cstring()?
                .split(',')
                .filter(|s| !s.is_empty())
                .take(64)
                .map(String::from)
                .collect();
        }
        if edf & 0x01 != 0 {
            // GameID: the app id is its low 24 bits. Read the low dword only; the
            // high one holds mod and type bits we do not need.
            app_id = Some(reader.u32()? & 0xffffff);
            reader.skip(4)?;
        }
    }

    Ok(A2sInfo {
        name,
        map,
        folder,
        game,
        players,
        max_players,
        password_protected,
        version,
        // A zeroed port/app id means "not sent", matching the TS `|| null`.
        game_port: game_port.filter(|&p| p != 0),
        app_id: app_id.filter(|&id| id != 0),
        keywords,
    })
}

// --------------------------------------------------------------------------------------
// A2S_RULES and the DayZ payload
// --------------------------------------------------------------------------------------

#[derive(Debug, Default, PartialEq, Eq)]
pub struct A2sRules {
    /// Ordinary text rules (allowedBuild, dedicated, island, ...).
    pub rules: HashMap<String, String>,
    /// The DayZ binary payload chunks, keyed by their two-byte rule key (LE).
    pub chunks: Vec<RulesChunk>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesChunk {
    pub key: u16,
    pub value: Vec<u8>,
}

/// Decodes an A2S_RULES body (the bytes after the 0x45 type byte).
pub fn parse_rules(body: &[u8]) -> DecodeResult<A2sRules> {
    let mut reader = Reader::new(body);
    let count = reader.u16()?;
    let mut rules = HashMap::new();
    let mut chunks = Vec::new();
    for _ in 0..count {
        if reader.remaining() == 0 {
            break;
        }
        let key = reader.cbytes()?;
        let value = reader.cbytes()?;
        if key.len() == 2 {
            // DayZ escapes zero bytes out of its payload, so both key bytes are
            // non-zero and a two-byte key can only be a payload chunk.
            chunks.push(RulesChunk {
                key: u16::from_le_bytes([key[0], key[1]]),
                value: value.to_vec(),
            });
        } else if rules.len() < 64 {
            rules.insert(decode_text(key), decode_text(value));
        }
    }
    Ok(A2sRules { rules, chunks })
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayZRulesMod {
    /// Steam Workshop id; 0 when the mod is not published on the Workshop.
    pub workshop_id: u64,
    pub name: String,
}

#[derive(Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayZRulesPayload {
    pub protocol_version: u8,
    /// False when the server flagged an overflow: its list did not fit.
    pub complete: bool,
    pub mods: Vec<DayZRulesMod>,
    /// Key names the server accepts (`VPP`, `cftoolsRoot`...); not mods.
    pub signatures: Vec<String>,
}

/// Decodes the DayZ payload carried in the rule chunks: sort by key,
/// concatenate, unescape (01 01 -> 01, 01 02 -> 00, 01 03 -> FF), then version,
/// overflow flags, DLC flags, DLC hashes, the mod list (hash, id length nibble,
/// id, name) and signatures.
pub fn decode_dayz_rules(chunks: &[RulesChunk]) -> DecodeResult<DayZRulesPayload> {
    let mut sorted = chunks.to_vec();
    sorted.sort_by_key(|c| c.key);
    let joined: Vec<u8> = sorted.iter().flat_map(|c| c.value.iter().copied()).collect();
    let unescaped = unescape_payload(&joined);
    let mut reader = Reader::new(&unescaped);

    let protocol_version = reader.u8()?;
    let overflow = reader.u8()?;
    let dlc_flags = reader.u16()?;
    reader.skip(4 * dlc_flags.count_ones() as usize)?;

    let mut mods = Vec::new();
    let mod_count = reader.u8()?;
    for _ in 0..mod_count {
        reader.skip(4)?; // mod hash
        let id_length = (reader.u8()? & 0x0f) as usize;
        if id_length > 8 {
            return Err(A2sDecodeError("workshop id too long"));
        }
        let id_bytes = reader.bytes(id_length)?;
        let mut workshop_id: u64 = 0;
        for &byte in id_bytes.iter().rev() {
            workshop_id = workshop_id * 256 + u64::from(byte);
        }
        let name_len = reader.u8()? as usize;
        let name = decode_text(reader.bytes(name_len)?);
        if mods.len() < limits::MAX_MODS {
            mods.push(DayZRulesMod {
                workshop_id,
                name,
            });
        }
    }

    let mut signatures = Vec::new();
    if reader.remaining() > 0 {
        let signature_count = reader.u8()?;
        for _ in 0..signature_count {
            if reader.remaining() == 0 {
                break;
            }
            let len = reader.u8()? as usize;
            signatures.push(decode_text(reader.bytes(len)?));
        }
    }

    Ok(DayZRulesPayload {
        protocol_version,
        complete: overflow == 0,
        mods,
        signatures,
    })
}

/// Reverses DayZ's escaping. Done in one pass so an escaped 01 is never re-read.
pub fn unescape_payload(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x01 && i + 1 < bytes.len() {
            match bytes[i + 1] {
                0x01 => {
                    out.push(0x01);
                    i += 2;
                    continue;
                }
                0x02 => {
                    out.push(0x00);
                    i += 2;
                    continue;
                }
                0x03 => {
                    out.push(0xff);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

// --------------------------------------------------------------------------------------
// Byte helpers
// --------------------------------------------------------------------------------------

struct Reader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.offset
    }

    fn skip(&mut self, count: usize) -> DecodeResult<()> {
        self.need(count)?;
        self.offset += count;
        Ok(())
    }

    fn u8(&mut self) -> DecodeResult<u8> {
        self.need(1)?;
        let v = self.data[self.offset];
        self.offset += 1;
        Ok(v)
    }

    fn u16(&mut self) -> DecodeResult<u16> {
        self.need(2)?;
        let v = u16::from_le_bytes([self.data[self.offset], self.data[self.offset + 1]]);
        self.offset += 2;
        Ok(v)
    }

    fn u32(&mut self) -> DecodeResult<u32> {
        self.need(4)?;
        let v = u32::from_le_bytes(self.data[self.offset..self.offset + 4].try_into().unwrap());
        self.offset += 4;
        Ok(v)
    }

    fn bytes(&mut self, count: usize) -> DecodeResult<&'a [u8]> {
        self.need(count)?;
        let out = &self.data[self.offset..self.offset + count];
        self.offset += count;
        Ok(out)
    }

    /// Bytes up to the next zero, which is consumed. A missing terminator is an error.
    fn cbytes(&mut self) -> DecodeResult<&'a [u8]> {
        let end = self.data[self.offset..]
            .iter()
            .position(|&b| b == 0)
            .map(|p| self.offset + p)
            .ok_or(A2sDecodeError("unterminated string"))?;
        let out = &self.data[self.offset..end];
        self.offset = end + 1;
        Ok(out)
    }

    fn cstring(&mut self) -> DecodeResult<String> {
        Ok(decode_text(self.cbytes()?))
    }

    fn need(&self, count: usize) -> DecodeResult<()> {
        if self.remaining() < count {
            return Err(A2sDecodeError("reply truncated"));
        }
        Ok(())
    }
}

fn decode_text(bytes: &[u8]) -> String {
    // Server names arrive with stray control characters and trailing newlines.
    String::from_utf8_lossy(bytes)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .chars()
        .take(limits::MAX_TEXT)
        .collect()
}

fn read_i32(bytes: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}
