/**
 * settingsDraft — the single Settings draft and its save contract.
 *
 * No auto-save: a group is dirty only after a real edit, `saveAll` advances
 * the baseline only on success, and a host refusal (autostart) must restore
 * the server-accepted value instead of leaving a switch that lies.
 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

const apiMock = vi.hoisted(() => ({
  updateGeneralSettings: vi.fn(),
  setLanguage: vi.fn(),
  updateEmailSettings: vi.fn(),
  updateNotificationSettings: vi.fn(),
  updateUpdateSettings: vi.fn(),
  updateAppearanceSettings: vi.fn(),
  setAutostart: vi.fn(),
  chatSetModel: vi.fn(),
  setTlsSettings: vi.fn(),
  updateAntivirusSettings: vi.fn(),
  updateRansomwareSettings: vi.fn(),
  updateSnmpSettings: vi.fn(),
}));
const translate = vi.hoisted(() => vi.fn((key: string) => key));
const languageStore = vi.hoisted(() => ({ setLanguage: vi.fn() }));

vi.mock('$lib/services/api', () => ({ api: apiMock }));
vi.mock('$lib/stores/i18n', () => ({ translate, languageStore }));
vi.mock('$lib/stores/monitorStore', async () => {
  const { writable } = await import('svelte/store');
  const store = writable({ refreshMs: 5000, resourceMonitorVisible: false });
  return { monitorStore: Object.assign(store, { setRefreshMs: vi.fn() }) };
});
vi.mock('$lib/stores/widgetCatalog', () => ({
  WIDGET_DEFS: [{ visibleKey: 'resourceMonitorVisible', setVisible: vi.fn() }],
}));
vi.mock('$lib/stores/weatherLocation', () => ({ weatherLocationStore: { set: vi.fn() } }));
vi.mock(
  '$lib/stores/weatherDisplayPrefs',
  () => ({ weatherDisplayPrefsStore: { setFields: vi.fn() } }),
);

async function load() {
  vi.resetModules();
  for (const fn of Object.values(apiMock)) fn.mockReset();
  translate.mockClear();
  languageStore.setLanguage.mockReset();
  const mod = await import('$lib/stores/settingsDraft.svelte');
  return mod;
}

const APPEARANCE = { wallpaper: '', accent_color: '#2E72C9' };

describe('settingsDraft', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('starts clean and becomes dirty only after an edit to a seeded group', async () => {
    const { draft, registerGroup, getDirtyCount, getSaveStatus } = await load();

    registerGroup('appearance', APPEARANCE);
    expect(getDirtyCount()).toBe(0);
    expect(getSaveStatus()).toBe('saved');

    draft.appearance.accent_color = '#1E62AE';
    expect(getDirtyCount()).toBe(1);
    expect(getSaveStatus()).toBe('idle');
  });

  it('saves a dirty group, advances the baseline and reports success', async () => {
    const { draft, registerGroup, getDirtyCount, getSaveStatus, saveAll } = await load();
    registerGroup('appearance', APPEARANCE);
    draft.appearance.accent_color = '#1E62AE';
    apiMock.updateAppearanceSettings.mockResolvedValue({ success: true });

    expect(await saveAll()).toBe(0);
    expect(apiMock.updateAppearanceSettings).toHaveBeenCalledWith({
      wallpaper: '',
      accent_color: '#1E62AE',
    });
    expect(getDirtyCount()).toBe(0);
    expect(getSaveStatus()).toBe('saved');
  });

  it('keeps the group dirty and parks the status on error when the save fails', async () => {
    const { draft, registerGroup, getDirtyCount, getSaveStatus, saveAll } = await load();
    registerGroup('appearance', APPEARANCE);
    draft.appearance.wallpaper = '/wallpapers/hv-01.webp';
    apiMock.updateAppearanceSettings.mockResolvedValue({ success: false, error: 'refused' });

    expect(await saveAll()).toBe(1);
    expect(getDirtyCount()).toBe(1);
    expect(getSaveStatus()).toBe('error');
  });

  it('invalidateGroups forces the next mount to refetch and clears the dirty state', async () => {
    const { draft, registerGroup, invalidateGroups, getDirtyCount } = await load();
    registerGroup('appearance', APPEARANCE);
    draft.appearance.accent_color = '#000000';
    expect(getDirtyCount()).toBe(1);

    invalidateGroups('appearance');
    expect(getDirtyCount()).toBe(0);
  });

  it('runs the onGroupSaved callback only after a successful save', async () => {
    const { draft, registerGroup, onGroupSaved, saveAll } = await load();
    const saved = vi.fn();
    registerGroup('appearance', APPEARANCE);
    onGroupSaved('appearance', saved);
    draft.appearance.accent_color = '#1E62AE';

    apiMock.updateAppearanceSettings.mockResolvedValue({ success: false });
    expect(await saveAll()).toBe(1);
    expect(saved).not.toHaveBeenCalled();

    apiMock.updateAppearanceSettings.mockResolvedValue({ success: true });
    expect(await saveAll()).toBe(0);
    expect(apiMock.updateAppearanceSettings).toHaveBeenCalledTimes(2);
    expect(saved).toHaveBeenCalledOnce();
  });

  it('restores the accepted autostart value when the host refuses the flip', async () => {
    const { draft, seedAutostart, saveAll, notices } = await load();
    seedAutostart(false);
    draft.autostart.enabled = true;
    apiMock.setAutostart.mockResolvedValue({ success: false, message: 'polkit refused' });

    expect(await saveAll()).toBe(1);
    expect(draft.autostart.enabled).toBe(false);
    expect(notices.autostart).toBe('polkit refused');
  });

  it('applies the general notices and persists a changed language', async () => {
    const { draft, registerGroup, setSavedLanguage, saveAll, notices } = await load();
    setSavedLanguage('en');
    registerGroup('general', {
      server_name: 'HomeVault',
      timezone: 'UTC',
      language: 'en',
      mdns_enabled: true,
      terminal_enabled: true,
    });
    draft.general.language = 'fr';
    draft.general.server_name = 'Vault';
    apiMock.updateGeneralSettings.mockResolvedValue({
      success: true,
      data: { restart_required: true, hostname_notice: 'restart', timezone_notice: 'tz' },
    });
    apiMock.setLanguage.mockResolvedValue({ success: true });

    expect(await saveAll()).toBe(0);
    expect(notices.hostname).toBe('restart');
    expect(notices.timezone).toBe('tz');
    expect(languageStore.setLanguage).toHaveBeenCalledWith('fr');
    expect(notices.language).toBeNull();
  });

  it('reports a language refusal without failing the already-saved general group', async () => {
    const { draft, registerGroup, setSavedLanguage, saveAll, notices } = await load();
    setSavedLanguage('en');
    registerGroup('general', {
      server_name: 'HomeVault',
      timezone: 'UTC',
      language: 'en',
      mdns_enabled: true,
      terminal_enabled: true,
    });
    draft.general.language = 'de';
    apiMock.updateGeneralSettings.mockResolvedValue({ success: true, data: {} });
    apiMock.setLanguage.mockResolvedValue({ success: false, error: 'no locale' });

    expect(await saveAll()).toBe(0);
    expect(notices.language).toBe('no locale');
  });

  it('sends a typed SMS token as token_sealed and leaves a blank one out of the secret', async () => {
    const { draft, registerGroup, saveAll } = await load();
    registerGroup('notifications', { ...draft.notifications });
    draft.notifications.sms.token = 'secret-token';
    apiMock.updateNotificationSettings.mockResolvedValue({ success: true });

    await saveAll();
    const body = apiMock.updateNotificationSettings.mock.calls[0][0];
    expect(body.sms.token_sealed).toBe('secret-token');
  });

  it('keeps the loaded SMS headers instead of sending an empty list', async () => {
    const { draft, registerGroup, saveAll } = await load();
    registerGroup('notifications', { ...draft.notifications });
    draft.notifications.sms.extra_headers = [['X-Api-Key', 'abc']];
    draft.notifications.webhook_url = 'https://example.com/h';
    apiMock.updateNotificationSettings.mockResolvedValue({ success: true });

    await saveAll();
    const body = apiMock.updateNotificationSettings.mock.calls[0][0];
    expect(body.sms.extra_headers).toEqual([['X-Api-Key', 'abc']]);
  });

  it('keeps the server sentence of a refused group so the screen can show it', async () => {
    // Before 2026-11 the failure was counted and the message thrown away, so
    // the Save button said "Not saved" and nothing anywhere said why.
    const { draft, registerGroup, saveAll, getSaveFailure } = await load();
    registerGroup('notifications', { ...draft.notifications });
    draft.notifications.webhook_url = 'not a url';
    apiMock.updateNotificationSettings.mockResolvedValue({
      success: false,
      message: "L'URL du webhook ne doit pas contenir d'espace",
    });

    expect(await saveAll()).toBe(1);
    expect(getSaveFailure()).toEqual({
      group: 'notifications',
      message: "L'URL du webhook ne doit pas contenir d'espace",
    });
  });

  it('applies the TLS save result for the restart banner', async () => {
    const { draft, registerGroup, saveAll, tls } = await load();
    registerGroup('tls', { ...draft.tls });
    draft.tls.enabled = true;
    apiMock.setTlsSettings.mockResolvedValue({
      success: true,
      data: { requires_restart: true, settings: { cert_info: { subject: 'homevault' } } },
    });

    await saveAll();
    expect(tls.saveResult?.requires_restart).toBe(true);
    expect(tls.saveResult?.cert_info).toEqual({ subject: 'homevault' });
  });

  it('syncs the widgets draft until the user edits it, then never overwrites', async () => {
    const { draft, syncWidgetsFromMonitor } = await load();
    syncWidgetsFromMonitor({ refreshMs: 9000, resourceMonitorVisible: true } as never);

    expect(draft.widgets.refreshMs).toBe(9000);
    expect(draft.widgets.visible.resourceMonitorVisible).toBe(true);

    draft.widgets.refreshMs = 2000;
    syncWidgetsFromMonitor({ refreshMs: 30000, resourceMonitorVisible: false } as never);
    expect(draft.widgets.refreshMs).toBe(2000);
    expect(draft.widgets.visible.resourceMonitorVisible).toBe(true);
  });

  it('syncs the weather draft until the user edits it', async () => {
    const { draft, syncWeatherFromStores } = await load();
    syncWeatherFromStores({ name: 'Paris', lat: 48.85, lon: 2.35 }, ['feels_like']);

    expect(draft.weather.location?.name).toBe('Paris');
    expect(draft.weather.displayFields).toEqual(['feels_like']);

    draft.weather.displayFields = ['wind_gusts'];
    syncWeatherFromStores({ name: 'Lyon', lat: 45.76, lon: 4.83 }, ['precipitation']);
    expect(draft.weather.location?.name).toBe('Paris');
    expect(draft.weather.displayFields).toEqual(['wind_gusts']);
  });
});
