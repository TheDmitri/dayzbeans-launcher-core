import {
  EventReminder,
  KEEP_AFTER_START_MS,
  LATE_GRACE_MS,
  EVENTS_WINDOW_MS,
  MAX_TIMER_MS,
  REMIND_BEFORE_MS,
  openRequestFor,
  planOnSet,
  planReminder,
  reconcileReminders,
  reminderText
} from './event-reminder-policy';

describe('event reminder policy', () => {
  const start = Date.parse('2026-10-31T20:00:00Z');
  const reminder: EventReminder = { eventId: 'e1', title: 'Night raid', serverName: 'Beans PvE', startAt: '2026-10-31T20:00:00Z' };

  it('schedules for 30 minutes before the start', () => {
    const now = start - 2 * 3_600_000;
    expect(planReminder(reminder, now)).toEqual({ kind: 'schedule', inMs: 2 * 3_600_000 - REMIND_BEFORE_MS });
  });

  it('caps long waits so setTimeout cannot overflow (re-planned when it wakes)', () => {
    const now = start - 60 * 24 * 3_600_000;
    expect(planReminder(reminder, now)).toEqual({ kind: 'schedule', inMs: MAX_TIMER_MS });
  });

  it('notifies at once inside the 30 minutes, and shortly after a missed start', () => {
    expect(planReminder(reminder, start - 10 * 60_000).kind).toBe('notify-now');
    expect(planReminder(reminder, start + LATE_GRACE_MS - 1).kind).toBe('notify-now');
  });

  it('drops a reminder the launcher was closed through', () => {
    expect(planReminder(reminder, start + LATE_GRACE_MS + 1).kind).toBe('drop');
  });

  it('keeps a fired reminder for a while, then drops it', () => {
    const fired = { ...reminder, notified: true };
    expect(planReminder(fired, start + 60_000).kind).toBe('keep');
    expect(planReminder(fired, start + KEEP_AFTER_START_MS + 1).kind).toBe('drop');
  });

  it('drops garbage dates', () => {
    expect(planReminder({ ...reminder, startAt: 'soon' }, start).kind).toBe('drop');
  });

  it('words the notification from the time left', () => {
    expect(reminderText(reminder, start - REMIND_BEFORE_MS).body).toBe('Night raid on Beans PvE starts in 30 min.');
    expect(reminderText(reminder, start).body).toBe('Night raid on Beans PvE is starting now.');
    expect(reminderText(reminder, start + 10 * 60_000).body).toBe('Night raid on Beans PvE started 10 min ago.');
  });

  describe('planOnSet (a reminder the player just clicked)', () => {
    it('skips the OS notification inside the 30-minute window: the toast covers it', () => {
      expect(planOnSet(reminder, start - 10 * 60_000)).toEqual({ kind: 'mark-notified' });
    });

    it('schedules normally further out', () => {
      expect(planOnSet(reminder, start - 2 * 3_600_000)).toEqual({ kind: 'schedule', inMs: 2 * 3_600_000 - REMIND_BEFORE_MS });
    });
  });

  describe('reconcileReminders', () => {
    const now = start - 2 * 24 * 3_600_000;
    const stored = { e1: reminder };

    it('takes the new title and start from fresh data', () => {
      const moved = '2026-10-31T22:00:00.000Z';
      const result = reconcileReminders(stored, [{ eventId: 'e1', title: 'Night raid II', startAt: moved, serverId: 7 }], true, now);
      expect(result.updated).toEqual(['e1']);
      expect(result.reminders['e1']).toEqual(jasmine.objectContaining({ title: 'Night raid II', startAt: moved, serverId: 7 }));
    });

    it('re-arms a fired reminder when the event moved later', () => {
      const fired = { e1: { ...reminder, notified: true } };
      const later = new Date(start + 3 * 3_600_000).toISOString();
      const result = reconcileReminders(fired, [{ eventId: 'e1', title: reminder.title, startAt: later }], true, start - 20 * 60_000);
      expect(result.reminders['e1'].notified).toBe(false);
    });

    it('reports nothing when nothing changed', () => {
      const result = reconcileReminders(stored, [{ eventId: 'e1', title: reminder.title, startAt: reminder.startAt, serverName: 'Beans PvE' }], true, now);
      expect(result.updated).toEqual([]);
      expect(result.dropped).toEqual([]);
    });

    it('drops a missing event only from a complete list that should have contained it', () => {
      expect(reconcileReminders(stored, [], true, now).dropped).toEqual(['e1']);
      // filtered or partial list: absence proves nothing
      expect(reconcileReminders(stored, [], false, now).reminders['e1']).toBeDefined();
      // further out than the Events window
      expect(reconcileReminders(stored, [], true, start - EVENTS_WINDOW_MS - 60_000).dropped).toEqual([]);
      // already started (may have ended and left the list)
      expect(reconcileReminders(stored, [], true, start + 60_000).dropped).toEqual([]);
    });
  });

  it('routes a notification click to the event and its server', () => {
    expect(openRequestFor({ ...reminder, serverId: 42 })).toEqual({ eventId: 'e1', serverId: 42 });
    expect(openRequestFor(reminder)).toEqual({ eventId: 'e1' });
  });
});
