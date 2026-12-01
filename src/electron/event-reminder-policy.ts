/**
 * When to fire an event reminder — pure, so it can be tested without Electron.
 *
 * A player clicks "Remind me" on a boosted event. The reminder lives in the main
 * process store (so it survives leaving the server list and restarting the launcher)
 * and fires an OS notification {@link REMIND_BEFORE_MS} before the start.
 */

/** Notify this long before the event starts. */
export const REMIND_BEFORE_MS = 30 * 60_000;

/** Still worth a "started N min ago" notification when the launcher opens this late. */
export const LATE_GRACE_MS = 15 * 60_000;

/** Keep a fired reminder this long after the start, so the button still reads "Reminded". */
export const KEEP_AFTER_START_MS = 6 * 3_600_000;

/** setTimeout overflows above 2^31-1 ms (~24.8 days): longer waits are re-planned on wake. */
export const MAX_TIMER_MS = 2 ** 31 - 1;

export interface EventReminder {
  eventId: string;
  title: string;
  serverName?: string;
  /** Backend server id, so a click on the notification can open that row. */
  serverId?: number;
  /** ISO instant of the event start. */
  startAt: string;
  /** Set once the notification has been shown (or deliberately skipped, see planOnSet). */
  notified?: boolean;
}

export type ReminderPlan =
  | { kind: 'notify-now' }
  | { kind: 'schedule'; inMs: number }
  | { kind: 'keep' }
  | { kind: 'drop' };

export function planReminder(reminder: EventReminder, nowMs: number): ReminderPlan {
  const start = Date.parse(reminder.startAt);
  if (Number.isNaN(start)) return { kind: 'drop' };

  if (reminder.notified) {
    return nowMs > start + KEEP_AFTER_START_MS ? { kind: 'drop' } : { kind: 'keep' };
  }
  if (nowMs > start + LATE_GRACE_MS) return { kind: 'drop' };

  const notifyAt = start - REMIND_BEFORE_MS;
  if (nowMs >= notifyAt) return { kind: 'notify-now' };
  return { kind: 'schedule', inMs: Math.min(notifyAt - nowMs, MAX_TIMER_MS) };
}

/**
 * Plan for a reminder the player has just set. Same rules as {@link planReminder},
 * except that an event already inside the 30-minute window does not get an OS
 * notification on top of the click: the renderer's toast already says "starts in
 * N min", and a system alert for something the player did one second ago is noise.
 */
export function planOnSet(reminder: EventReminder, nowMs: number): ReminderPlan | { kind: 'mark-notified' } {
  const plan = planReminder(reminder, nowMs);
  return plan.kind === 'notify-now' ? { kind: 'mark-notified' } : plan;
}

/** The Events category lists events live now or starting within this window. */
export const EVENTS_WINDOW_MS = 7 * 24 * 3_600_000;

/** A fresh event, as the renderer read it from the Events category. */
export interface FreshEvent {
  eventId: string;
  title: string;
  startAt: string;
  serverName?: string;
  serverId?: number;
}

export interface ReconcileResult {
  /** The reminder set after reconciliation. */
  reminders: Record<string, EventReminder>;
  /** Ids whose title, start or server changed: they must be re-planned. */
  updated: string[];
  /** Ids removed because the event is gone. */
  dropped: string[];
}

/**
 * Bring stored reminders in line with fresh event data.
 *
 * - A reminder whose event is in {@code fresh} takes its title, start and server from it.
 *   If the start moved later past the point where the notification already fired, the
 *   reminder is re-armed so the player hears about the new time.
 * - A reminder whose event is NOT in {@code fresh} is dropped only when the list is
 *   {@code complete} (every page, no filter) and the event should have been in it: it has
 *   not started yet and starts inside the Events window. Anything else (a filtered or
 *   partial list, an event further out than the window, one already started) is kept, as
 *   absence then proves nothing.
 */
export function reconcileReminders(
  stored: Record<string, EventReminder>,
  fresh: readonly FreshEvent[],
  complete: boolean,
  nowMs: number
): ReconcileResult {
  const byId = new Map(fresh.map((e) => [e.eventId, e]));
  const reminders: Record<string, EventReminder> = {};
  const updated: string[] = [];
  const dropped: string[] = [];

  for (const [id, reminder] of Object.entries(stored)) {
    const event = byId.get(id);
    if (event) {
      const newStart = Date.parse(event.startAt);
      if (Number.isNaN(newStart)) {
        reminders[id] = reminder;
        continue;
      }
      const startAt = new Date(newStart).toISOString();
      const next: EventReminder = {
        ...reminder,
        title: event.title,
        startAt,
        serverName: event.serverName ?? reminder.serverName,
        serverId: event.serverId ?? reminder.serverId
      };
      const moved = startAt !== new Date(Date.parse(reminder.startAt)).toISOString();
      if (moved && reminder.notified && nowMs < newStart - REMIND_BEFORE_MS) {
        next.notified = false;
      }
      reminders[id] = next;
      if (moved || next.title !== reminder.title || next.serverName !== reminder.serverName
          || next.serverId !== reminder.serverId || next.notified !== reminder.notified) {
        updated.push(id);
      }
      continue;
    }

    const start = Date.parse(reminder.startAt);
    const shouldBeListed = !Number.isNaN(start) && nowMs < start && start - nowMs <= EVENTS_WINDOW_MS;
    if (complete && shouldBeListed) {
      dropped.push(id);
    } else {
      reminders[id] = reminder;
    }
  }
  return { reminders, updated, dropped };
}

/** What a click on a reminder's notification asks the renderer to open. */
export interface ReminderOpenRequest {
  eventId: string;
  serverId?: number;
}

export function openRequestFor(reminder: EventReminder): ReminderOpenRequest {
  return reminder.serverId !== undefined
    ? { eventId: reminder.eventId, serverId: reminder.serverId }
    : { eventId: reminder.eventId };
}

/** Notification text for a reminder fired at {@code nowMs}. */
export function reminderText(reminder: EventReminder, nowMs: number): { title: string; body: string } {
  const start = Date.parse(reminder.startAt);
  const minutes = Math.round((start - nowMs) / 60_000);
  const where = reminder.serverName ? ` on ${reminder.serverName}` : '';
  let when: string;
  if (minutes > 1) when = `starts in ${minutes} min`;
  else if (minutes >= -1) when = 'is starting now';
  else when = `started ${-minutes} min ago`;
  return { title: 'Event reminder', body: `${reminder.title}${where} ${when}.` };
}
