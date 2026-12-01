import { ByteReader, parseVersionResource, pickGameVersion, readPeVersionInfo } from './pe-version';

/**
 * A minimal synthetic PE: DOS header, PE32+ headers, one .rsrc section holding an
 * RT_VERSION resource. No real game binary is involved.
 */
function utf16z(text: string): number[] {
  return [...text, '\0'].flatMap(ch => [ch.charCodeAt(0), 0]);
}
function pad4(bytes: number[]): number[] {
  while (bytes.length % 4) bytes.push(0);
  return bytes;
}
function le(value: number, size: 2 | 4): number[] {
  return Array.from({ length: size }, (_, i) => (value >>> (8 * i)) & 0xff);
}
/** One VS_VERSIONINFO-style block: wLength, wValueLength, wType, key, value, children. */
function block(key: string, value: number[], valueLength: number, type: 0 | 1, children: number[][] = []): number[] {
  const bytes = pad4([0, 0, 0, 0, 0, 0, ...utf16z(key)]);
  bytes.push(...value);
  pad4(bytes);
  for (const child of children) bytes.push(...pad4([...child]));
  const total = bytes.length;
  bytes.splice(0, 6, ...le(total, 2), ...le(valueLength, 2), ...le(type, 2));
  return bytes;
}
function stringEntry(key: string, text: string): number[] {
  return block(key, utf16z(text), text.length + 1, 1);
}
function fixedInfo(ms: number, ls: number): number[] {
  return [...le(0xfeef04bd, 4), ...le(0x10000, 4), ...le(ms, 4), ...le(ls, 4), ...le(ms, 4), ...le(ls, 4), ...new Array(28).fill(0)];
}
function versionInfo(ms: number, ls: number, strings: Record<string, string>): number[] {
  const table = block('040904b0', [], 0, 1, Object.entries(strings).map(([k, v]) => stringEntry(k, v)));
  return block('VS_VERSION_INFO', fixedInfo(ms, ls), 52, 0, [block('StringFileInfo', [], 0, 1, [table])]);
}

function buildPe(resource: number[]): Uint8Array {
  const sectionVa = 0x1000;
  const sectionRaw = 0x200;
  const dataAt = 0x58;
  const rsrc = new Array(dataAt).fill(0);
  const put = (at: number, bytes: number[]) => bytes.forEach((b, i) => (rsrc[at + i] = b));
  const dir = (at: number, id: number, target: number) => {
    put(at + 14, le(1, 2));
    put(at + 16, [...le(id, 4), ...le(target, 4)]);
  };
  dir(0x00, 16, 0x80000000 + 0x18);
  dir(0x18, 1, 0x80000000 + 0x30);
  dir(0x30, 0x409, 0x48);
  put(0x48, [...le(sectionVa + dataAt, 4), ...le(resource.length, 4)]);
  rsrc.push(...resource);

  const optionalSize = 240;
  const file = new Array(sectionRaw).fill(0);
  const at = (offset: number, bytes: number[]) => bytes.forEach((b, i) => (file[offset + i] = b));
  at(0, [0x4d, 0x5a]);
  at(0x3c, le(64, 4));
  at(64, [0x50, 0x45, 0, 0]);
  at(64 + 6, le(1, 2));
  at(64 + 20, le(optionalSize, 2));
  const opt = 64 + 24;
  at(opt, le(0x20b, 2));
  at(opt + 108, le(16, 4));
  at(opt + 112 + 16, [...le(sectionVa, 4), ...le(rsrc.length, 4)]);
  const section = opt + optionalSize;
  at(section, [0x2e, 0x72, 0x73, 0x72, 0x63]);
  at(section + 8, [...le(rsrc.length, 4), ...le(sectionVa, 4), ...le(rsrc.length, 4), ...le(sectionRaw, 4)]);
  file.push(...rsrc);
  return Uint8Array.from(file);
}

function readerOf(bytes: Uint8Array): ByteReader & { calls: number[][] } {
  const calls: number[][] = [];
  const reader = (async (offset: number, length: number) => {
    calls.push([offset, length]);
    return bytes.subarray(offset, offset + length);
  }) as ByteReader & { calls: number[][] };
  reader.calls = calls;
  return reader;
}

describe('pe-version', () => {
  const resource = versionInfo((1 << 16) | 29, (2 << 16) | 31438, { FileVersion: '1.29.162510', ProductVersion: '1.29' });

  it('reads the fixed info and both version strings from a PE file', async () => {
    const info = await readPeVersionInfo(readerOf(buildPe(resource)));
    expect(info).toEqual({ fixed: '1.29.2.31438', fileVersion: '1.29.162510', productVersion: '1.29' });
  });

  it('reads only small pieces of the file, never the whole of it', async () => {
    const exe = buildPe(resource);
    const large = new Uint8Array(exe.length + 4 * 1024 * 1024);
    large.set(exe);
    const reader = readerOf(large);
    expect((await readPeVersionInfo(reader))?.fileVersion).toBe('1.29.162510');
    const total = reader.calls.reduce((sum, [, length]) => sum + length, 0);
    expect(total).toBeLessThan(4096);
  });

  it('returns null for anything that is not a PE file', async () => {
    expect(await readPeVersionInfo(readerOf(new Uint8Array(10)))).toBeNull();
    expect(await readPeVersionInfo(readerOf(Uint8Array.from([0x4d, 0x5a, ...new Array(200).fill(0)])))).toBeNull();
    const truncated = buildPe(resource).subarray(0, 0x200 + 0x20);
    expect(await readPeVersionInfo(readerOf(truncated))).toBeNull();
  });

  it('parses a version resource with no string table', () => {
    const bare = block('VS_VERSION_INFO', fixedInfo((1 << 16) | 28, 0), 52, 0);
    expect(parseVersionResource(Uint8Array.from(bare))).toEqual({ fixed: '1.28.0.0', fileVersion: null, productVersion: null });
  });

  describe('pickGameVersion', () => {
    it('prefers a version string that says more than the fixed info', () => {
      expect(pickGameVersion({ fixed: '1.29.2.31438', fileVersion: '1.29.162510', productVersion: null })).toBe('1.29.162510');
    });

    it('falls back to major.minor when the string only repeats the 16-bit fields', () => {
      expect(pickGameVersion({ fixed: '1.29.2.31438', fileVersion: '1, 29, 2, 31438', productVersion: '1.29.2.31438' })).toBe('1.29');
      expect(pickGameVersion({ fixed: '1.28.0.0', fileVersion: null, productVersion: null })).toBe('1.28');
    });

    it('reads the real 1.30 exe, and never takes a build split over two 16-bit fields', () => {
      expect(pickGameVersion({ fixed: '1.30.164.289', fileVersion: '1.30.164.289', productVersion: '1.30.164289.70' })).toBe('1.30.164289.70');
      expect(pickGameVersion({ fixed: '1.30.0.0', fileVersion: '1.30.164.289', productVersion: null })).toBe('1.30');
    });

    it('knows nothing from an empty resource', () => {
      expect(pickGameVersion(null)).toBeNull();
      expect(pickGameVersion({ fixed: '0.0.0.0', fileVersion: null, productVersion: null })).toBeNull();
    });
  });
});
