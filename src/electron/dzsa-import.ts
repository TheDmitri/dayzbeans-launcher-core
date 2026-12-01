/**
 * Pure parsing for DZSA Launcher migration data — no Node imports on purpose.
 *
 * DZSA keeps everything under `<Documents>/dzsalauncher/` (their `AppConstants.UserPath`
 * resolves `Environment.SpecialFolder.Personal`), with `settings.json` holding
 * favourites, hidden servers, join history and launch options as plain Newtonsoft.Json
 * output. There is no obfuscation to defeat: the file is documented behaviour of a
 * launcher installed on the user's own machine, and reading it is what "keep your
 * favorites" requires.
 *
 * This module only turns that JSON into typed data; all filesystem access lives in
 * `dzsa-import-io.ts`. Keeping it dependency-free is what lets `dzsa-import.spec.ts`
 * run under Karma, which compiles every spec and its imports with browser typings —
 * a Node `fs` import anywhere in that graph fails the whole test build.
 *
 * <h2>What is deliberately NOT imported</h2>
 *
 * - `guid` — DZSA's per-install tracking id, sent on every API request. Importing it
 *   would adopt their telemetry identity; Beans has its own anonymous id.
 * - `favouritemods` — keyed by DZSA-internal server identity with no public meaning;
 *   without the matching server row it cannot be mapped faithfully.
 * - `previoussymlinks` — their `!dzsal` junction bookkeeping. Our `!dzbl` links are
 *   managed independently; importing their ledger could only mislead cleanup.
 * - `skipbe` / `runasadmin` — no Beans equivalent; silently dropping them changes
 *   launch behaviour in ways the user must choose themselves.
 * - `activefilters` — their filter flags have no one-to-one mapping onto our filter
 *   engine; re-selecting filters is cheap and obvious.
 *
 * <h2>Two reads, two trust levels</h2>
 *
 * `previewOfSnapshot` returns only counts and presence flags — enough for a migration
 * prompt — and never paths, names or secrets. `parseDzsaSnapshot` returns the full
 * snapshot for the actual import, after the user opted in.
 */

/** A server DZSA remembers, exactly as its ServerEndpoint serialises. */
export interface DzsaEndpoint {
  ip: string;
  port: number;
}

/** One `latestjoined` entry; `joined` is kept as the raw JSON value. */
export interface DzsaJoinEntry {
  endpoint: DzsaEndpoint;
  /** ISO-8601 string as Newtonsoft wrote it, or null when unreadable. */
  joined: string | null;
}

/**
 * The subset of DZSA settings.json worth migrating. Field names are DZSA's
 * JsonProperty names, normalised to camelCase; comments name the Beans target.
 */
export interface DzsaSettingsSnapshot {
  /** Absolute path of the file this snapshot was read from. */
  sourcePath: string;
  /** -> settings.dayzPath */
  dayzPath?: string;
  /** -> settings.profileName */
  ingameName?: string;
  /** -> settings.launchParameters */
  additionalParameters?: string;
  /** Read for the preview only: Beans has no saved server password to import it into. */
  lastPassword?: string;
  /** -> settings.launchParameters suffix (appended, their `-mod=` extra list). */
  additionalMods?: string;
  /** -> settings.windowMode */
  window?: boolean;
  /** -> settings.noPause */
  noPause?: boolean;
  noSplash?: boolean;
  noBenchmark?: boolean;
  scriptDebug?: boolean;
  discordPresence?: boolean;
  maxPing?: number;
  favourites: DzsaEndpoint[];
  hidden: DzsaEndpoint[];
  latestJoined: DzsaJoinEntry[];
}

/**
 * What a migration prompt may show without reading a single user value:
 * counts and presence flags only. `hasServerPassword` tells the UI whether the
 * "import password too" checkbox is meaningful — the password itself is only
 * ever returned inside a snapshot.
 */
export interface DzsaImportPreview {
  found: boolean;
  settingsPath: string;
  favourites: number;
  hidden: number;
  joinHistory: number;
  hasDayZPath: boolean;
  hasIngameName: boolean;
  hasLaunchParameters: boolean;
  hasServerPassword: boolean;
  /**
   * Values, not presence flags, and deliberately so: these are the only imported
   * settings that change how the game starts, and a prompt that folds them into
   * "launch options" turns the game windowed without ever naming it.
   */
  startsWindowed: boolean;
  noPause: boolean;
}

/**
 * Coerce one JSON value into a DzsaEndpoint, or null when it does not look like
 * `{"ip": string, "port": int}`. DZSA serialises ports as JSON numbers; anything
 * outside 1-65535 is corrupt data, not a server.
 */
function asEndpoint(value: unknown): DzsaEndpoint | null {
  if (!value || typeof value !== 'object') {
    return null;
  }
  const { ip, port } = value as { ip?: unknown; port?: unknown };
  if (typeof ip !== 'string' || ip.trim().length === 0 || ip.length > 253) {
    return null;
  }
  if (typeof port !== 'number' || !Number.isInteger(port) || port < 1 || port > 65535) {
    return null;
  }
  return { ip: ip.trim(), port };
}

function asEndpointList(value: unknown): DzsaEndpoint[] {
  if (!Array.isArray(value)) {
    return [];
  }
  const seen = new Set<string>();
  const endpoints: DzsaEndpoint[] = [];
  for (const entry of value) {
    const endpoint = asEndpoint(entry);
    if (!endpoint) {
      continue;
    }
    const key = `${endpoint.ip}:${endpoint.port}`;
    if (!seen.has(key)) {
      seen.add(key);
      endpoints.push(endpoint);
    }
  }
  return endpoints;
}

function asJoinList(value: unknown): DzsaJoinEntry[] {
  if (!Array.isArray(value)) {
    return [];
  }
  const entries: DzsaJoinEntry[] = [];
  for (const item of value) {
    if (!item || typeof item !== 'object') {
      continue;
    }
    const endpoint = asEndpoint((item as { endpoint?: unknown }).endpoint);
    if (!endpoint) {
      continue;
    }
    const rawJoined = (item as { joined?: unknown }).joined;
    const joined =
      typeof rawJoined === 'string' && !Number.isNaN(Date.parse(rawJoined)) ? rawJoined : null;
    entries.push({ endpoint, joined });
  }
  return entries;
}

/** Strings: only real, non-empty values migrate. */
function asString(value: unknown): string | undefined {
  return typeof value === 'string' && value.trim().length > 0 ? value : undefined;
}

function asBool(value: unknown): boolean | undefined {
  return typeof value === 'boolean' ? value : undefined;
}

function asPositiveInt(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isInteger(value) && value >= 0 ? value : undefined;
}

/**
 * Turn a parsed settings.json object into the migration snapshot. Returns null
 * when `raw` is not an object — a corrupt file means "no import", same as DZSA
 * itself falling back to fresh Settings.
 */
export function parseDzsaSnapshot(
  raw: unknown,
  sourcePath: string
): DzsaSettingsSnapshot | null {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
    return null;
  }
  const data = raw as Record<string, unknown>;

  return {
    sourcePath,
    dayzPath: asString(data['dayzpath']),
    ingameName: asString(data['ingamename']),
    additionalParameters: asString(data['additionalparameters']),
    lastPassword: asString(data['lastpassword']),
    additionalMods: asString(data['additionalmods']),
    window: asBool(data['window']),
    noPause: asBool(data['nopause']),
    noSplash: asBool(data['nosplash']),
    noBenchmark: asBool(data['nobenchmark']),
    scriptDebug: asBool(data['scriptdebug']),
    discordPresence: asBool(data['discordPresence']),
    maxPing: asPositiveInt(data['maxping']),
    favourites: asEndpointList(data['favourites']),
    hidden: asEndpointList(data['hidden']),
    latestJoined: asJoinList(data['latestjoined']),
  };
}

/**
 * Counts and presence flags from a snapshot — the only data the migration
 * prompt needs, deliberately free of every user value.
 */
export function previewOfSnapshot(
  snapshot: DzsaSettingsSnapshot
): Omit<DzsaImportPreview, 'found' | 'settingsPath'> {
  return {
    favourites: snapshot.favourites.length,
    hidden: snapshot.hidden.length,
    joinHistory: snapshot.latestJoined.length,
    hasDayZPath: snapshot.dayzPath !== undefined,
    hasIngameName: snapshot.ingameName !== undefined,
    hasLaunchParameters: snapshot.additionalParameters !== undefined,
    hasServerPassword: snapshot.lastPassword !== undefined,
    startsWindowed: snapshot.window ?? false,
    noPause: snapshot.noPause ?? false,
  };
}
