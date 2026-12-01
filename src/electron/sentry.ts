/**
 * GlitchTip error reporting for the Electron MAIN process.
 *
 * This module initializes on import and must be imported FIRST in main.ts, so
 * that a crash during the rest of the startup sequence is still reported.
 *
 * WHY THIS IS SEPARATE FROM THE RENDERER
 * --------------------------------------
 * The renderer reports through `@sentry/angular` (see
 * services/core/sentry.service.ts) and talks to GlitchTip directly over HTTP.
 *
 * The main process does NOT use `@sentry/electron`: that SDK drags @sentry/node
 * and its whole OpenTelemetry auto-instrumentation tree (~110 MB of
 * node_modules shipped to every user) to report errors from a process that is
 * not a server. Instead:
 *
 * - native crashes go through Electron's built-in `crashReporter`, which posts
 *   the minidump to GlitchTip's Sentry-compatible minidump endpoint;
 * - main-process JS errors (uncaughtException / unhandledRejection) are posted
 *   as a minimal Sentry envelope over plain `https` — no SDK, no deps.
 */

import { app, crashReporter } from 'electron';
import * as https from 'https';
import * as crypto from 'crypto';
import Store from 'electron-store';
import { BUILD_ENV } from './config/build-env';

/**
 * Crash reporting is opt-out (Settings → Privacy). This is read here rather than
 * checked at each capture site on purpose: when it is off, `crashReporter` is
 * never started and no transport to GlitchTip is ever opened. "Disabled" means
 * nothing is sent, not that sending is filtered — which is the only version of
 * the claim that survives someone watching the traffic.
 *
 * `save-settings` (ipc-handlers.ts) writes this key, so the value here is the
 * one chosen during the previous session. A change takes effect on next launch.
 */
const settingsStore = new Store();
const crashReportingEnabled = settingsStore.get('settings.crashReporting', true) !== false;

/**
 * The DSNs are kept here rather than read from config/environment.ts, because that
 * module used to resolve the wrong environment file under the Electron tsc build.
 * That trap is now closed by config/build-env.ts, but the DSN is a single literal
 * either way and there is no reason to route it through the config loader.
 *
 * `app.isPackaged` alone is no longer sufficient to choose. It distinguishes
 * packaged from `npm start`, but a STAGING build is packaged too, and staging crashes
 * must not land in the feed of real user errors. BUILD_ENV is what separates them.
 */
const PRODUCTION_DSN = 'https://c27be1a984574273bcd96bbe49f75c60@glitchtip.dayzbeanslauncher.com/1';

/**
 * Separate GlitchTip project (id 2), shared by staging builds and local development,
 * so neither reaches production's feed. Kept in step with `sentryDsn` in
 * environments/environment.ts and environments/environment.staging.ts, which point
 * the renderer at the same project.
 */
const DEVELOPMENT_DSN = 'https://d48872f28f124e1080998a4f1b6ac11e@glitchtip.dayzbeanslauncher.com/2';

const isProductionBuild = app.isPackaged && BUILD_ENV === 'production';
const environmentTag = app.isPackaged ? BUILD_ENV : 'development';
const release = `dayz-beans-launcher@${app.getVersion()}`;

const dsn = crashReportingEnabled ? (isProductionBuild ? PRODUCTION_DSN : DEVELOPMENT_DSN) : null;
const parsedDsn = dsn ? parseDsn(dsn) : null;

/** https://key@host/project -> { envelopeUrl, minidumpUrl } for GlitchTip. */
function parseDsn(value: string): { envelopeUrl: string; minidumpUrl: string } | null {
  const match = /^https:\/\/([0-9a-f]+)@([^/]+)\/(\d+)$/.exec(value);
  if (!match) {
    return null;
  }
  const [, key, host, project] = match;
  return {
    envelopeUrl: `https://${host}/api/${project}/envelope/?sentry_key=${key}&sentry_version=7`,
    minidumpUrl: `https://${host}/api/${project}/minidump/?sentry_key=${key}`,
  };
}

if (!crashReportingEnabled) {
  console.log('ℹ️ Crash reporting disabled by user setting — GlitchTip reporting not initialized');
}

if (parsedDsn) {
  // Native crashes (main or renderer): the minidump lands in GlitchTip as a
  // crash report. Renderer JS errors still go through @sentry/angular; main JS
  // errors go through the envelope path below.
  crashReporter.start({
    productName: 'DayZ Beans Launcher',
    submitURL: parsedDsn.minidumpUrl,
    uploadToServer: true,
    compress: true,
    globalExtra: {
      'sentry[release]': release,
      'sentry[environment]': environmentTag,
      'sentry[tags][process]': 'main',
    },
  });

  process.on('uncaughtException', (error) => {
    console.error('Uncaught exception in main process:', error);
    reportError(error);
  });

  process.on('unhandledRejection', (reason) => {
    console.error('Unhandled rejection in main process:', reason);
    reportError(reason instanceof Error ? reason : new Error(String(reason)));
  });
}

/**
 * Posts one Sentry envelope carrying a minimal exception event. Fire-and-forget:
 * reporting must never delay or crash the code path it is reporting on.
 */
function reportError(error: Error): void {
  if (!parsedDsn) {
    return;
  }
  try {
    const event = buildEvent(error);
    const payload = JSON.stringify(event);
    const envelope = `${JSON.stringify({ event_id: event['event_id'], sent_at: new Date().toISOString() })}\n`
      + `${JSON.stringify({ type: 'event', length: payload.length })}\n`
      + payload;

    const request = https.request(parsedDsn.envelopeUrl, {
      method: 'POST',
      headers: { 'Content-Type': 'application/x-sentry-envelope' },
      timeout: 5000,
    });
    request.on('error', () => { /* never let reporting take the app down */ });
    request.on('timeout', () => request.destroy());
    request.end(envelope);
  } catch {
    // A crash report is never worth a crash.
  }
}

function buildEvent(error: Error): Record<string, unknown> {
  return {
    event_id: crypto.randomBytes(16).toString('hex'),
    timestamp: Date.now() / 1000,
    platform: 'node',
    level: 'error',
    // Redacted on purpose, same rationale as before: os.hostname() on a home PC
    // is routinely the owner's name and a crash report does not need it.
    server_name: 'redacted',
    release,
    environment: environmentTag,
    tags: { process: 'main' },
    sdk: { name: 'dzbl-minimal-envelope', version: '1.0.0' },
    exception: {
      values: [{
        type: error.name || 'Error',
        value: error.message || String(error),
        stacktrace: { frames: parseFrames(error.stack) },
      }],
    },
  };
}

/**
 * "at fn (file:line:col)" lines -> Sentry frames, oldest call last in the stack
 * string but Sentry wants them reversed. Personal directories are scrubbed the
 * same way scrubPersonalPaths used to do it for the SDK.
 */
function parseFrames(stack?: string): Record<string, unknown>[] {
  if (!stack) {
    return [];
  }
  const frames: Record<string, unknown>[] = [];
  for (const line of stack.split('\n').slice(1)) {
    const match = /at\s+(?:(.*?)\s+)?\(?([^()\s]+):(\d+):(\d+)\)?\s*$/.exec(line.trim());
    if (!match) {
      continue;
    }
    frames.push({
      function: match[1] || '<anonymous>',
      filename: scrubPersonalPaths(match[2]),
      lineno: Number(match[3]),
      colno: Number(match[4]),
    });
    if (frames.length >= 50) {
      break;
    }
  }
  return frames.reverse();
}

/**
 * Removes the account name from every path in an outgoing event.
 * A packaged launcher lives under the user's profile, so stack frames read
 * `C:\\Users\\Marc\\AppData\\Local\\Programs\\...` — that name is the person's
 * and none of it helps fix a crash.
 */
function scrubPersonalPaths(value: string): string {
  return value
    .replace(/([A-Za-z]:[\\/]+Users[\\/]+)[^\\/"']+/gi, '$1<user>')
    .replace(/(\/Users\/)[^/"']+/g, '$1<user>')
    .replace(/(\/home\/)[^/"']+/g, '$1<user>');
}

/**
 * True when main-process reporting is live. Only useful for logging — every
 * report path is a safe no-op when the DSN was never configured.
 */
export const isErrorReportingEnabled = Boolean(parsedDsn);
