//! Port of `src/electron/pe-version.ts` + `dayz-game-version.ts`: the version
//! resource of a Windows executable, read without running it, to learn which
//! DayZ build the player has installed. The client exe is the same file under
//! Proton, so this works on Linux too.
//!
//! Only the bytes needed are read (headers, section table, resource directory,
//! the one version resource): DayZ_x64.exe is tens of MB. Hand-written so no
//! PE crate is pulled in for a few hundred bytes of parsing.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

/// The DayZ client; DayZ_BE.exe (what the launch resolves) is the BattlEye
/// bootstrapper, versioned on its own.
pub const DAYZ_CLIENT_EXECUTABLE: &str = "DayZ_x64.exe";

const RT_VERSION: u32 = 16;
const FIXED_FILE_INFO_SIGNATURE: u32 = 0xfeef_04bd;
/// A version resource is a few hundred bytes; anything this size is not one.
const MAX_VERSION_RESOURCE: u32 = 64 * 1024;
const MAX_SECTIONS: u16 = 96;
const SUBDIR: u32 = 0x8000_0000;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PeVersionInfo {
    /// VS_FIXEDFILEINFO file version as "a.b.c.d" (four 16-bit fields).
    pub fixed: Option<String>,
    /// StringFileInfo "FileVersion", as the publisher wrote it.
    pub file_version: Option<String>,
    /// StringFileInfo "ProductVersion".
    pub product_version: Option<String>,
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn read_exact_at<R: Read + Seek>(r: &mut R, offset: u64, len: usize) -> Option<Vec<u8>> {
    if len == 0 {
        return None;
    }
    r.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// None for anything that is not a PE file with a version resource.
pub fn read_pe_version_info<R: Read + Seek>(r: &mut R) -> Option<PeVersionInfo> {
    let dos = read_exact_at(r, 0, 64)?;
    if &dos[..2] != b"MZ" {
        return None;
    }
    let pe_at = u32_at(&dos, 0x3c)? as u64;

    let coff = read_exact_at(r, pe_at, 24)?;
    if &coff[..4] != b"PE\0\0" {
        return None;
    }
    let section_count = u16_at(&coff, 6)?.min(MAX_SECTIONS) as usize;
    let optional_size = u16_at(&coff, 20)? as usize;

    let optional = read_exact_at(r, pe_at + 24, optional_size)?;
    let dirs_at = match u16_at(&optional, 0)? {
        0x20b => 112,
        0x10b => 96,
        _ => return None,
    };
    if u32_at(&optional, dirs_at - 4)? < 3 {
        return None;
    }
    let resource_rva = u32_at(&optional, dirs_at + 16)?;
    if resource_rva == 0 {
        return None;
    }

    let table = read_exact_at(r, pe_at + 24 + optional_size as u64, section_count * 40)?;
    // (virtual address, mapped size, raw file offset)
    let sections: Vec<(u32, u32, u32)> = (0..section_count)
        .filter_map(|i| {
            let at = i * 40;
            let size = u32_at(&table, at + 8)?.max(u32_at(&table, at + 16)?);
            Some((u32_at(&table, at + 12)?, size, u32_at(&table, at + 20)?))
        })
        .collect();
    let to_offset = |rva: u32| -> Option<u64> {
        sections
            .iter()
            .find(|(va, size, _)| rva >= *va && rva - va < *size)
            .map(|(va, _, raw)| *raw as u64 + (rva - va) as u64)
    };

    let resource_at = to_offset(resource_rva)?;
    // Resource directory entries as (id, target); the high bit of a target
    // marks a subdirectory, the rest is its offset from the resource start.
    let mut entries = |dir_at: u64| -> Vec<(u32, u32)> {
        let Some(header) = read_exact_at(r, dir_at, 16) else {
            return Vec::new();
        };
        let count = (u16_at(&header, 12).unwrap_or(0) as usize
            + u16_at(&header, 14).unwrap_or(0) as usize)
            .min(512);
        let Some(body) = read_exact_at(r, dir_at + 16, count * 8) else {
            return Vec::new();
        };
        (0..count)
            .filter_map(|i| Some((u32_at(&body, i * 8)?, u32_at(&body, i * 8 + 4)?)))
            .collect()
    };

    // type (RT_VERSION) → name (first) → language (first) → data entry
    let (_, version_type) = entries(resource_at)
        .into_iter()
        .find(|(id, target)| *id == RT_VERSION && target & SUBDIR != 0)?;
    let (_, name) = *entries(resource_at + (version_type & !SUBDIR) as u64).first()?;
    if name & SUBDIR == 0 {
        return None;
    }
    let (_, language) = *entries(resource_at + (name & !SUBDIR) as u64).first()?;
    if language & SUBDIR != 0 {
        return None;
    }

    let data_entry = read_exact_at(r, resource_at + language as u64, 16)?;
    let data_at = to_offset(u32_at(&data_entry, 0)?)?;
    let data_size = u32_at(&data_entry, 4)?.min(MAX_VERSION_RESOURCE) as usize;
    if data_size < 52 {
        return None;
    }
    let data = read_exact_at(r, data_at, data_size)?;
    Some(parse_version_resource(&data))
}

/// VS_VERSIONINFO block: the fixed info by its signature, the strings by their keys.
pub fn parse_version_resource(data: &[u8]) -> PeVersionInfo {
    let fixed = (0..data.len().saturating_sub(15))
        .step_by(4)
        .find(|&at| u32_at(data, at) == Some(FIXED_FILE_INFO_SIGNATURE))
        .and_then(|at| {
            let ms = u32_at(data, at + 8)?;
            let ls = u32_at(data, at + 12)?;
            Some(format!(
                "{}.{}.{}.{}",
                ms >> 16,
                ms & 0xffff,
                ls >> 16,
                ls & 0xffff
            ))
        });
    PeVersionInfo {
        fixed,
        file_version: version_string(data, "FileVersion"),
        product_version: version_string(data, "ProductVersion"),
    }
}

/// A String block: wLength, wValueLength, wType, the key, padding to 4 bytes, the value.
fn version_string(data: &[u8], key: &str) -> Option<String> {
    let needle: Vec<u8> = key
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(|c| c.to_le_bytes())
        .collect();
    let at = (6..data.len().saturating_sub(needle.len() - 1))
        .step_by(2)
        .find(|&at| data[at..].starts_with(&needle))?;
    let value_chars = u16_at(data, at - 4)? as usize;
    let value_at = (at + needle.len() + 3) & !3;
    let units: Vec<u16> = (0..value_chars)
        .map_while(|i| u16_at(data, value_at + i * 2))
        .take_while(|&c| c != 0)
        .collect();
    let text = String::from_utf16_lossy(&units).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn numeric_parts(text: Option<&str>) -> Vec<u64> {
    text.unwrap_or("")
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect()
}

fn join(parts: &[u64]) -> String {
    parts
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// The version to compare against servers. Servers report "1.29.162510"; the
/// fixed info's 16-bit fields cannot hold a DayZ build (past 65535), and a
/// string may repeat them split in two ("1.30.164.289"). So only a string that
/// carries a whole build (a field past 65535 after major.minor) is used,
/// ProductVersion first ("1.30.164289.70" on the real 1.30 exe); otherwise only
/// major.minor is trusted. Same rule as `pickGameVersion` in Electron.
pub fn pick_game_version(info: &PeVersionInfo) -> Option<String> {
    for candidate in [&info.product_version, &info.file_version] {
        let parts = numeric_parts(candidate.as_deref());
        if parts.len() >= 3 && parts[2..].iter().any(|&n| n > 0xFFFF) {
            return Some(join(&parts));
        }
    }
    [&info.fixed, &info.product_version, &info.file_version]
        .into_iter()
        .map(|v| numeric_parts(v.as_deref()))
        .find(|p| p.len() >= 2 && (p[0] > 0 || p[1] > 0))
        .map(|p| join(&p[..2]))
}

/// What one read of the client exe found, for the log line.
#[derive(Debug, Clone)]
pub struct GameVersionRead {
    pub version: Option<String>,
    pub info: Option<PeVersionInfo>,
    /// False when this came from the cache (already logged).
    pub fresh: bool,
}

type Cache = HashMap<PathBuf, (SystemTime, Option<PeVersionInfo>)>;
fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Version of `DayZ_x64.exe` in the folder of the resolved launch exe. Cached
/// by path + mtime: Steam rewrites the exe on an update, so a game updated
/// while the launcher is open is seen on the next join. None when unreadable.
pub fn read_game_version(launch_exe: &Path) -> Option<GameVersionRead> {
    let client = launch_exe.parent()?.join(DAYZ_CLIENT_EXECUTABLE);
    let mtime = std::fs::metadata(&client).and_then(|m| m.modified()).ok()?;
    if let Some((cached_mtime, info)) = cache().lock().ok()?.get(&client) {
        if *cached_mtime == mtime {
            return Some(GameVersionRead {
                version: info.as_ref().and_then(pick_game_version),
                info: info.clone(),
                fresh: false,
            });
        }
    }
    let info = read_pe_version_info(&mut File::open(&client).ok()?);
    if let Ok(mut c) = cache().lock() {
        c.insert(client, (mtime, info.clone()));
    }
    Some(GameVersionRead {
        version: info.as_ref().and_then(pick_game_version),
        info,
        fresh: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    // A minimal synthetic PE (DOS header, PE32+ headers, one .rsrc section with
    // an RT_VERSION resource), the same shape as pe-version.spec.ts builds.
    fn utf16z(text: &str) -> Vec<u8> {
        text.encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(|c| c.to_le_bytes())
            .collect()
    }
    fn pad4(mut b: Vec<u8>) -> Vec<u8> {
        while b.len() % 4 != 0 {
            b.push(0);
        }
        b
    }
    fn block(key: &str, value: &[u8], value_len: u16, kind: u16, children: &[Vec<u8>]) -> Vec<u8> {
        let mut b = pad4([vec![0; 6], utf16z(key)].concat());
        b = pad4([b, value.to_vec()].concat());
        for child in children {
            b = [b, pad4(child.clone())].concat();
        }
        let total = b.len() as u16;
        b[0..2].copy_from_slice(&total.to_le_bytes());
        b[2..4].copy_from_slice(&value_len.to_le_bytes());
        b[4..6].copy_from_slice(&kind.to_le_bytes());
        b
    }
    fn fixed_info(ms: u32, ls: u32) -> Vec<u8> {
        let mut b = Vec::new();
        for v in [FIXED_FILE_INFO_SIGNATURE, 0x10000, ms, ls, ms, ls] {
            b.extend(v.to_le_bytes());
        }
        b.extend([0u8; 28]);
        b
    }
    fn version_info(ms: u32, ls: u32, strings: &[(&str, &str)]) -> Vec<u8> {
        let entries: Vec<Vec<u8>> = strings
            .iter()
            .map(|(k, v)| block(k, &utf16z(v), v.encode_utf16().count() as u16 + 1, 1, &[]))
            .collect();
        let table = block("040904b0", &[], 0, 1, &entries);
        block(
            "VS_VERSION_INFO",
            &fixed_info(ms, ls),
            52,
            0,
            &[block("StringFileInfo", &[], 0, 1, &[table])],
        )
    }
    fn build_pe(resource: &[u8]) -> Vec<u8> {
        let (section_va, section_raw, data_at) = (0x1000u32, 0x200usize, 0x58usize);
        let mut rsrc = vec![0u8; data_at];
        let mut dir = |at: usize, id: u32, target: u32| {
            rsrc[at + 14..at + 16].copy_from_slice(&1u16.to_le_bytes());
            rsrc[at + 16..at + 20].copy_from_slice(&id.to_le_bytes());
            rsrc[at + 20..at + 24].copy_from_slice(&target.to_le_bytes());
        };
        dir(0x00, 16, SUBDIR | 0x18);
        dir(0x18, 1, SUBDIR | 0x30);
        dir(0x30, 0x409, 0x48);
        rsrc[0x48..0x4c].copy_from_slice(&(section_va + data_at as u32).to_le_bytes());
        rsrc[0x4c..0x50].copy_from_slice(&(resource.len() as u32).to_le_bytes());
        rsrc.extend(resource);

        let optional_size = 240usize;
        let mut f = vec![0u8; section_raw];
        let mut put = |at: usize, bytes: &[u8]| f[at..at + bytes.len()].copy_from_slice(bytes);
        put(0, b"MZ");
        put(0x3c, &64u32.to_le_bytes());
        put(64, b"PE\0\0");
        put(64 + 6, &1u16.to_le_bytes());
        put(64 + 20, &(optional_size as u16).to_le_bytes());
        let opt = 64 + 24;
        put(opt, &0x20bu16.to_le_bytes());
        put(opt + 108, &16u32.to_le_bytes());
        put(opt + 112 + 16, &section_va.to_le_bytes());
        put(opt + 112 + 20, &(rsrc.len() as u32).to_le_bytes());
        let section = opt + optional_size;
        put(section, b".rsrc");
        put(section + 8, &(rsrc.len() as u32).to_le_bytes());
        put(section + 12, &section_va.to_le_bytes());
        put(section + 16, &(rsrc.len() as u32).to_le_bytes());
        put(section + 20, &(section_raw as u32).to_le_bytes());
        f.extend(rsrc);
        f
    }

    fn sample() -> Vec<u8> {
        build_pe(&version_info(
            (1 << 16) | 29,
            (2 << 16) | 31438,
            &[("FileVersion", "1.29.162510"), ("ProductVersion", "1.29")],
        ))
    }

    #[test]
    fn reads_fixed_info_and_strings() {
        let info = read_pe_version_info(&mut Cursor::new(sample())).unwrap();
        assert_eq!(info.fixed.as_deref(), Some("1.29.2.31438"));
        assert_eq!(info.file_version.as_deref(), Some("1.29.162510"));
        assert_eq!(info.product_version.as_deref(), Some("1.29"));
        assert_eq!(pick_game_version(&info).as_deref(), Some("1.29.162510"));
    }

    #[test]
    fn rejects_what_is_not_a_pe_file() {
        assert!(read_pe_version_info(&mut Cursor::new(vec![0u8; 10])).is_none());
        let mut mz = vec![0u8; 200];
        mz[..2].copy_from_slice(b"MZ");
        assert!(read_pe_version_info(&mut Cursor::new(mz)).is_none());
        let truncated = sample()[..0x220].to_vec();
        assert!(read_pe_version_info(&mut Cursor::new(truncated)).is_none());
    }

    #[test]
    fn version_resource_without_strings() {
        let bare = block(
            "VS_VERSION_INFO",
            &fixed_info((1 << 16) | 28, 0),
            52,
            0,
            &[],
        );
        let info = parse_version_resource(&bare);
        assert_eq!(info.fixed.as_deref(), Some("1.28.0.0"));
        assert_eq!(info.file_version, None);
        assert_eq!(pick_game_version(&info).as_deref(), Some("1.28"));
    }

    #[test]
    fn pick_falls_back_to_major_minor_when_strings_repeat_fixed() {
        let info = PeVersionInfo {
            fixed: Some("1.29.2.31438".into()),
            file_version: Some("1, 29, 2, 31438".into()),
            product_version: Some("1.29.2.31438".into()),
        };
        assert_eq!(pick_game_version(&info).as_deref(), Some("1.29"));
        assert_eq!(pick_game_version(&PeVersionInfo::default()), None);
    }

    #[test]
    fn pick_reads_real_1_30_exe_and_never_a_split_build() {
        let real = PeVersionInfo {
            fixed: Some("1.30.164.289".into()),
            file_version: Some("1.30.164.289".into()),
            product_version: Some("1.30.164289.70".into()),
        };
        assert_eq!(pick_game_version(&real).as_deref(), Some("1.30.164289.70"));
        let split = PeVersionInfo {
            fixed: Some("1.30.0.0".into()),
            file_version: Some("1.30.164.289".into()),
            product_version: None,
        };
        assert_eq!(pick_game_version(&split).as_deref(), Some("1.30"));
    }

    #[test]
    fn reads_client_exe_next_to_launch_exe_and_caches() {
        let dir = std::env::temp_dir().join(format!("pe_version_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(DAYZ_CLIENT_EXECUTABLE), sample()).unwrap();
        let launch = dir.join("DayZ_BE.exe");
        let first = read_game_version(&launch).unwrap();
        assert_eq!(first.version.as_deref(), Some("1.29.162510"));
        assert!(first.fresh);
        assert!(!read_game_version(&launch).unwrap().fresh);
        assert!(read_game_version(&dir.join("missing").join("DayZ_BE.exe")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Against an installed game: DAYZ_EXE=/path/to/DayZ_x64.exe cargo test -- --ignored real_exe
    #[test]
    #[ignore]
    fn real_exe() {
        let path = std::env::var("DAYZ_EXE").expect("set DAYZ_EXE");
        let info = read_pe_version_info(&mut std::fs::File::open(path).unwrap()).unwrap();
        println!("{info:?} => {:?}", pick_game_version(&info));
        assert!(pick_game_version(&info).is_some());
    }
}
