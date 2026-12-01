//! Ported from `src/electron/a2s/dayz-a2s-codec.spec.ts` — same live-captured
//! reply vectors, same assertions.

use base64::Engine;
use launcher_core::a2s::*;

fn b64(s: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .expect("test vector must be valid base64")
}

const RULES_LARGE_B64: &str = concat!(
    "EQABCAACAQIBAgECFBhAmMkE4BC8rhVGb3J3YXJkIE9wZXJhdG9yIEdlYXKbSI2fBF3qa5QTUmVhcm1lZCBTZXJ2ZXIgUGFja37Z",
    "p90EdnWQrRBSZWFybWVkIExpY2Vuc2VkIh+5IwSbh/OtE1N1cnZpdm9yIEFuaW1hdGlvbnOc6f69AAIIAASPMzSXFlNreVogLSBT",
    "a3lib3ggT3ZlcmhhdWw/LBABAQSjWvyRDk1hZ09iZnVzY2F0aW9uaxDxXQRfQbCRE0ludmVudG9yeU1vdmVTb3VuZHOnLucQBCCe",
    "tpcORGFicyBGcmFtZXdvcmseeyopBOOY86oUR1NDIEdhbWV3b3IAAwgAbGQgQXNzZXRzeYTxcwSlBwaeHUFybWEgMiBIZWxpY29w",
    "dGVycyBSZW1hc3RlcmVkXQnDHAQ1hnmmEURheVotRXhwYW5zaW9uLUFJYdBjDwRxjnmmF0RheVotRXhwYW5zaW9uLU1pc3Npb25z",
    "Wu+DMwTkSpeoF0RheVotRXhwYQAECABuc2lvbi1IYXJkbGluZQYW1+0EoUiXqBVEYXlaLUV4cGFuc2lvbi1RdWVzdHO/NeQuBBae",
    "UpkVRGF5Wi1FeHBhbnNpb24tTWFya2V0ct4itQSKAQMhfhdEYXlaLUV4cGFuc2lvbi1MaWNlbnNlZMwVeKcE3d6ZiBdEYXlaLUV4",
    "AAUIAHBhbnNpb24tVmVoaWNsZXMXhIZUBFzemYgTRGF5Wi1FeHBhbnNpb24tQ29yZYMarIIEnaBwyhRJdHNBVHJlZSBGYWNlUGFp",
    "bnRzc8HGr2gEBLDvXBNDb21tdW5pdHkgRnJhbWV3b3JrEgthZmZlbmIzcnRWMgRBSjQ1C2NmdG8ABggAb2xzUm9vdAVjeW5lcANk",
    "YWIEZGF5eglkZXNpZ25mdWwJRXhwYW5zaW9uEUZyb3N0Yml0ZU9mZmljaWFsB0h1bnRlcnoMSW5jbGVtZW50RGFiC0l0c0FUcmVl",
    "ZXYyDkphY29iX01hbmdvX1YzCUpvc2VjaXRveARMNERTCmxpcQAHCAB1aWRyb2NrBnJ1ZmZhegNWUFCrRXNjYXBlIGZyb20gVGFy",
    "a292IGluc3BpcmVkIGFuZCBjcmVhdGVkIGZyb20gdGhlIGJvdHRvbSB1cCBhcyB0aGUgbW9zdCBwcm9ncmVzc2l2ZSBEYXlaIFN0",
    "YW5kYWxvbmUgbW9kZGVkIHNlAAgIAHJ2ZXIuIFRoaXMgaXMgdGhlIG5ldyBEYXlaIHN0YW5kYXJkLiBodHRwczovL2Rpc2NvcmQu",
    "Z2cvcmVhcm1lZABhbGxvd2VkQnVpbGQAMABjbGllbnRQb3J0ADAAZGVkaWNhdGVkADEAaXNsYW5kAENoZXJuYXJ1c1BsdXMAbGFu",
    "Z3VhZ2UANjU1NDUAcGxhdGZvcm0Ad2luAHJlcXVpcmVkQnVpbGQAMAByZXF1aXJlZFZlcnNpb24AMTI5AHRpbWVMZWZ0ADE1AA==",
);
const INFO_LARGE_B64: &str = concat!(
    "EVJlYXJtZWQgRVU0IHwgU29sbyBEdW8gVHJpbwBDaGVybmFydXNQbHVzAGRheXoARXNjYXBlIGZyb20gVGFya292IGluc3BpcmVk",
    "IGFuZCBjcmVhdGVkIGZyb20gdGhlIGJvdHRvbSB1cCBhcyB0AAAAb3kAZHcAATEuMjkuMTYzNzA5ALH+CBVEeSziyUABYmF0dGxl",
    "eWUsbm8zcmQsZXh0ZXJuYWwscHJpdkhpdmUsc2hhcmQxMjNBQkMsbHFzMjEsZXRtNi4wMDAwMDAsZW50bTUuMDAwMDAwLG1vZCwx",
    "MDoxMQCsXwMAAAAAAA==",
);
const RULES_SMALL_B64: &str = concat!(
    "CwABAgACAQIBAgECAyuLen8E3VNBrwhTdWV0YSBSVRsY2x4E6tQeYghDb2RlTG9ja8HGr2gEBLDvXBNDb21tdW5pdHkgRnJhbWV3",
    "b3JrCgtjZnRvb2xzUm9vdApDb2RlTG9ja3YzBGRheXoJZGVzaWduZnVsB0h1bnRlcnoMSW5jbGVtAAICAGVudERhYg5KYWNvYl9N",
    "YW5nb19WMwZteXJ0YW4DVlBQCVdhcmRvZy52MwECAGFsbG93ZWRCdWlsZAAwAGNsaWVudFBvcnQAMABkZWRpY2F0ZWQAMQBpc2xh",
    "bmQAY2hlcm5hcnVzcGx1cwBsYW5ndWFnZQA2NTU2MQBwbGF0Zm9ybQB3aW4AcmVxdWlyZWRCdWlsZAAwAHJlcXVpcmVkVmVyc2lv",
    "bgAxMjkAdGltZUxlZnQAMTUA",
);
const INFO_SMALL_B64: &str = concat!(
    "EVNVRVRBIFJVIHwgM1BQIHwgUFZQIE1PUkUgTE9PVCB8IFdJUEUgMTIuMDkAY2hlcm5hcnVzcGx1cwBkYXl6AAAAAHh4AGR3AAEx",
    "LjI5LjE2MzcwOQCx/ggMhCPq68lAAWJhdHRsZXllLGV4dGVybmFsLHByaXZIaXZlLHNoYXJkMTIzQUJDLGxxczEwLGV0bTIuMDAw",
    "MDAwLGVudG0yNC4wMDAwMDAsbW9kLDE3OjQzAKxfAwAAAAAA",
);

fn cstr(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(s.as_bytes());
    out.push(0);
}

fn le(out: &mut Vec<u8>, value: u64, bytes: usize) {
    for i in 0..bytes {
        out.push((value >> (8 * i)) as u8);
    }
}

fn info_body(app_id: Option<u32>, game_port: Option<u16>, version: Option<&str>, password: bool) -> Vec<u8> {
    let edf: u8 = game_port.map_or(0, |_| 0x80) | 0x20 | app_id.map_or(0, |_| 0x01);
    let mut out = vec![17u8];
    for s in ["Test server", "sakhal", "dayz", "DayZ"] {
        cstr(&mut out, s);
    }
    le(&mut out, u64::from(app_id.unwrap_or(0)), 2);
    out.extend_from_slice(&[0, 10, 0, 0x64, 0x77, password as u8, 0]);
    cstr(&mut out, version.unwrap_or("1.29.163709"));
    out.push(edf);
    if let Some(port) = game_port {
        le(&mut out, u64::from(port), 2);
    }
    cstr(&mut out, "battleye,no3rd");
    if let Some(id) = app_id {
        le(&mut out, u64::from(id), 4);
        out.extend_from_slice(&[0, 0, 0, 0]);
    }
    out
}

/// Unescaped DayZ payload, as the server builds it before escaping.
fn payload_bytes(mods: &[(u64, &str)], signatures: &[&str], overflow: u8, dlc_flags: u16) -> Vec<u8> {
    let mut out = vec![2u8, overflow];
    le(&mut out, u64::from(dlc_flags), 2);
    for _ in 0..dlc_flags.count_ones() {
        out.extend_from_slice(&[0x10, 0x20, 0x30, 0x40]);
    }
    out.push(mods.len() as u8);
    for &(id, name) in mods {
        let id_bytes: Vec<u8> = if id != 0 { (id as u32).to_le_bytes().to_vec() } else { vec![] };
        out.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        out.push(id_bytes.len() as u8);
        out.extend_from_slice(&id_bytes);
        out.push(name.len() as u8);
        out.extend_from_slice(name.as_bytes());
    }
    out.push(signatures.len() as u8);
    for s in signatures {
        out.push(s.len() as u8);
        out.extend_from_slice(s.as_bytes());
    }
    out
}

/// Escapes a payload and spreads it over two-byte keyed chunks, as DayZ does.
fn rules_chunks(payload: &[u8]) -> Vec<RulesChunk> {
    let mut escaped: Vec<u8> = Vec::new();
    for &byte in payload {
        match byte {
            0x01 => escaped.extend_from_slice(&[0x01, 0x01]),
            0x00 => escaped.extend_from_slice(&[0x01, 0x02]),
            0xff => escaped.extend_from_slice(&[0x01, 0x03]),
            _ => escaped.push(byte),
        }
    }
    let mut chunks = Vec::new();
    let mut i = 0usize;
    let mut n = 0u16;
    while i < escaped.len() {
        // Never split an escape pair across chunks
        let mut end = usize::min(i + 7, escaped.len());
        if escaped[end - 1] == 0x01 && end < escaped.len() {
            end += 1;
        }
        chunks.push(RulesChunk {
            key: (n + 1) | (2 << 8),
            value: escaped[i..end].to_vec(),
        });
        n += 1;
        i = end;
    }
    // Round trip through the A2S_RULES body format, so parse_rules is exercised as well
    let mut body = Vec::new();
    le(&mut body, chunks.len() as u64, 2);
    for chunk in &chunks {
        le(&mut body, u64::from(chunk.key), 2);
        body.push(0);
        body.extend_from_slice(&chunk.value);
        body.push(0);
    }
    parse_rules(&body).unwrap().chunks
}

fn fragment(id: u32, total: u8, number: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0xfe, 0xff, 0xff, 0xff];
    le(&mut out, u64::from(id), 4);
    out.extend_from_slice(&[total, number, 0xe0, 0x04]);
    out.extend_from_slice(payload);
    out
}

#[test]
fn decodes_info_of_modded_stable_server() {
    let info = parse_info(&b64(INFO_LARGE_B64)).unwrap();

    assert_eq!(info.name, "Rearmed EU4 | Solo Duo Trio");
    assert_eq!(info.map, "ChernarusPlus");
    assert_eq!(info.players, 111);
    assert_eq!(info.max_players, 121);
    assert_eq!(info.version, "1.29.163709");
    assert_eq!(info.game_port, Some(2302));
    assert_eq!(info.app_id, Some(221100));
    assert!(!info.password_protected);
    assert!(info.keywords.iter().any(|k| k == "no3rd"));
}

#[test]
fn reads_workshop_mods_matching_backend_list() {
    let parsed = parse_rules(&b64(RULES_LARGE_B64)).unwrap();
    let payload = decode_dayz_rules(&parsed.chunks).unwrap();

    assert_eq!(parsed.rules["island"], "ChernarusPlus");
    assert_eq!(payload.protocol_version, 2);
    assert!(payload.complete);
    let mut ids: Vec<u64> = payload.mods.iter().map(|m| m.workshop_id).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        [
            1559212036, 2116157322, 2291785308, 2291785437, 2444247391, 2449234595, 2490100317,
            2536780687, 2545327648, 2572328470, 2651195301, 2792982069, 2792984177, 2828486817,
            2828487396, 2868091107, 2911925622, 2918418331, 2931560672, 3396378781,
        ]
    );
    assert_eq!(
        payload.mods[0],
        DayZRulesMod {
            workshop_id: 2931560672,
            name: "Forward Operator Gear".into()
        }
    );
    assert_eq!(payload.signatures.len(), 18);
    assert!(payload.signatures.iter().any(|s| s == "cftoolsRoot"));
}

#[test]
fn decodes_a_small_mod_list() {
    let parsed = parse_rules(&b64(RULES_SMALL_B64)).unwrap();
    let payload = decode_dayz_rules(&parsed.chunks).unwrap();

    assert_eq!(
        payload.mods,
        [
            DayZRulesMod { workshop_id: 2940294109, name: "Sueta RU".into() },
            DayZRulesMod { workshop_id: 1646187754, name: "CodeLock".into() },
            DayZRulesMod { workshop_id: 1559212036, name: "Community Framework".into() },
        ]
    );
    assert_eq!(payload.signatures.len(), 10);
    assert_eq!(parse_info(&b64(INFO_SMALL_B64)).unwrap().players, 120);
}

#[test]
fn decodes_same_list_whatever_order_chunks_arrive() {
    let chunks = parse_rules(&b64(RULES_LARGE_B64)).unwrap().chunks;
    let mut shuffled = chunks.clone();
    shuffled.reverse();

    assert_eq!(
        decode_dayz_rules(&shuffled).unwrap().mods,
        decode_dayz_rules(&chunks).unwrap().mods
    );
}

#[test]
fn reads_experimental_app_id_from_game_id() {
    let info = parse_info(&info_body(Some(1024020), Some(2402), Some("1.30.164014"), false)).unwrap();

    assert_eq!(info.app_id, Some(1024020));
    assert_eq!(info.game_port, Some(2402));
    assert_eq!(edition_from_app_id(info.app_id), GameEdition::Experimental);
}

#[test]
fn treats_server_without_game_id_as_stable() {
    let info = parse_info(&info_body(None, None, None, false)).unwrap();

    assert!(info.app_id.is_none());
    assert!(info.game_port.is_none());
    assert_eq!(edition_from_app_id(info.app_id), GameEdition::Stable);
    assert_eq!(edition_from_app_id(Some(221100)), GameEdition::Stable);
}

#[test]
fn reports_password_flag() {
    assert!(parse_info(&info_body(Some(221100), Some(2302), None, true))
        .unwrap()
        .password_protected);
}

#[test]
fn keeps_non_workshop_mod_without_shifting_others() {
    let payload = decode_dayz_rules(&rules_chunks(&payload_bytes(
        &[(1559212036, "CF"), (0, "jp_client"), (1646187754, "Code Lock")],
        &["VPP"],
        0,
        0,
    )))
    .unwrap();

    assert_eq!(
        payload.mods,
        [
            DayZRulesMod { workshop_id: 1559212036, name: "CF".into() },
            DayZRulesMod { workshop_id: 0, name: "jp_client".into() },
            DayZRulesMod { workshop_id: 1646187754, name: "Code Lock".into() },
        ]
    );
    assert_eq!(payload.signatures, ["VPP"]);
}

#[test]
fn flags_overflowing_list_as_incomplete() {
    let payload = decode_dayz_rules(&rules_chunks(&payload_bytes(
        &[(1559212036, "CF")],
        &[],
        1,
        0,
    )))
    .unwrap();

    assert!(!payload.complete);
}

#[test]
fn skips_dlc_hashes_announced_by_flags() {
    let payload = decode_dayz_rules(&rules_chunks(&payload_bytes(
        &[(1559212036, "CF")],
        &[],
        0,
        0b11,
    )))
    .unwrap();

    assert_eq!(
        payload.mods,
        [DayZRulesMod { workshop_id: 1559212036, name: "CF".into() }]
    );
}

#[test]
fn unescapes_in_one_pass() {
    assert_eq!(
        unescape_payload(&[0x01, 0x01, 0x02, 0x01, 0x02, 0x01, 0x03, 0x05]),
        vec![0x01, 0x02, 0x00, 0xff, 0x05]
    );
}

#[test]
fn refuses_truncated_payload() {
    let bytes = payload_bytes(&[(1559212036, "Community Framework")], &[], 0, 0);
    let truncated = &bytes[..bytes.len() - 12];

    assert!(decode_dayz_rules(&rules_chunks(truncated)).is_err());
}

#[test]
fn builds_requests_with_and_without_challenge() {
    let challenge: &[u8] = &[1, 2, 3, 4];

    assert_eq!(&info_request(None)[..5], &[0xff, 0xff, 0xff, 0xff, 0x54]);
    assert_eq!(&info_request(None)[5..], b"Source Engine Query\0");
    let with_challenge = info_request(Some(challenge));
    assert_eq!(&with_challenge[with_challenge.len() - 4..], &[1, 2, 3, 4]);
    assert_eq!(
        rules_request(None),
        vec![0xff, 0xff, 0xff, 0xff, 0x56, 0xff, 0xff, 0xff, 0xff]
    );
    assert_eq!(&rules_request(Some(challenge))[5..], &[1, 2, 3, 4]);
}

#[test]
fn classifies_replies_and_ignores_others() {
    assert_eq!(
        classify_reply(&[0xff, 0xff, 0xff, 0xff, 0x41, 9, 8, 7, 6]),
        Some(A2sReply::Challenge([9, 8, 7, 6]))
    );
    assert_eq!(
        classify_reply(&[0xff, 0xff, 0xff, 0xff, 0x49, 1]),
        Some(A2sReply::Info)
    );
    assert_eq!(
        classify_reply(&[0xff, 0xff, 0xff, 0xff, 0x45, 0, 0]),
        Some(A2sReply::Rules)
    );
    assert_eq!(classify_reply(&[0xff, 0xff, 0xff, 0xff, 0x6d]), None);
    assert_eq!(classify_reply(&[1, 2, 3]), None);
}

#[test]
fn reassembles_split_packets_in_any_order() {
    let whole = vec![0xff, 0xff, 0xff, 0xff, 0x45, 1, 2, 3, 4, 5, 6];
    let mut assembler = SplitAssembler::new();

    assert_eq!(assembler.push(&fragment(7, 3, 2, &whole[8..])).unwrap(), None);
    assert_eq!(assembler.push(&fragment(7, 3, 0, &whole[..4])).unwrap(), None);
    assert_eq!(assembler.push(&fragment(7, 3, 0, &whole[..4])).unwrap(), None); // duplicate
    assert_eq!(assembler.push(&fragment(99, 3, 1, &[0xaa])).unwrap(), None); // another reply
    assert_eq!(
        assembler.push(&fragment(7, 3, 1, &whole[4..8])).unwrap(),
        Some(whole)
    );
}

#[test]
fn passes_single_packet_reply_through() {
    let packet = vec![0xff, 0xff, 0xff, 0xff, 0x49, 0];

    assert_eq!(SplitAssembler::new().push(&packet).unwrap(), Some(packet));
}

#[test]
fn refuses_compressed_oversized_and_out_of_range() {
    assert!(SplitAssembler::new()
        .push(&fragment(0x80000001, 2, 0, &[0; 4]))
        .is_err());
    assert!(SplitAssembler::new()
        .push(&fragment(1, limits::MAX_PACKETS + 1, 0, &[0; 4]))
        .is_err());
    assert!(SplitAssembler::new().push(&fragment(1, 2, 2, &[0; 4])).is_err());

    let mut big = SplitAssembler::new();
    assert_eq!(
        big.push(&fragment(1, 2, 0, &vec![0u8; limits::MAX_BYTES - 10])).unwrap(),
        None
    );
    assert!(big.push(&fragment(1, 2, 1, &[0; 20])).is_err());
}

#[test]
fn refuses_info_reply_cut_mid_string() {
    let body = info_body(Some(221100), Some(2302), None, false);
    assert!(parse_info(&body[..10]).is_err());
}
