/**
 * Referer for YouTube embeds (server trailers, creator videos).
 *
 * The packaged app loads its page from file://, and Chromium never sends a
 * Referer from file://. Since 2025 YouTube refuses an embed request without
 * one: the player shows "Video player configuration error / Error 153" and the
 * video never loads. The dev server (http://localhost:4200) sends one, which is
 * why embeds only break in the released launcher.
 *
 * The main process adds the launcher's site as Referer to the embed document
 * request only. A request that already carries a Referer is left alone. The
 * player's own follow-up requests come from the embed page and carry its origin.
 *
 * Pure (no electron) so it runs under the Karma spec runner.
 */

/** `webRequest` filter: the embed document on both YouTube hosts. */
export const YOUTUBE_EMBED_URLS = [
  'https://www.youtube-nocookie.com/embed/*',
  'https://www.youtube.com/embed/*',
];

export const EMBED_REFERER = 'https://dayzbeanslauncher.com/';

/** Headers for an embed request: unchanged when a Referer is already set. */
export function withEmbedReferer(headers: Record<string, string>): Record<string, string> {
  const hasReferer = Object.keys(headers).some(name => name.toLowerCase() === 'referer');
  return hasReferer ? headers : { ...headers, Referer: EMBED_REFERER };
}

/** The part of Electron's session the hook touches, so the wiring can be tested with a fake. */
export interface RefererSession {
  webRequest: {
    onBeforeSendHeaders(
      filter: { urls: string[] },
      listener: (
        details: { requestHeaders: Record<string, string> },
        callback: (response: { requestHeaders: Record<string, string> }) => void
      ) => void
    ): void;
  };
}

export function installYouTubeReferer(session: RefererSession): void {
  session.webRequest.onBeforeSendHeaders({ urls: YOUTUBE_EMBED_URLS }, (details, callback) => {
    callback({ requestHeaders: withEmbedReferer(details.requestHeaders) });
  });
}
