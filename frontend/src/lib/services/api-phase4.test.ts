/**
 * api-phase4 — the typed wrappers for UPS server, USB copy, DHCP/DNS, reverse
 * proxy, UPnP, Web Push, content index, fan control and guided redundancy.
 *
 * Every call goes through the shared client; the contract is the URL, the
 * method, the payload, and `unwrap` turning a failure envelope into a thrown
 * server sentence instead of an `undefined` field.
 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

const apiMock = vi.hoisted(() => ({
  get: vi.fn(),
  post: vi.fn(),
  put: vi.fn(),
  delete: vi.fn(),
}));

vi.mock('$lib/services/api', () => ({ api: apiMock }));

import {
  addUpnpMapping,
  applyRedundancyLayout,
  createProxyRule,
  createUsbCopyProfile,
  deleteContentIndex,
  deleteProxyRule,
  deleteUsbCopyProfile,
  executeUsbCopy,
  getContentIndex,
  getDhcpLeases,
  getDhcpServerConfig,
  getFanConfig,
  getLocalDnsConfig,
  getPushState,
  getRedundancyRecommendations,
  getUpnpState,
  getUpsServerConfig,
  listFanChannels,
  listProxyRules,
  listUsbCopyProfiles,
  listUsbDevices,
  removeUpnpMapping,
  restoreFanAuto,
  runContentIndex,
  setProxyRuleEnabled,
  shutdownUpsServer,
  startDhcpServer,
  startUpsServer,
  stopDhcpServer,
  stopUpsServer,
  subscribePush,
  unsubscribePush,
  updateContentIndex,
  updateDhcpServerConfig,
  updateFanConfig,
  updateLocalDnsConfig,
  updateProxyRule,
  updateUpsServerConfig,
  updateUsbCopyProfile,
} from '$lib/services/api-phase4';

function ok(data: unknown = { marker: true }) {
  const response = { success: true, data };
  apiMock.get.mockResolvedValue(response);
  apiMock.post.mockResolvedValue(response);
  apiMock.put.mockResolvedValue(response);
  apiMock.delete.mockResolvedValue(response);
  return data;
}

function last(mock: typeof apiMock.get) {
  return mock.mock.calls.at(-1) as [string, ...unknown[]];
}

beforeEach(() => {
  for (const mock of Object.values(apiMock)) {
    mock.mockReset();
    mock.mockResolvedValue({ success: true, data: { marker: true } });
  }
});

describe('unwrap', () => {
  it('returns the data on success', async () => {
    ok({ city: 'Paris' });
    await expect(getUpsServerConfig()).resolves.toEqual({ city: 'Paris' });
  });

  it('throws the server message, then error, then a generic sentence', async () => {
    apiMock.get.mockResolvedValueOnce({ success: false, message: 'refused' });
    await expect(getUpsServerConfig()).rejects.toThrow('refused');

    apiMock.get.mockResolvedValueOnce({ success: false, error: 'offline' });
    await expect(getUpsServerConfig()).rejects.toThrow('offline');

    apiMock.get.mockResolvedValueOnce({ success: false });
    await expect(getUpsServerConfig()).rejects.toThrow('The request failed');
  });
});

describe('UPS server', () => {
  it('uses the documented verbs', async () => {
    await updateUpsServerConfig({ mode: 'standalone' } as never);
    expect(last(apiMock.put)).toEqual(['/power/ups-server', { config: { mode: 'standalone' } }]);

    await startUpsServer();
    expect(last(apiMock.post)[0]).toBe('/power/ups-server/start');

    await stopUpsServer();
    expect(last(apiMock.post)[0]).toBe('/power/ups-server/stop');

    await shutdownUpsServer(true);
    expect(last(apiMock.post)).toEqual(['/power/ups-server/shutdown', { confirm: true }]);
  });
});

describe('USB copy', () => {
  it('lists, creates, updates, deletes and executes', async () => {
    await listUsbCopyProfiles();
    expect(last(apiMock.get)).toEqual(['/usb-copy/profiles', { cache: false }]);

    const profile = { name: 'nightly' } as never;
    await createUsbCopyProfile(profile);
    expect(last(apiMock.post)).toEqual(['/usb-copy/profiles', profile]);

    await updateUsbCopyProfile('a/b', profile);
    expect(last(apiMock.put)).toEqual(['/usb-copy/profiles/a%2Fb', profile]);

    await deleteUsbCopyProfile('a/b');
    expect(last(apiMock.delete)[0]).toBe('/usb-copy/profiles/a%2Fb');

    await executeUsbCopy('p 1');
    expect(last(apiMock.post)[0]).toBe('/usb-copy/execute/p%201');

    await listUsbDevices();
    expect(last(apiMock.get)).toEqual(['/usb-copy/devices', { cache: false }]);
  });
});

describe('DHCP and local DNS', () => {
  it('reads and writes both configurations', async () => {
    await getDhcpServerConfig();
    expect(last(apiMock.get)).toEqual(['/network/dhcp-server', { cache: false }]);

    await updateDhcpServerConfig({ enabled: true } as never);
    expect(last(apiMock.put)).toEqual(['/network/dhcp-server', { config: { enabled: true } }]);

    await startDhcpServer();
    expect(last(apiMock.post)[0]).toBe('/network/dhcp-server/start');
    await stopDhcpServer();
    expect(last(apiMock.post)[0]).toBe('/network/dhcp-server/stop');

    await getDhcpLeases();
    expect(last(apiMock.get)).toEqual(['/network/dhcp-server/leases', { cache: false }]);

    await getLocalDnsConfig();
    expect(last(apiMock.get)).toEqual(['/network/dns-server', { cache: false }]);

    await updateLocalDnsConfig({ enabled: true } as never);
    expect(last(apiMock.put)).toEqual(['/network/dns-server', { config: { enabled: true } }]);
  });
});

describe('reverse proxy', () => {
  it('lists, creates, updates and deletes rules', async () => {
    await listProxyRules();
    expect(last(apiMock.get)).toEqual(['/proxy/rules', { cache: false }]);

    const input = { host: 'a.test', path: '/', upstream: 'http://b' } as never;
    await createProxyRule(input);
    expect(last(apiMock.post)).toEqual(['/proxy/rules', input]);

    await updateProxyRule(7, input);
    expect(last(apiMock.put)).toEqual(['/proxy/rules/7', input]);

    await deleteProxyRule(7);
    expect(last(apiMock.delete)[0]).toBe('/proxy/rules/7');
  });

  it('setProxyRuleEnabled forwards the whole rule with the new flag', async () => {
    const rule = {
      id: 3,
      host: 'a.test',
      path: '/x',
      upstream: 'http://b',
      tls: false,
      auth_required: true,
    } as never;

    await setProxyRuleEnabled(rule, true);
    expect(last(apiMock.put)).toEqual([
      '/proxy/rules/3',
      {
        host: 'a.test',
        path: '/x',
        upstream: 'http://b',
        tls: false,
        auth_required: true,
        enabled: true,
      },
    ]);
  });
});

describe('UPnP, push and content index', () => {
  it('hits the UPnP endpoints with the mapping payload', async () => {
    await getUpnpState();
    expect(last(apiMock.get)).toEqual(['/network/upnp', { cache: false }]);

    const mapping = { protocol: 'tcp', external_port: 8080 } as never;
    await addUpnpMapping(mapping);
    expect(last(apiMock.post)).toEqual(['/network/upnp/mappings', mapping]);

    await removeUpnpMapping('udp', 5353);
    expect(last(apiMock.delete)).toEqual([
      '/network/upnp/mappings',
      { protocol: 'udp', external_port: 5353, confirmed: true },
    ]);
  });

  it('reads and subscribes to web push', async () => {
    await getPushState();
    expect(last(apiMock.get)).toEqual(['/notifications/push', { cache: false }]);

    const request = { endpoint: 'https://push.test/1' } as never;
    await subscribePush(request);
    expect(last(apiMock.post)).toEqual(['/notifications/push/subscribe', request]);

    await unsubscribePush('a/b');
    expect(last(apiMock.delete)[0]).toBe('/notifications/push/subscribe/a%2Fb');
  });

  it('runs the content index lifecycle', async () => {
    await getContentIndex();
    expect(last(apiMock.get)).toEqual(['/search/index', { cache: false }]);

    await updateContentIndex({ enabled: true } as never);
    expect(last(apiMock.put)).toEqual(['/search/index', { config: { enabled: true } }]);

    await runContentIndex();
    expect(last(apiMock.post)).toEqual(['/search/index/run', {}]);

    await deleteContentIndex();
    expect(last(apiMock.delete)[0]).toBe('/search/index?confirm=true');
  });
});

describe('fan control and redundancy', () => {
  it('reads and writes the fan config', async () => {
    await listFanChannels();
    expect(last(apiMock.get)).toEqual(['/system/fans', { cache: false }]);

    await getFanConfig();
    expect(last(apiMock.get)).toEqual(['/system/fans/config', { cache: false }]);

    await updateFanConfig({ channels: [] } as never);
    expect(last(apiMock.put)).toEqual(['/system/fans/config', { channels: [] }]);

    await restoreFanAuto();
    expect(last(apiMock.post)[0]).toBe('/system/fans/restore-auto');
  });

  it('adds the optional redundancy filter and the confirmed apply', async () => {
    await getRedundancyRecommendations();
    expect(last(apiMock.get)[0]).toBe('/storage/guided-redundancy');

    await getRedundancyRecommendations('RAID6' as never);
    expect(last(apiMock.get)[0]).toBe('/storage/guided-redundancy?min_redundancy=RAID6');

    await applyRedundancyLayout('layout/1', true);
    expect(last(apiMock.post)).toEqual([
      '/storage/guided-redundancy/apply/layout%2F1',
      { confirmed: true },
    ]);
  });
});
