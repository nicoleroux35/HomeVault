/**
 * api.ts — the request pipeline every screen relies on.
 *
 * The 5 000-line client is mostly endpoint wrappers; what cannot be caught by
 * a component snapshot is the shared behaviour underneath: token hydration,
 * the contract header, the response cache and its invalidation, the 426
 * reload flag, and the `{success,error}` fallback on a network failure.
 */
import { get } from 'svelte/store';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { CONTRACT_VERSION, api } from '$lib/services/api';
import { contractMismatch } from '$lib/stores/contract';

const fetchMock = vi.fn();

function json(body: unknown, status = 200): Response {
  return { status, json: async () => body } as unknown as Response;
}

function ok(data: unknown = {}) {
  fetchMock.mockResolvedValueOnce(json({ success: true, data }));
}

function lastCall() {
  return fetchMock.mock.calls.at(-1) as [string, RequestInit];
}

function lastHeaders(): Record<string, string> {
  return (lastCall()[1].headers ?? {}) as Record<string, string>;
}

beforeEach(() => {
  vi.stubGlobal('fetch', fetchMock);
  fetchMock.mockReset();
  localStorage.clear();
  document.cookie = 'hv_session=; Path=/; Max-Age=0';
  api.clearTokens();
  contractMismatch.set(false);
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('api client — request pipeline', () => {
  it('sends the contract header and the session/CSRF pair once signed in', async () => {
    api.setTokens('session-abc', 'csrf-xyz');
    ok({});

    await api.get('/anything');

    const [url, init] = lastCall();
    expect(url).toBe('/api/anything');
    expect(init.method).toBe('GET');
    expect(lastHeaders()).toMatchObject({
      'Content-Type': 'application/json',
      'X-HomeVault-Contract': String(CONTRACT_VERSION),
      'X-Session-Token': 'session-abc',
      'X-CSRF-Token': 'csrf-xyz',
    });
  });

  it('omits the session header when no token is stored', async () => {
    ok({});
    await api.get('/anything');

    expect(lastHeaders()).not.toHaveProperty('X-Session-Token');
    expect(lastHeaders()['X-HomeVault-Contract']).toBe(String(CONTRACT_VERSION));
  });

  it('honours includeAuth=false (sign-in) while still sending the contract version', async () => {
    api.setTokens('stale-session', 'csrf-xyz');
    ok({});

    await api.login({ username: 'alice', password: 'secret' });

    const [, init] = lastCall();
    expect(init.method).toBe('POST');
    expect(lastHeaders()).not.toHaveProperty('X-Session-Token');
    expect(lastHeaders()['X-HomeVault-Contract']).toBe(String(CONTRACT_VERSION));
    expect(JSON.parse(String(init.body))).toEqual({ username: 'alice', password: 'secret' });
  });

  it('uses the right HTTP method and body for POST, PUT, PATCH and DELETE', async () => {
    ok({});
    await api.post('/post', { a: 1 });
    expect(lastCall()[1]).toMatchObject({ method: 'POST', body: '{"a":1}' });

    ok({});
    await api.put('/put', { b: 2 });
    expect(lastCall()[1]).toMatchObject({ method: 'PUT', body: '{"b":2}' });

    ok({});
    await api.patch('/patch');
    expect(lastCall()[1]).toMatchObject({ method: 'PATCH', body: '{}' });

    ok({});
    await api.delete('/delete');
    expect(lastCall()[1]).toMatchObject({ method: 'DELETE', body: undefined });

    ok({});
    await api.delete('/delete-body', { id: 3 });
    expect(lastCall()[1]).toMatchObject({ method: 'DELETE', body: '{"id":3}' });
  });

  it('returns a success:false envelope on a network failure', async () => {
    fetchMock.mockRejectedValueOnce(new Error('offline'));

    await expect(api.get('/down')).resolves.toEqual({ success: false, error: 'offline' });

    fetchMock.mockRejectedValueOnce('not-an-error');
    await expect(api.get('/down')).resolves.toEqual({ success: false, error: 'Network error' });
  });

  it('exposes the HTTP status on a GET response', async () => {
    fetchMock.mockResolvedValueOnce(json({ success: true, data: [] }, 207));
    const response = await api.get('/partial');
    expect(response.http_status).toBe(207);
  });

  it('flags a 426 as a client/server contract mismatch', async () => {
    fetchMock.mockResolvedValueOnce(
      json({ success: false, message: 'Upgrade required' }, 426),
    );

    await api.get('/changed');
    expect(get(contractMismatch)).toBe(true);
  });

  it('returns the setup status payload and throws when the gate cannot read it', async () => {
    ok({ is_first_run: true, needs_recovery: false, system_language: 'fr' });
    await expect(api.getSetupStatus()).resolves.toMatchObject({ is_first_run: true });

    fetchMock.mockResolvedValueOnce(json({ success: false, error: 'unreachable' }));
    await expect(api.getSetupStatus()).rejects.toThrow('unreachable');
  });

  it('persists tokens and clears them (plus the cookie and cache) on logout', async () => {
    api.setTokens('session-abc', 'csrf-xyz');
    expect(localStorage.getItem('session-token')).toBe('session-abc');
    expect(localStorage.getItem('csrf-token')).toBe('csrf-xyz');

    ok({});
    await api.logout();

    expect(localStorage.getItem('session-token')).toBeNull();
    expect(localStorage.getItem('csrf-token')).toBeNull();
    expect(document.cookie).not.toContain('hv_session=session');
  });

  it('hydrates the tokens from localStorage in a fresh client', async () => {
    localStorage.setItem('session-token', 'hydrated-session');
    localStorage.setItem('csrf-token', 'hydrated-csrf');
    vi.resetModules();

    const { api: fresh } = await import('$lib/services/api');
    ok({});
    await fresh.get('/hydrated');

    expect(lastHeaders()).toMatchObject({
      'X-Session-Token': 'hydrated-session',
      'X-CSRF-Token': 'hydrated-csrf',
    });
    fresh.clearTokens();
  });
});

describe('api client — response cache', () => {
  it('serves a repeated GET from the cache and refetches with cache:false', async () => {
    ok({ value: 1 });
    await api.get('/cached');
    await api.get('/cached');
    expect(fetchMock).toHaveBeenCalledTimes(1);

    ok({ value: 2 });
    await api.get('/cached', { cache: false });
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(lastCall()[0]).toBe('/api/cached');
  });

  it('never caches a ttl:0 read', async () => {
    ok({});
    await api.get('/live', { ttl: 0 });
    await api.get('/live', { ttl: 0 });
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it('expires an entry at its TTL boundary', async () => {
    const now = vi.spyOn(Date, 'now').mockReturnValue(1_000);
    ok({});
    await api.get('/ttl', { ttl: 1_000 });

    now.mockReturnValue(1_500);
    await api.get('/ttl', { ttl: 1_000 });
    expect(fetchMock).toHaveBeenCalledTimes(1);

    now.mockReturnValue(2_000);
    await api.get('/ttl', { ttl: 1_000 });
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it('does not cache a failed response', async () => {
    fetchMock.mockResolvedValueOnce(json({ success: false, error: 'nope' }));
    await api.get('/failing');
    ok({});
    await api.get('/failing');
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it('clears every entry and can invalidate by pattern', async () => {
    ok({});
    await api.get('/a/1');
    ok({});
    await api.get('/b/1');

    api.invalidateCache('/a');
    ok({});
    await api.get('/a/1');
    await api.get('/b/1');
    expect(fetchMock).toHaveBeenCalledTimes(3);

    api.clearCache();
    ok({});
    await api.get('/b/1');
    expect(fetchMock).toHaveBeenCalledTimes(4);
  });

  it('evicts the aggregate and sibling settings reads on a settings write', async () => {
    ok({});
    await api.get('/settings');
    await api.get('/settings/appearance');

    ok({});
    await api.put('/settings/general', { language: 'fr' });

    ok({});
    await api.get('/settings');
    ok({});
    await api.get('/settings/appearance');
    // 2 initial reads + 1 write + 2 refetches
    expect(fetchMock).toHaveBeenCalledTimes(5);
  });

  it('evicts the whole Docker family on a container action', async () => {
    ok({});
    await api.get('/docker/containers');
    await api.get('/docker/available');

    ok({});
    await api.put('/docker/containers/web/start');

    ok({});
    await api.get('/docker/containers');
    ok({});
    await api.get('/docker/available');
    expect(fetchMock).toHaveBeenCalledTimes(5);
  });

  it('keeps at most 100 entries', async () => {
    for (let i = 0; i < 101; i++) {
      ok({ i });
      await api.get(`/cap/${i}`);
    }
    const before = fetchMock.mock.calls.length;

    ok({ again: true });
    await api.get('/cap/0');
    expect(fetchMock).toHaveBeenCalledTimes(before + 1);
  });
});

describe('api client — endpoint wrappers', () => {
  const cases: Array<{
    name: string;
    call: () => Promise<unknown>;
    method: string;
    url: string;
    body?: string;
  }> = [
    { name: 'getCurrentUser', call: () => api.getCurrentUser(), method: 'GET', url: '/api/auth/me' },
    { name: 'getAuthMethods', call: () => api.getAuthMethods(), method: 'GET', url: '/api/auth/methods' },
    {
      name: 'checkUsername encodes the query',
      call: () => api.checkUsername('a b'),
      method: 'GET',
      url: '/api/auth/check-username?username=a%20b',
    },
    { name: 'getAllSettings', call: () => api.getAllSettings(), method: 'GET', url: '/api/settings' },
    {
      name: 'getPublicSettings',
      call: () => api.getPublicSettings(),
      method: 'GET',
      url: '/api/settings/public',
    },
    { name: 'getGroup encodes the name', call: () => api.getGroup('dev team'), method: 'GET', url: '/api/groups/dev%20team' },
    {
      name: 'getNetworkInterfaceConfig encodes the name',
      call: () => api.getNetworkInterfaceConfig('eth 0'),
      method: 'GET',
      url: '/api/network/interfaces/eth%200/config',
    },
    {
      name: 'getNotifications carries paging',
      call: () => api.getNotifications(10, 20),
      method: 'GET',
      url: '/api/notifications?limit=10&offset=20',
    },
    {
      name: 'markNotificationRead encodes the id',
      call: () => api.markNotificationRead('n/1'),
      method: 'POST',
      url: '/api/notifications/n%2F1/read',
      body: '{}',
    },
    { name: 'getActivity', call: () => api.getActivity(), method: 'GET', url: '/api/activity' },
    { name: 'getStorageDisks', call: () => api.getStorageDisks(), method: 'GET', url: '/api/storage/disks' },
    {
      name: 'getDockerContainerList asks for no stats',
      call: () => api.getDockerContainerList(),
      method: 'GET',
      url: '/api/docker/containers?stats=false',
    },
    {
      name: 'startContainer is a body-less PUT',
      call: () => api.startContainer('web'),
      method: 'PUT',
      url: '/api/docker/containers/web/start',
      body: undefined as unknown as string,
    },
    {
      name: 'getMetricsHistory encodes the range',
      call: () => api.getMetricsHistory('7d'),
      method: 'GET',
      url: '/api/metrics/history?range=7d',
    },
    { name: 'getShares', call: () => api.getShares(), method: 'GET', url: '/api/shares' },
    { name: 'healthCheck', call: () => api.healthCheck(), method: 'GET', url: '/api/health' },
    {
      name: 'getUserGroups encodes the account',
      call: () => api.getUserGroups('a b'),
      method: 'GET',
      url: '/api/users/a%20b/groups',
    },
    {
      name: 'updateUserGroups sends the list',
      call: () => api.updateUserGroups('bob', ['staff']),
      method: 'PUT',
      url: '/api/users/bob/groups',
      body: '{"groups":["staff"]}',
    },
    {
      name: 'setUserLocked sends the flag',
      call: () => api.setUserLocked('bob', true),
      method: 'PUT',
      url: '/api/users/bob/locked',
      body: '{"locked":true}',
    },
    {
      name: 'grantResourceAccess sends the grant',
      call: () => api.grantResourceAccess('bob', 'app', 'explorer', 'write'),
      method: 'POST',
      url: '/api/shares/access',
      body: '{"member":"bob","kind":"app","resource":"explorer","permission":"write"}',
    },
  ];

  for (const testCase of cases) {
    it(testCase.name, async () => {
      ok({});
      await testCase.call();

      const [url, init] = lastCall();
      expect(url).toBe(testCase.url);
      expect(init.method).toBe(testCase.method);
      if (testCase.method === 'GET') {
        expect(init.body).toBeUndefined();
      } else {
        expect(init.body).toBe(testCase.body);
      }
    });
  }
});

describe('api client — read wrappers', () => {
  const reads: Array<[string, () => Promise<unknown>, string]> = [
    ['btrfsPolicies', () => api.btrfsPolicies(), '/api/storage/btrfs/policies'],
    ['chatListModels', () => api.chatListModels(), '/api/chat/models'],
    ['chatRecommendModels', () => api.chatRecommendModels(), '/api/chat/models/recommend'],
    ['checkForUpdates', () => api.checkForUpdates(), '/api/settings/version'],
    ['diskHealthFindings', () => api.diskHealthFindings(), '/api/health/disk-health'],
    ['diskHealthPredictions', () => api.diskHealthPredictions(), '/api/health/disk-health/predictions'],
    ['exportSettings', () => api.exportSettings(), '/api/settings/export'],
    ['getAcmeSettings', () => api.getAcmeSettings(), '/api/settings/acme'],
    ['getActiveSessionsCount', () => api.getActiveSessionsCount(), '/api/security/active-sessions-count'],
    ['getActiveTransfers', () => api.getActiveTransfers(), '/api/explorer/transfers/active'],
    ['getAntivirusScanHistory', () => api.getAntivirusScanHistory(), '/api/antivirus/scans'],
    ['getAntivirusSettings', () => api.getAntivirusSettings(), '/api/antivirus/settings'],
    ['getAntivirusStatus', () => api.getAntivirusStatus(), '/api/antivirus/status'],
    ['getAntivirusThreats', () => api.getAntivirusThreats(), '/api/antivirus/threats'],
    ['getAppearanceSettings', () => api.getAppearanceSettings(), '/api/settings/appearance'],
    ['getAutoBlock', () => api.getAutoBlock(), '/api/security/auto-block'],
    ['getAutostart', () => api.getAutostart(), '/api/settings/autostart'],
    ['getAvailableHomeDisks', () => api.getAvailableHomeDisks(), '/api/storage/available-home-disks'],
    ['getAvailableUsers', () => api.getAvailableUsers(), '/api/groups/users'],
    ['getCacheMoverRuns', () => api.getCacheMoverRuns(), '/api/cache/mover/runs'],
    ['getCachePools', () => api.getCachePools(), '/api/cache/pools'],
    ['getCacheSettings', () => api.getCacheSettings(), '/api/cache/settings'],
    ['getCacheShares', () => api.getCacheShares(), '/api/cache/shares'],
    ['getCloudConfig', () => api.getCloudConfig(), '/api/rclone/config'],
    ['getCloudMounts', () => api.getCloudMounts(), '/api/rclone/mounts'],
    ['getCloudProviders', () => api.getCloudProviders(), '/api/rclone/providers'],
    ['getCloudRemotes', () => api.getCloudRemotes(), '/api/rclone/remotes'],
    ['getConfigBackupState', () => api.getConfigBackupState(), '/api/settings/config-backup'],
    ['getConnectedClients', () => api.getConnectedClients(), '/api/security/connected-clients'],
    ['getDdnsSettings', () => api.getDdnsSettings(), '/api/settings/ddns'],
    ['getDisks', () => api.getDisks(), '/api/explorer/disks'],
    ['getDockerCatalog', () => api.getDockerCatalog(), '/api/docker/catalog'],
    ['getDockerCatalogList', () => api.getDockerCatalogList(), '/api/docker/catalog'],
    ['getDockerCatalogUpdates', () => api.getDockerCatalogUpdates(), '/api/docker/catalog/updates'],
    ['getDockerComposeProjects', () => api.getDockerComposeProjects(), '/api/docker/compose/projects'],
    ['getDockerContainersWithStats', () => api.getDockerContainersWithStats(), '/api/docker/containers?stats=true'],
    ['getDockerDaemonConfig', () => api.getDockerDaemonConfig(), '/api/docker/daemon/config'],
    ['getDockerDaemonLogs', () => api.getDockerDaemonLogs(), '/api/docker/daemon/logs'],
    ['getDockerDiskUsage', () => api.getDockerDiskUsage(), '/api/docker/system/df'],
    ['getDockerImages', () => api.getDockerImages(), '/api/docker/images'],
    ['getDockerNetworks', () => api.getDockerNetworks(), '/api/docker/networks'],
    ['getDockerRegistries', () => api.getDockerRegistries(), '/api/docker/registries'],
    ['getDockerStores', () => api.getDockerStores(), '/api/docker/stores'],
    ['getDockerUpdateSchedule', () => api.getDockerUpdateSchedule(), '/api/docker/updates/schedule'],
    ['getDockerVolumes', () => api.getDockerVolumes(), '/api/docker/volumes'],
    ['getDownloaderGlobalStat', () => api.getDownloaderGlobalStat(), '/api/downloader/global-stat'],
    ['getDownloaderSettings', () => api.getDownloaderSettings(), '/api/downloader/settings'],
    ['getDownloaderTasks', () => api.getDownloaderTasks(), '/api/downloader/tasks'],
    ['getEncryptedVolumes', () => api.getEncryptedVolumes(), '/api/encryption/volumes'],
    ['getEncryptionAvailableDevices', () => api.getEncryptionAvailableDevices(), '/api/encryption/available-devices'],
    ['getExplorerFavorites', () => api.getExplorerFavorites(), '/api/explorer/favorites'],
    ['getExplorerRecents', () => api.getExplorerRecents(), '/api/explorer/recents'],
    ['getExplorerRoots', () => api.getExplorerRoots(), '/api/explorer/roots'],
    ['getFirewallEnablePreview', () => api.getFirewallEnablePreview(), '/api/firewall/enable/preview'],
    ['getFirewallStatus', () => api.getFirewallStatus(), '/api/firewall/status'],
    ['getGeoIpStatus', () => api.getGeoIpStatus(), '/api/firewall/geoip'],
    ['getGroups', () => api.getGroups(), '/api/groups'],
    ['getHealthData', () => api.getHealthData(), '/api/dashboard/health'],
    ['getImportablePools', () => api.getImportablePools(), '/api/storage/importable-pools'],
    ['getInstantCopySettings', () => api.getInstantCopySettings(), '/api/explorer/instant-copy'],
    ['getJournalCleanupSettings', () => api.getJournalCleanupSettings(), '/api/journal/cleanup-settings'],
    ['getJournalSources', () => api.getJournalSources(), '/api/journal/sources'],
    ['getLoginHistory', () => api.getLoginHistory(), '/api/security/login-history'],
    ['getMetricsLatest', () => api.getMetricsLatest(), '/api/metrics/latest'],
    ['getMonitorLayout', () => api.getMonitorLayout(), '/api/monitor-layout'],
    ['getMyResourceAccess', () => api.getMyResourceAccess(), '/api/shares/access/mine'],
    ['getMySessions', () => api.getMySessions(), '/api/security/sessions'],
    ['getNetworkBonds', () => api.getNetworkBonds(), '/api/network/bonds'],
    ['getNetworkDiagnostics', () => api.getNetworkDiagnostics(), '/api/network/diagnostics'],
    ['getNetworkDiscovery', () => api.getNetworkDiscovery(), '/api/explorer/network-discovery'],
    ['getNetworkInterfaces', () => api.getNetworkInterfaces(), '/api/network/interfaces'],
    ['getNetworkRoutes', () => api.getNetworkRoutes(), '/api/network/routes'],
    ['getNetworkSummary', () => api.getNetworkSummary(), '/api/network/summary'],
    ['getNetworkVlans', () => api.getNetworkVlans(), '/api/network/vlans'],
    ['getNotificationEventsConfig', () => api.getNotificationEventsConfig(), '/api/notifications/events/config'],
    ['getPasskeys', () => api.getPasskeys(), '/api/passkeys'],
    ['getPowerSpindown', () => api.getPowerSpindown(), '/api/power/spindown'],
    ['getPowerStatus', () => api.getPowerStatus(), '/api/power/status'],
    ['getProxySettings', () => api.getProxySettings(), '/api/settings/proxy'],
    ['getPublicIp', () => api.getPublicIp(), '/api/network/public-ip'],
    ['getRaidArrays', () => api.getRaidArrays(), '/api/storage/raid'],
    ['getRaidAvailableDevices', () => api.getRaidAvailableDevices(), '/api/storage/raid/devices'],
    ['getRaidSpeed', () => api.getRaidSpeed(), '/api/storage/raid/resync-speed'],
    ['getRansomwareEvents', () => api.getRansomwareEvents(), '/api/ransomware/events'],
    ['getRansomwareSettings', () => api.getRansomwareSettings(), '/api/ransomware/settings'],
    ['getRansomwareStatus', () => api.getRansomwareStatus(), '/api/ransomware/status'],
    ['getRcloneStatus', () => api.getRcloneStatus(), '/api/rclone/status'],
    ['getReachability', () => api.getReachability(), '/api/settings/reachability'],
    ['getRescueDevices', () => api.getRescueDevices(), '/api/rescue/devices'],
    ['getRescueEmail', () => api.getRescueEmail(), '/api/identity/rescue-email'],
    ['getRescueTools', () => api.getRescueTools(), '/api/rescue/tools'],
    ['getScheduledTasks', () => api.getScheduledTasks(), '/api/scheduled-tasks'],
    ['getSecurityAdvisor', () => api.getSecurityAdvisor(), '/api/security/advisor'],
    ['getServerDetails', () => api.getServerDetails(), '/api/dashboard/server-details'],
    ['getServerInfo', () => api.getServerInfo(), '/api/server/info'],
    ['getShareDefinitions', () => api.getShareDefinitions(), '/api/shares/definitions'],
    ['getSharePermissionsMatrix', () => api.getSharePermissionsMatrix(), '/api/shares/permissions'],
    ['getSmbPreviousVersions', () => api.getSmbPreviousVersions(), '/api/shares/smb/previous-versions'],
    ['getSnapshotSchedules', () => api.getSnapshotSchedules(), '/api/snapshot-schedules'],
    ['getSnmpAgent', () => api.getSnmpAgent(), '/api/snmp/agent'],
    ['getSnmpAvailability', () => api.getSnmpAvailability(), '/api/snmp/availability'],
    ['getSnmpSettings', () => api.getSnmpSettings(), '/api/snmp/settings'],
    ['getStoragePartitions', () => api.getStoragePartitions(), '/api/storage/partitions'],
    ['getStorageRemovable', () => api.getStorageRemovable(), '/api/storage/removable'],
    ['getSyncthingDevices', () => api.getSyncthingDevices(), '/api/syncthing/devices'],
    ['getSyncthingFolders', () => api.getSyncthingFolders(), '/api/syncthing/folders'],
    ['getSyncthingStatus', () => api.getSyncthingStatus(), '/api/syncthing/status'],
    ['getSyslogSettings', () => api.getSyslogSettings(), '/api/settings/syslog'],
    ['getTimezones', () => api.getTimezones(), '/api/settings/timezones'],
    ['getTlsSettings', () => api.getTlsSettings(), '/api/settings/tls'],
    ['getTrash', () => api.getTrash(), '/api/explorer/trash'],
    ['getTrashPolicy', () => api.getTrashPolicy(), '/api/explorer/trash/policy'],
    ['getTrustedDevices', () => api.getTrustedDevices(), '/api/identity/devices'],
    ['getUpdateApplyStatus', () => api.getUpdateApplyStatus(), '/api/settings/update/status'],
    ['getUpsAvailability', () => api.getUpsAvailability(), '/api/ups/availability'],
    ['getUpsConfig', () => api.getUpsConfig(), '/api/ups/config'],
    ['getUpsList', () => api.getUpsList(), '/api/ups/list'],
    ['getVpnCapabilities', () => api.getVpnCapabilities(), '/api/vpn/capabilities'],
    ['getWeatherLocation', () => api.getWeatherLocation(), '/api/weather-location'],
    ['getWhatsNew', () => api.getWhatsNew(), '/api/whats-new'],
    ['getWidgetCpu', () => api.getWidgetCpu(), '/api/widgets/cpu'],
    ['getWidgetCpuTemp', () => api.getWidgetCpuTemp(), '/api/widgets/cpu-temp'],
    ['getWidgetNetworkTraffic', () => api.getWidgetNetworkTraffic(), '/api/widgets/network-traffic'],
    ['getWidgetRam', () => api.getWidgetRam(), '/api/widgets/ram'],
    ['getWidgetUpdateInfo', () => api.getWidgetUpdateInfo(), '/api/widgets/update-info'],
    ['getWifiStatus', () => api.getWifiStatus(), '/api/network/wifi/status'],
    ['getWireGuardServerStatus', () => api.getWireGuardServerStatus(), '/api/vpn/wireguard/server'],
    ['getWolHosts', () => api.getWolHosts(), '/api/power/wol/hosts'],
    ['isDockerAvailable', () => api.isDockerAvailable(), '/api/docker/available'],
    ['isDockerComposeAvailable', () => api.isDockerComposeAvailable(), '/api/docker/compose/available'],
    ['listDownloaderFeeds', () => api.listDownloaderFeeds(), '/api/downloader/feeds'],
    ['listFileRequests', () => api.listFileRequests(), '/api/explorer/file-requests'],
    ['listProtectedPaths', () => api.listProtectedPaths(), '/api/ransomware/protected-paths'],
    ['listRemoteMounts', () => api.listRemoteMounts(), '/api/remote-mounts'],
    ['listShareLinks', () => api.listShareLinks(), '/api/explorer/shares'],
    ['listSyncJobs', () => api.listSyncJobs(), '/api/rclone/jobs'],
    ['listVirtualDisks', () => api.listVirtualDisks(), '/api/storage/virtual-disks'],
    ['listVpnConnections', () => api.listVpnConnections(), '/api/vpn/connections'],
    ['listWireGuardClients', () => api.listWireGuardClients(), '/api/vpn/wireguard/clients'],
    ['listWireGuardPeers', () => api.listWireGuardPeers(), '/api/vpn/wireguard/peers'],
    ['ragDocuments', () => api.ragDocuments(), '/api/rag/documents'],
    ['resticAvailable', () => api.resticAvailable(), '/api/restic/available'],
    ['resticListRetentionPolicies', () => api.resticListRetentionPolicies(), '/api/restic/retention-policies'],
    ['resticMounts', () => api.resticMounts(), '/api/restic/mounts'],
    ['resticReminders', () => api.resticReminders(), '/api/restic/reminders'],
    ['resticVersion', () => api.resticVersion(), '/api/restic/version'],
    ['schedulerHealth', () => api.schedulerHealth(), '/api/health/schedulers'],
    ['snapshotHooks', () => api.snapshotHooks(), '/api/storage/snapshot-hooks'],
  ];

  for (const [name, call, url] of reads) {
    it(name, async () => {
      ok({});
      await call();

      const [calledUrl, init] = lastCall();
      expect(calledUrl).toBe(url);
      expect(init.method).toBe('GET');
      expect(init.body).toBeUndefined();
    });
  }
});
