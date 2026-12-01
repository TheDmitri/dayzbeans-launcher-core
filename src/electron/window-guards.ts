/**
 * Navigation and window-open guards for every webContents the app creates.
 *
 * The renderer runs with the preload's electronAPI. Without these guards a
 * `window.open()` or `<a target="_blank">` (social links, article sources, mod
 * descriptions rendered from Workshop BBCode) opened a new BrowserWindow that
 * inherited the preload, i.e. a remote page with the launcher's IPC surface, and
 * a plain link click could navigate the main window itself away from the app.
 *
 * - Window opens: http(s) goes to the default browser, everything else is
 *   denied. No child window is ever created, so none can get the preload.
 * - Navigations: the app loads its pages from the main process (`loadURL`, which
 *   does not raise `will-navigate`) and routes with the URL hash, so a
 *   renderer-initiated navigation to another document is never the app's own.
 *   Same-document navigations are let through; http(s) elsewhere goes to the
 *   browser; everything else is denied.
 *
 * The decisions are pure (no electron) so they run under the Karma spec runner.
 */

export type WindowOpenDecision = 'external' | 'deny';
export type NavigationDecision = 'allow' | 'external' | 'deny';

function parse(url: string): URL | null {
  try {
    return new URL(url);
  } catch {
    return null;
  }
}

function isWeb(url: URL | null): url is URL {
  return !!url && (url.protocol === 'http:' || url.protocol === 'https:');
}

/** `setWindowOpenHandler`: never a child window. */
export function decideWindowOpen(url: string): WindowOpenDecision {
  return isWeb(parse(url)) ? 'external' : 'deny';
}

/** `will-navigate` / `will-frame-navigate` on the main frame. */
export function decideNavigation(currentUrl: string, targetUrl: string): NavigationDecision {
  const target = parse(targetUrl);
  const current = parse(currentUrl);
  if (target && current && sameDocument(current, target)) return 'allow';
  return isWeb(target) ? 'external' : 'deny';
}

/** Same page, at most a different hash (file:// has an opaque "null" origin, so compare fields). */
function sameDocument(a: URL, b: URL): boolean {
  return a.protocol === b.protocol && a.host === b.host && a.pathname === b.pathname && a.search === b.search;
}

/** The part of Electron's API the guards touch, so the wiring can be tested with a fake. */
export interface GuardedWebContents {
  getURL(): string;
  setWindowOpenHandler(handler: (details: { url: string }) => { action: 'deny' } | { action: 'allow' }): void;
  on(event: 'will-navigate', listener: (event: { preventDefault(): void }, url: string) => void): unknown;
  on(event: 'will-attach-webview', listener: (event: { preventDefault(): void }) => void): unknown;
}

/** Attaches the guards; `openExternal` is shell.openExternal in the app. */
export function guardWebContents(contents: GuardedWebContents, openExternal: (url: string) => void, log: (line: string) => void = () => {}): void {
  contents.setWindowOpenHandler(({ url }) => {
    if (decideWindowOpen(url) === 'external') {
      openExternal(url);
    } else {
      log(`Blocked window.open to ${url.slice(0, 200)}`);
    }
    return { action: 'deny' };
  });

  contents.on('will-navigate', (event, url) => {
    const decision = decideNavigation(contents.getURL(), url);
    if (decision === 'allow') return;
    event.preventDefault();
    if (decision === 'external') {
      openExternal(url);
    } else {
      log(`Blocked navigation to ${url.slice(0, 200)}`);
    }
  });

  // No <webview> tags: they would be another way to host a page next to the preload.
  contents.on('will-attach-webview', (event) => {
    event.preventDefault();
    log('Blocked <webview> attach');
  });
}
