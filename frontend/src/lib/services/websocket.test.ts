/**
 * websocket — the live SSE client.
 *
 * A browser EventSource cannot send the session header, so the service first
 * exchanges the session for a one-shot ticket, then opens the stream with it.
 * The tests pin the ticket exchange, the push-to-store path, the exponential
 * backoff (2 s → 30 s, 10 attempts) and the listener lifecycle.
 */
import { get } from 'svelte/store';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const apiMock = vi.hoisted(() => ({ getNotificationsEventsTicket: vi.fn() }));
vi.mock('$lib/services/api', () => ({ api: apiMock }));

class FakeEventSource {
  static instances: FakeEventSource[] = [];
  static throwOnConstruct = false;

  url: string;
  onopen: (() => void) | null = null;
  onmessage: ((event: unknown) => void) | null = null;
  onerror: ((event: unknown) => void) | null = null;
  closed = false;
  private listeners = new Map<string, ((event: unknown) => void)[]>();

  constructor(url: string) {
    if (FakeEventSource.throwOnConstruct) {
      FakeEventSource.throwOnConstruct = false;
      throw new Error('invalid url');
    }
    this.url = url;
    FakeEventSource.instances.push(this);
  }

  addEventListener(type: string, callback: (event: unknown) => void) {
    const list = this.listeners.get(type) ?? [];
    list.push(callback);
    this.listeners.set(type, list);
  }

  close() {
    this.closed = true;
  }

  emit(type: string, event: unknown) {
    for (const callback of this.listeners.get(type) ?? []) callback(event);
  }
}

type Module = typeof import('$lib/services/websocket');

async function load(): Promise<{
  websocket: Module['websocket'];
  wsStore: Module['wsStore'];
  notificationsStore: typeof import('$lib/stores/notifications')['notificationsStore'];
}> {
  vi.resetModules();
  FakeEventSource.instances = [];
  FakeEventSource.throwOnConstruct = false;
  apiMock.getNotificationsEventsTicket.mockReset();
  apiMock.getNotificationsEventsTicket.mockResolvedValue({
    success: true,
    data: { ticket: 'T 1' },
  });
  const module = await import('$lib/services/websocket');
  const notifications = await import('$lib/stores/notifications');
  notifications.notificationsStore.clear();
  return {
    websocket: module.websocket,
    wsStore: module.wsStore,
    notificationsStore: notifications.notificationsStore,
  };
}

describe('LiveService', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllTimers();
    vi.stubGlobal('EventSource', FakeEventSource);
  });

  it('exchanges the session for a ticket and opens the stream with it', async () => {
    const { websocket, wsStore } = await load();

    await websocket.connect();

    expect(apiMock.getNotificationsEventsTicket).toHaveBeenCalledOnce();
    expect(FakeEventSource.instances).toHaveLength(1);
    expect(FakeEventSource.instances[0].url).toBe('/api/events?ticket=T%201');
    expect(get(wsStore).connected).toBe(false);

    FakeEventSource.instances[0].onopen?.();
    expect(get(wsStore)).toMatchObject({ connected: true, reconnecting: false, error: null });
    websocket.disconnect();
  });

  it('reports a ticket failure and retries', async () => {
    const { websocket, wsStore } = await load();
    apiMock.getNotificationsEventsTicket.mockResolvedValueOnce({ success: false });

    await websocket.connect();
    expect(get(wsStore).error).toBe('Failed to obtain events ticket');
    expect(FakeEventSource.instances).toHaveLength(0);

    await vi.advanceTimersByTimeAsync(2000);
    expect(apiMock.getNotificationsEventsTicket).toHaveBeenCalledTimes(2);
    websocket.disconnect();
  });

  it('reports an EventSource creation failure and retries', async () => {
    const { websocket, wsStore } = await load();
    FakeEventSource.throwOnConstruct = true;

    await websocket.connect();
    expect(get(wsStore).error).toBe('Failed to create connection');

    await vi.advanceTimersByTimeAsync(2000);
    expect(FakeEventSource.instances).toHaveLength(1);
    websocket.disconnect();
  });

  it('parses a live notification into the store and the typed listeners', async () => {
    const { websocket, wsStore, notificationsStore } = await load();
    const listener = vi.fn();
    websocket.on('notification', listener);

    await websocket.connect();
    const source = FakeEventSource.instances[0];
    source.emit('notification', {
      data: JSON.stringify({
        id: 'n1',
        title: 'Backup done',
        message: 'ok',
        severity: 'info',
        category: 'backup',
        source: 'system',
        created_at: '2026-11-19T10:00:00Z',
        read_at: null,
      }),
    });

    expect(listener).toHaveBeenCalledOnce();
    expect(get(wsStore).lastMessage?.id).toBe('n1');
    expect(get(notificationsStore).notifications.map((row) => row.id)).toContain('n1');

    source.emit('notification', { data: '{not-json' });
    expect(listener).toHaveBeenCalledOnce();
    websocket.disconnect();
  });

  it('removes a listener with off()', async () => {
    const { websocket } = await load();
    const listener = vi.fn();
    websocket.on('notification', listener);
    websocket.off('notification', listener);

    await websocket.connect();
    FakeEventSource.instances[0].emit('notification', {
      data: JSON.stringify({ id: 'x' }),
    });

    expect(listener).not.toHaveBeenCalled();
    websocket.disconnect();
  });

  it('keeps notifying other listeners when one throws', async () => {
    const { websocket } = await load();
    const good = vi.fn();
    websocket.on('notification', () => {
      throw new Error('listener bug');
    });
    websocket.on('notification', good);

    await websocket.connect();
    FakeEventSource.instances[0].emit('notification', {
      data: JSON.stringify({ id: 'x' }),
    });

    expect(good).toHaveBeenCalledOnce();
    websocket.disconnect();
  });

  it('closes the source and reconnects with exponential backoff', async () => {
    const { websocket, wsStore } = await load();
    await websocket.connect();
    const first = FakeEventSource.instances[0];
    first.onopen?.();

    first.onerror?.(new Event('error'));
    expect(first.closed).toBe(true);
    expect(get(wsStore).connected).toBe(false);
    expect(get(wsStore).reconnecting).toBe(true);

    // First retry waits 2 s.
    await vi.advanceTimersByTimeAsync(1999);
    expect(FakeEventSource.instances).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(FakeEventSource.instances).toHaveLength(2);

    // Second retry waits 3 s (1.5 × 2 s).
    FakeEventSource.instances[1].onerror?.(new Event('error'));
    await vi.advanceTimersByTimeAsync(2999);
    expect(FakeEventSource.instances).toHaveLength(2);
    await vi.advanceTimersByTimeAsync(1);
    expect(FakeEventSource.instances).toHaveLength(3);

    websocket.disconnect();
  });

  it('gives up after ten attempts with a stable error', async () => {
    const { websocket, wsStore } = await load();
    await websocket.connect();

    for (let attempt = 0; attempt < 11; attempt++) {
      const source = FakeEventSource.instances.at(-1);
      source?.onerror?.(new Event('error'));
      // Advance to the next attempt (the delay grows, capped at 30 s).
      await vi.advanceTimersByTimeAsync(30_000);
    }

    expect(get(wsStore).error).toBe('Connection lost');
    const count = FakeEventSource.instances.length;
    await vi.advanceTimersByTimeAsync(60_000);
    expect(FakeEventSource.instances).toHaveLength(count);
    websocket.disconnect();
  });

  it('disconnect closes the source and prevents a reconnect', async () => {
    const { websocket, wsStore } = await load();
    await websocket.connect();
    const source = FakeEventSource.instances[0];
    source.onopen?.();

    websocket.disconnect();
    expect(source.closed).toBe(true);
    expect(get(wsStore).connected).toBe(false);

    await vi.advanceTimersByTimeAsync(60_000);
    expect(FakeEventSource.instances).toHaveLength(1);
  });
});
