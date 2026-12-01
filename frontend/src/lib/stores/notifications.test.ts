/**
 * notifications — the bell panel's state machine.
 *
 * Server pages, live SSE rows and client-local entries share one list and one
 * unread counter. The tests pin the id-keyed dedup (a live row must not double
 * after the next poll), the pagination window and the counter clamps.
 */
import { get } from 'svelte/store';
import { beforeEach, describe, expect, it } from 'vitest';

import {
  notificationsStore,
  type ServerNotification,
} from '$lib/stores/notifications';

function row(overrides: Partial<ServerNotification> = {}): ServerNotification {
  return {
    id: 'n1',
    title: 'Backup finished',
    message: 'nightly',
    severity: 'info',
    category: 'backup',
    source: 'system',
    created_at: '2026-11-19T10:00:00Z',
    read_at: null,
    ...overrides,
  };
}

function page(rows: ServerNotification[], total = rows.length, offset = 0) {
  return { notifications: rows, total, limit: 20, offset };
}

describe('notificationsStore', () => {
  beforeEach(() => notificationsStore.clear());

  it('replaces the list from the first server page and derives the counts', () => {
    notificationsStore.setFromServer(
      page(
        [
          row({ id: 'a', read_at: null }),
          row({ id: 'b', read_at: '2026-11-19T10:01:00Z', severity: 'critical' }),
          row({ id: 'c', severity: 'warning' }),
        ],
        7,
        0,
      ),
    );

    const state = get(notificationsStore);
    expect(state.notifications.map((n) => n.id)).toEqual(['a', 'b', 'c']);
    expect(state.notifications[1].type).toBe('error');
    expect(state.notifications[2].type).toBe('warning');
    expect(state.notifications[1].read).toBe(true);
    expect(state.unreadCount).toBe(2);
    expect(state.total).toBe(7);
    expect(state.offset).toBe(0);
    expect(state.hasMore).toBe(true);
    expect(state.loadingOlder).toBe(false);
  });

  it('appends an older page, dedupes by id and moves the window', () => {
    notificationsStore.setFromServer(page([row({ id: 'a' })], 2, 0));
    notificationsStore.appendFromServer(
      page([row({ id: 'a' }), row({ id: 'b', read_at: '2026-11-19T10:01:00Z' })], 2, 1),
    );

    const state = get(notificationsStore);
    expect(state.notifications.map((n) => n.id)).toEqual(['a', 'b']);
    expect(state.unreadCount).toBe(1);
    expect(state.offset).toBe(1);
    expect(state.hasMore).toBe(false);
  });

  it('adds a client-local row at the top with a fresh id and timestamp', () => {
    notificationsStore.add({ title: 'Saved', message: 'ok', type: 'success' });

    const state = get(notificationsStore);
    expect(state.notifications).toHaveLength(1);
    expect(state.notifications[0]).toMatchObject({
      title: 'Saved',
      message: 'ok',
      type: 'success',
      read: false,
    });
    expect(state.notifications[0].id).toBeTruthy();
    expect(state.notifications[0].timestamp).toBeInstanceOf(Date);
    expect(state.unreadCount).toBe(1);
  });

  it('inserts a live server row by its real id and ignores a duplicate', () => {
    notificationsStore.upsertFromServer(row({ id: 'live', read_at: null }));
    notificationsStore.upsertFromServer(row({ id: 'live', read_at: null }));

    expect(get(notificationsStore).notifications).toHaveLength(1);
    expect(get(notificationsStore).unreadCount).toBe(1);

    notificationsStore.upsertFromServer(row({ id: 'read', read_at: '2026-11-19T10:01:00Z' }));
    expect(get(notificationsStore).unreadCount).toBe(1);
    expect(get(notificationsStore).notifications[0].id).toBe('read');
  });

  it('marks one or all as read and never underflows the counter', () => {
    notificationsStore.setFromServer(page([row({ id: 'a' }), row({ id: 'b' })]));

    notificationsStore.markAsRead('a');
    expect(get(notificationsStore).unreadCount).toBe(1);

    notificationsStore.markAsRead('missing');
    expect(get(notificationsStore).unreadCount).toBe(0);

    notificationsStore.markAllAsRead();
    expect(get(notificationsStore).unreadCount).toBe(0);
    expect(get(notificationsStore).notifications.every((n) => n.read)).toBe(true);
  });

  it('removes a row and adjusts unread only for an unread one', () => {
    notificationsStore.setFromServer(
      page([row({ id: 'a' }), row({ id: 'b', read_at: '2026-11-19T10:01:00Z' })]),
    );

    notificationsStore.remove('b');
    expect(get(notificationsStore).unreadCount).toBe(1);

    notificationsStore.remove('a');
    expect(get(notificationsStore).notifications).toHaveLength(0);
    expect(get(notificationsStore).unreadCount).toBe(0);

    notificationsStore.remove('ghost');
    expect(get(notificationsStore).unreadCount).toBe(0);
  });

  it('clears everything and toggles the loading flag', () => {
    notificationsStore.setFromServer(page([row({ id: 'a' })], 5, 0));
    notificationsStore.setLoadingOlder(true);
    expect(get(notificationsStore).loadingOlder).toBe(true);

    notificationsStore.clear();
    expect(get(notificationsStore)).toMatchObject({
      notifications: [],
      unreadCount: 0,
      total: 0,
      offset: 0,
      hasMore: false,
      loadingOlder: false,
    });
  });

  it('caps client-local accumulation at 500 rows', () => {
    for (let i = 0; i < 505; i++) {
      notificationsStore.add({ title: `t${i}`, message: '', type: 'info' });
    }
    expect(get(notificationsStore).notifications).toHaveLength(500);
  });

  it('maps every severity to a display type', () => {
    notificationsStore.setFromServer(
      page([
        row({ id: 'critical', severity: 'critical' }),
        row({ id: 'error', severity: 'error' }),
        row({ id: 'warning', severity: 'warning' }),
        row({ id: 'info', severity: 'info' }),
        row({ id: 'other', severity: 'whatever' }),
      ]),
    );

    expect(get(notificationsStore).notifications.map((n) => n.type)).toEqual([
      'error',
      'error',
      'warning',
      'info',
      'info',
    ]);
  });
});
