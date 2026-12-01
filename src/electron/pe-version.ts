/**
 * The version resource of a Windows executable, read without running it.
 *
 * Used to learn which DayZ build the player has installed, so a join to a server on
 * another build can be flagged before the mod download and the failed connect. The
 * client exe is the same file under Proton, so this works on Linux too.
 *
 * Only the bytes needed are read (headers, section table, resource directory, the one
 * version resource), through a reader the caller supplies: DayZ_x64.exe is tens of MB.
 * Pure byte work, no fs or Buffer, so it runs under the Karma spec runner; the fs side
 * is dayz-game-version.ts. The Tauri build has the same parser in launcher-core
 * (pe_version.rs).
 */

/** Reads up to `length` bytes at `offset`; may return fewer at the end of the file. */
export type ByteReader = (offset: number, length: number) => Promise<Uint8Array>;

export interface PeVersionInfo {
  /** VS_FIXEDFILEINFO file version as "a.b.c.d" (four 16-bit fields). */
  fixed: string | null;
  /** StringFileInfo "FileVersion", as the publisher wrote it. */
  fileVersion: string | null;
  /** StringFileInfo "ProductVersion". */
  productVersion: string | null;
}

const RT_VERSION = 16;
const FIXED_FILE_INFO_SIGNATURE = 0xfeef04bd;
/** A version resource is a few hundred bytes; anything this size is not one. */
const MAX_VERSION_RESOURCE = 64 * 1024;
const MAX_SECTIONS = 96;

interface Section { va: number; size: number; raw: number }

const u16 = (b: Uint8Array, at: number) => b[at] | (b[at + 1] << 8);
const u32 = (b: Uint8Array, at: number) => (b[at] | (b[at + 1] << 8) | (b[at + 2] << 16) | (b[at + 3] << 24)) >>> 0;

async function readExact(read: ByteReader, offset: number, length: number): Promise<Uint8Array | null> {
  if (offset < 0 || length <= 0) return null;
  const bytes = await read(offset, length);
  return bytes.length >= length ? bytes : null;
}

/** Null for anything that is not a PE file with a version resource; never throws on bad input. */
export async function readPeVersionInfo(read: ByteReader): Promise<PeVersionInfo | null> {
  const dos = await readExact(read, 0, 64);
  if (!dos || dos[0] !== 0x4d || dos[1] !== 0x5a) return null;
  const peAt = u32(dos, 0x3c);

  const coff = await readExact(read, peAt, 24);
  if (!coff || u32(coff, 0) !== 0x00004550) return null;
  const sectionCount = Math.min(u16(coff, 6), MAX_SECTIONS);
  const optionalSize = u16(coff, 20);

  const optional = await readExact(read, peAt + 24, optionalSize);
  if (!optional) return null;
  const magic = u16(optional, 0);
  const dirsAt = magic === 0x20b ? 112 : magic === 0x10b ? 96 : -1;
  if (dirsAt < 0 || optional.length < dirsAt + 24 || u32(optional, dirsAt - 4) < 3) return null;
  const resourceRva = u32(optional, dirsAt + 16);
  if (!resourceRva) return null;

  const table = await readExact(read, peAt + 24 + optionalSize, sectionCount * 40);
  if (!table) return null;
  const sections: Section[] = [];
  for (let i = 0; i < sectionCount; i++) {
    const at = i * 40;
    sections.push({ va: u32(table, at + 12), size: Math.max(u32(table, at + 8), u32(table, at + 16)), raw: u32(table, at + 20) });
  }
  const toOffset = (rva: number): number => {
    const section = sections.find(s => rva >= s.va && rva < s.va + s.size);
    return section ? section.raw + (rva - section.va) : -1;
  };

  const resourceAt = toOffset(resourceRva);
  if (resourceAt < 0) return null;

  // Resource tree: type (RT_VERSION) → name (first) → language (first) → data entry.
  const entries = async (dirAt: number) => {
    const header = await readExact(read, dirAt, 16);
    if (!header) return [];
    const count = Math.min(u16(header, 12) + u16(header, 14), 512);
    const body = await readExact(read, dirAt + 16, count * 8);
    if (!body) return [];
    return Array.from({ length: count }, (_, i) => ({ id: u32(body, i * 8), target: u32(body, i * 8 + 4) }));
  };
  // The high bit of an entry's target marks a subdirectory; the rest is its offset.
  const isDir = (target: number) => target >= 0x80000000;
  const dirOffset = (target: number) => target - 0x80000000;

  const versionType = (await entries(resourceAt)).find(e => e.id === RT_VERSION && isDir(e.target));
  if (!versionType) return null;
  const name = (await entries(resourceAt + dirOffset(versionType.target)))[0];
  if (!name || !isDir(name.target)) return null;
  const language = (await entries(resourceAt + dirOffset(name.target)))[0];
  if (!language || isDir(language.target)) return null;

  const dataEntry = await readExact(read, resourceAt + language.target, 16);
  if (!dataEntry) return null;
  const dataAt = toOffset(u32(dataEntry, 0));
  const dataSize = Math.min(u32(dataEntry, 4), MAX_VERSION_RESOURCE);
  if (dataAt < 0 || dataSize < 52) return null;
  const data = await read(dataAt, dataSize);

  return parseVersionResource(data);
}

/** VS_VERSIONINFO block: the fixed info by its signature, the two strings by their keys. */
export function parseVersionResource(data: Uint8Array): PeVersionInfo {
  let fixed: string | null = null;
  for (let at = 0; at + 16 <= data.length; at += 4) {
    if (u32(data, at) === FIXED_FILE_INFO_SIGNATURE) {
      const ms = u32(data, at + 8);
      const ls = u32(data, at + 12);
      fixed = `${ms >>> 16}.${ms & 0xffff}.${ls >>> 16}.${ls & 0xffff}`;
      break;
    }
  }
  return { fixed, fileVersion: versionString(data, 'FileVersion'), productVersion: versionString(data, 'ProductVersion') };
}

/** A String block: wLength, wValueLength, wType, the key, padding to 4 bytes, the value. */
function versionString(data: Uint8Array, key: string): string | null {
  const needle = [...key, '\0'].flatMap(ch => [ch.charCodeAt(0), 0]);
  for (let at = 6; at + needle.length <= data.length; at += 2) {
    if (!needle.every((byte, i) => data[at + i] === byte)) continue;
    const valueChars = u16(data, at - 4);
    let valueAt = (at + needle.length + 3) & ~3;
    let text = '';
    for (let i = 0; i < valueChars && valueAt + 1 < data.length; i++, valueAt += 2) {
      const code = u16(data, valueAt);
      if (code === 0) break;
      text += String.fromCharCode(code);
    }
    return text.trim() || null;
  }
  return null;
}

const numericParts = (text: string | null): number[] =>
  (text?.match(/\d+/g) ?? []).map(Number);

/**
 * The version to compare against servers, from what the exe carries.
 *
 * Servers report "1.29.162510" (major.minor.build). The fixed info cannot hold that build:
 * its fields are 16-bit and DayZ builds are past 65535, and a string may repeat them split
 * in two ("1.30.164.289"). So only a string carrying a whole build (a field past 65535 after
 * major.minor) is used, ProductVersion first ("1.30.164289.70" on the real 1.30 exe);
 * otherwise only major.minor is trusted, and the comparison then ignores the build.
 */
export function pickGameVersion(info: PeVersionInfo | null): string | null {
  if (!info) return null;
  for (const candidate of [info.productVersion, info.fileVersion]) {
    const parts = numericParts(candidate);
    if (parts.length >= 3 && parts.slice(2).some(n => n > 0xffff)) return parts.join('.');
  }
  const majorMinor = [info.fixed, info.productVersion, info.fileVersion]
    .map(numericParts)
    .find(p => p.length >= 2 && (p[0] > 0 || p[1] > 0));
  return majorMinor ? `${majorMinor[0]}.${majorMinor[1]}` : null;
}
