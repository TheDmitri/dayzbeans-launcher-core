/**
 * Filesystem side of DZSA Launcher migration: locate `<Documents>/dzsalauncher/`
 * settings.json and hand its contents to the pure parser in `dzsa-import.ts`.
 *
 * Kept separate from the parser because Karma compiles every spec's import
 * graph with browser typings — Node builtins in the pure module would break the
 * test build, and nothing under `src/electron/*.spec.ts` may import this file.
 */

import * as path from 'path';
import * as fs from 'fs';

import {
  DzsaImportPreview,
  DzsaSettingsSnapshot,
  parseDzsaSnapshot,
  previewOfSnapshot,
} from './dzsa-import';

const DZSA_DIR_NAME = 'dzsalauncher';
const DZSA_SETTINGS_FILE = 'settings.json';

export function dzsaSettingsPath(documentsDir: string): string {
  return path.join(documentsDir, DZSA_DIR_NAME, DZSA_SETTINGS_FILE);
}

function readDzsaJson(settingsPath: string): unknown {
  let text: string;
  try {
    text = fs.readFileSync(settingsPath, 'utf8');
  } catch {
    return null;
  }
  try {
    return JSON.parse(text);
  } catch {
    // DZSA itself swallows a corrupt settings.json into fresh Settings; so do we.
    return null;
  }
}

/**
 * Detect a DZSA install and describe what is importable — counts and presence
 * flags only, never the values. Safe to call on every launch for a one-shot
 * migration prompt; cost is one small file read.
 *
 * @param documentsDir `app.getPath('documents')` in production — Electron resolves
 *                     the real known folder, so OneDrive-redirected Documents work.
 */
export async function detectDzsaImport(documentsDir: string): Promise<DzsaImportPreview> {
  const settingsPath = dzsaSettingsPath(documentsDir);
  const empty: DzsaImportPreview = {
    found: false,
    settingsPath,
    favourites: 0,
    hidden: 0,
    joinHistory: 0,
    hasDayZPath: false,
    hasIngameName: false,
    hasLaunchParameters: false,
    hasServerPassword: false,
    startsWindowed: false,
    noPause: false,
  };

  let stat: fs.Stats;
  try {
    stat = fs.statSync(settingsPath);
  } catch {
    return empty;
  }
  if (!stat.isFile() || stat.size === 0) {
    return empty;
  }

  const snapshot = parseDzsaSnapshot(readDzsaJson(settingsPath), settingsPath);
  if (!snapshot) {
    return empty;
  }

  return { found: true, settingsPath, ...previewOfSnapshot(snapshot) };
}

/**
 * Read the full importable snapshot. Returns null when no readable settings.json
 * exists — the caller should have run detectDzsaImport first anyway.
 */
export async function readDzsaImport(documentsDir: string): Promise<DzsaSettingsSnapshot | null> {
  const settingsPath = dzsaSettingsPath(documentsDir);
  return parseDzsaSnapshot(readDzsaJson(settingsPath), settingsPath);
}
