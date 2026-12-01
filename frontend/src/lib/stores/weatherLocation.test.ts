/**
 * weatherLocation — the chosen city, mirrored per account.
 *
 * The store keeps the local choice, pulls the server copy on login, and pushes
 * a local choice with a 500 ms debounce when the account has none. A server
 * failure is non-fatal: the local value must survive.
 */
import { get } from 'svelte/store';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const apiMock = vi.hoisted(() => ({
  getWeatherLocation: vi.fn(),
  setWeatherLocation: vi.fn(),
}));
const authMock = vi.hoisted(() => ({ store: undefined as any }));

vi.mock('$lib/services/api', () => ({ api: apiMock }));
vi.mock('$lib/stores/auth', async () => {
  const { writable } = await import('svelte/store');
  const store = writable({ user: null });
  authMock.store = store;
  return { authStore: store };
});

async function load(user: string | null = 'alice') {
  vi.resetModules();
  const { weatherLocationStore } = await import('$lib/stores/weatherLocation');
  const { authStore } = await import('$lib/stores/auth');
  authStore.set({ user: user ? { username: user } : null } as never);
  await vi.advanceTimersByTimeAsync(0);
  return { weatherLocationStore, authStore };
}

const PARIS = { name: 'Paris', lat: 48.85, lon: 2.35 };

describe('weatherLocationStore', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllTimers();
    vi.setSystemTime(0);
    localStorage.clear();
    apiMock.getWeatherLocation.mockReset();
    apiMock.setWeatherLocation.mockReset();
    apiMock.getWeatherLocation.mockResolvedValue({ success: false });
    apiMock.setWeatherLocation.mockResolvedValue({ success: true });
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('hydrates from localStorage', async () => {
    localStorage.setItem('hv-weather-location', JSON.stringify(PARIS));
    const { weatherLocationStore } = await load('alice');
    expect(get(weatherLocationStore)).toEqual(PARIS);
  });

  it('persists a choice and pushes it after the 500 ms debounce', async () => {
    const { weatherLocationStore } = await load('alice');
    weatherLocationStore.set(PARIS);

    expect(get(weatherLocationStore)).toEqual(PARIS);
    expect(JSON.parse(localStorage.getItem('hv-weather-location') ?? 'null')).toEqual(PARIS);

    await vi.advanceTimersByTimeAsync(499);
    expect(apiMock.setWeatherLocation).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(apiMock.setWeatherLocation).toHaveBeenCalledWith(JSON.stringify(PARIS));
  });

  it('coalesces rapid choices into one push', async () => {
    const { weatherLocationStore } = await load('alice');
    weatherLocationStore.set(PARIS);
    weatherLocationStore.set({ name: 'Lyon', lat: 45.76, lon: 4.83 });

    await vi.advanceTimersByTimeAsync(500);
    expect(apiMock.setWeatherLocation).toHaveBeenCalledTimes(1);
    expect(apiMock.setWeatherLocation).toHaveBeenCalledWith(
      JSON.stringify({ name: 'Lyon', lat: 45.76, lon: 4.83 }),
    );
  });

  it('clears the choice and pushes null', async () => {
    localStorage.setItem('hv-weather-location', JSON.stringify(PARIS));
    const { weatherLocationStore } = await load('alice');
    weatherLocationStore.set(null);

    expect(get(weatherLocationStore)).toBeNull();
    expect(localStorage.getItem('hv-weather-location')).toBeNull();
    await vi.advanceTimersByTimeAsync(500);
    expect(apiMock.setWeatherLocation).toHaveBeenCalledWith('null');
  });

  it('adopts a server copy without echoing it back', async () => {
    apiMock.getWeatherLocation.mockResolvedValue({
      success: true,
      data: { location_json: JSON.stringify(PARIS) },
    });

    const { weatherLocationStore } = await load('alice');
    await vi.advanceTimersByTimeAsync(0);

    expect(get(weatherLocationStore)).toEqual(PARIS);
    expect(JSON.parse(localStorage.getItem('hv-weather-location') ?? 'null')).toEqual(PARIS);
    await vi.advanceTimersByTimeAsync(500);
    expect(apiMock.setWeatherLocation).not.toHaveBeenCalled();
  });

  it('pushes the local choice when the account has no server copy', async () => {
    localStorage.setItem('hv-weather-location', JSON.stringify(PARIS));
    apiMock.getWeatherLocation.mockResolvedValue({ success: true, data: {} });
    const { weatherLocationStore } = await load('alice');
    await vi.advanceTimersByTimeAsync(0);

    expect(get(weatherLocationStore)).toEqual(PARIS);
    await vi.advanceTimersByTimeAsync(500);
    expect(apiMock.setWeatherLocation).toHaveBeenCalledWith(JSON.stringify(PARIS));
  });

  it('keeps the local choice when the server read fails', async () => {
    localStorage.setItem('hv-weather-location', JSON.stringify(PARIS));
    apiMock.getWeatherLocation.mockRejectedValue(new Error('offline'));

    const { weatherLocationStore } = await load('alice');
    await vi.advanceTimersByTimeAsync(500);

    expect(get(weatherLocationStore)).toEqual(PARIS);
    expect(apiMock.setWeatherLocation).not.toHaveBeenCalled();
  });
});
