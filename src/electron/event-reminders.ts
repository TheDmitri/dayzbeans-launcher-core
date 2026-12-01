import { BrowserWindow, Notification, app, powerMonitor } from 'electron';
import * as fs from 'fs';
import * as path from 'path';
import Store from 'electron-store';
import { z } from 'zod';
import { handle, NO_ARGS } from './ipc-register';
import { logToFile } from './logger';
import { EventReminder, FreshEvent, openRequestFor, planOnSet, planReminder, reconcileReminders, reminderText } from './event-reminder-policy';

/**
 * Persisted "Remind me" for boosted events.
 *
 * The renderer used to keep reminders in a component Set with a setTimeout that only
 * covered events under 24h away and was cleared as soon as the player left the server
 * list — so most reminders silently never fired. They now live here: stored in
 * electron-store, scheduled in the main process (which outlives every view), and
 * re-planned on every launch. Each fires one OS notification 30 minutes before the
 * start (see event-reminder-policy.ts). Nothing fires while the launcher is closed;
 * the next launch catches up within a short grace window.
 *
 * Timers are also re-planned when the machine wakes or the screen unlocks (a timer
 * frozen through a sleep would fire late or not at all), and the renderer reconciles the
 * store with fresh event data whenever the Events category loads (moved or cancelled
 * events). Clicking a notification focuses the window and asks the renderer to open the
 * Events category at that server ('event-reminder-open').
 */

const STORE_KEY = 'eventReminders';
const MAX_REMINDERS = 100;

const store = new Store();
const timers = new Map<string, ReturnType<typeof setTimeout>>();
let getWindow: () => BrowserWindow | null = () => null;

const ReminderInputSchema = z.object({
  eventId: z.string().min(1).max(64).regex(/^[A-Za-z0-9-]+$/, 'must be an event id'),
  title: z.string().min(1).max(255),
  serverName: z.string().max(255).optional(),
  serverId: z.number().int().positive().optional(),
  startAt: z.string().max(40).refine((v) => !Number.isNaN(Date.parse(v)), 'must be an ISO date')
});

/** What the renderer read from the Events category; `complete` = every page, no filter. */
const ReconcileInputSchema = z.object({
  events: z.array(ReminderInputSchema).max(500),
  complete: z.boolean()
});

function readAll(): Record<string, EventReminder> {
  const raw = store.get(STORE_KEY, {}) as unknown;
  return raw && typeof raw === 'object' ? (raw as Record<string, EventReminder>) : {};
}

function writeAll(all: Record<string, EventReminder>): void {
  store.set(STORE_KEY, all);
}

function iconPath(): string | undefined {
  const serve = process.argv.slice(1).some((a) => a === '--serve');
  const p = serve
    ? path.join(process.cwd(), 'src', 'assets', 'dayz_beans_launcher_256.png')
    : path.join(process.resourcesPath, 'assets', 'dayz_beans_launcher_256.png');
  return fs.existsSync(p) ? p : undefined;
}

function notify(reminder: EventReminder): void {
  const { title, body } = reminderText(reminder, Date.now());
  if (Notification.isSupported()) {
    const notification = new Notification({ title, body, icon: iconPath() });
    notification.on('click', () => {
      const win = getWindow();
      if (win && !win.isDestroyed()) {
        if (win.isMinimized()) win.restore();
        win.show();
        win.focus();
        // The renderer opens the Events category scrolled to this server
        win.webContents.send('event-reminder-open', openRequestFor(reminder));
      }
    });
    notification.show();
  }
  logToFile(`Event reminder fired: ${reminder.eventId}`);
}

function clearTimer(eventId: string): void {
  const t = timers.get(eventId);
  if (t) {
    clearTimeout(t);
    timers.delete(eventId);
  }
}

/**
 * Apply the policy to one reminder: notify, (re)schedule, keep or drop. `justSet` is a
 * reminder the player created this instant: inside the 30-minute window it is marked
 * notified without an OS alert (the renderer toast covers it).
 */
function plan(eventId: string, justSet = false): void {
  clearTimer(eventId);
  const all = readAll();
  const reminder = all[eventId];
  if (!reminder) return;

  const now = Date.now();
  const action = justSet ? planOnSet(reminder, now) : planReminder(reminder, now);
  switch (action.kind) {
    case 'mark-notified':
      all[eventId] = { ...reminder, notified: true };
      writeAll(all);
      break;
    case 'notify-now':
      notify(reminder);
      all[eventId] = { ...reminder, notified: true };
      writeAll(all);
      break;
    case 'schedule':
      // Re-plan on wake rather than notify blindly: the wait may have been capped,
      // or the machine may have slept past the time.
      timers.set(eventId, setTimeout(() => plan(eventId), action.inMs));
      break;
    case 'drop':
      delete all[eventId];
      writeAll(all);
      break;
    case 'keep':
      break;
  }
}

/** Event ids that currently have a reminder (fired ones included, until they expire). */
export function listReminderIds(): string[] {
  return Object.keys(readAll());
}

export function setReminder(input: EventReminder): string[] {
  const all = readAll();
  const ids = Object.keys(all);
  if (!all[input.eventId] && ids.length >= MAX_REMINDERS) {
    // Oldest-start first out: the store is not a place to accumulate forever.
    const oldest = ids.sort((a, b) => Date.parse(all[a].startAt) - Date.parse(all[b].startAt))[0];
    clearTimer(oldest);
    delete all[oldest];
  }
  all[input.eventId] = {
    eventId: input.eventId,
    title: input.title,
    serverName: input.serverName,
    serverId: input.serverId,
    startAt: new Date(input.startAt).toISOString()
  };
  writeAll(all);
  plan(input.eventId, true);
  return listReminderIds();
}

/** Update moved events, drop cancelled ones (see reconcileReminders), re-plan what changed. */
export function reconcile(events: FreshEvent[], complete: boolean): string[] {
  const result = reconcileReminders(readAll(), events, complete, Date.now());
  if (result.updated.length === 0 && result.dropped.length === 0) {
    return listReminderIds();
  }
  writeAll(result.reminders);
  result.dropped.forEach(clearTimer);
  result.updated.forEach((id) => plan(id));
  logToFile(`Event reminders reconciled: ${result.updated.length} updated, ${result.dropped.length} dropped`);
  return listReminderIds();
}

/** Re-plan every stored reminder: at launch, and after sleep or a locked screen. */
function replanAll(): void {
  for (const id of listReminderIds()) {
    plan(id);
  }
}

export function removeReminder(eventId: string): string[] {
  clearTimer(eventId);
  const all = readAll();
  delete all[eventId];
  writeAll(all);
  return listReminderIds();
}

/**
 * Re-plan every stored reminder (on launch) and register the renderer channels.
 * Call once, after app 'ready'.
 */
export function initEventReminders(windowGetter: () => BrowserWindow | null): void {
  getWindow = windowGetter;

  handle('event-reminder-list', NO_ARGS, () => listReminderIds());
  handle('event-reminder-set', z.tuple([ReminderInputSchema]), (input) => setReminder(input));
  handle('event-reminder-remove', z.tuple([ReminderInputSchema.shape.eventId]), (eventId) => removeReminder(eventId));
  handle('event-reminder-reconcile', z.tuple([ReconcileInputSchema]), ({ events, complete }) => reconcile(events, complete));

  replanAll();
  // A timer does not run while the machine sleeps; re-plan on wake and on unlock so a
  // reminder due meanwhile fires now (or is dropped past its grace) instead of late.
  powerMonitor.on('resume', replanAll);
  powerMonitor.on('unlock-screen', replanAll);
  app.on('before-quit', () => {
    timers.forEach((t) => clearTimeout(t));
    timers.clear();
  });
  logToFile(`Event reminders: ${timers.size} scheduled`);
}
