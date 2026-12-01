<!-- ========================================================================
     File          : OffsiteExportCard.svelte
     Author        : Nicolas Le Roux
     Created       : 19/11/2026
     Version       : 1.0.0

     Description:
       Settings card for the automatic off-machine export (FIAB-04): choose a
       remote restic repository, the interval, enable it, run one export now,
       and see the last result or why the only copy is still local.

     Dependencies:
       - svelte (>= 5), $lib/services/api, $lib/stores/i18n,
         ./SettingsCard, ./vocabulary, theme/Switch

     Usage:
       Embedded in routes/Settings.svelte's `system` category. See
       docs/guides/disaster-recovery.md.
     ======================================================================== -->
<script lang="ts">
  import { onMount } from 'svelte';
  import { api } from '$lib/services/api';
  import { t } from '$lib/stores/i18n';
  import { Switch } from '$lib/components/theme';
  import SettingsCard from './SettingsCard.svelte';
  import { cn } from '$lib/utils.js';
  import {
    settingsRow,
    settingsRowStacked,
    settingsRowLabel,
    settingsRowHint,
    settingsHint,
    settingsInput,
    settingsSelect,
    settingsBtn,
    settingsBtnGhost,
    settingsBtnPrimary,
    settingsCardFooter,
  } from './vocabulary';

  interface OffsiteStatus {
    settings: { enabled: boolean; repository_id: string | null; interval_hours: number };
    last_export_at: string | null;
    last_snapshot_id: string | null;
    last_error: string | null;
    warning: string | null;
    destination: string | null;
    destination_is_remote: boolean;
    running: boolean;
    next_due_at: string | null;
  }

  interface Repo {
    id: string;
    name: string;
    repository: string;
  }

  let { class: klass = '' }: { class?: string } = $props();

  let loading = $state(true);
  let loadError = $state('');
  let notice = $state<{ kind: 'ok' | 'error'; text: string } | null>(null);
  let busy = $state(false);
  let status = $state<OffsiteStatus | null>(null);
  let repos = $state<Repo[]>([]);

  let enabled = $state(false);
  let repositoryId = $state('');
  let intervalHours = $state(24);

  const REMOTE_PREFIXES = ['rest:', 'rest+', 's3:', 'sftp:', 'rclone:', 'azure:', 'gs:', 'b2:', 'swift:'];

  function isRemote(repository: string): boolean {
    return REMOTE_PREFIXES.some((prefix) => repository.trim().startsWith(prefix));
  }

  let remoteRepos = $derived(repos.filter((repo) => isRemote(repo.repository)));

  function applyStatus(next: OffsiteStatus) {
    status = next;
    enabled = next.settings.enabled;
    repositoryId = next.settings.repository_id ?? '';
    intervalHours = next.settings.interval_hours;
  }

  async function load() {
    loading = true;
    loadError = '';
    const [statusRes, reposRes] = await Promise.all([
      api.getOffsiteExport(),
      api.resticListRepos(),
    ]);
    if (statusRes.success && statusRes.data) {
      applyStatus(statusRes.data as OffsiteStatus);
    } else {
      loadError = statusRes.message || statusRes.error || $t('settings.offsite_export_load_error');
    }
    if (reposRes.success && Array.isArray(reposRes.data)) {
      repos = reposRes.data as Repo[];
    }
    loading = false;
  }

  onMount(load);

  async function save() {
    busy = true;
    notice = null;
    const res = await api.updateOffsiteExport({
      enabled,
      repository_id: repositoryId || null,
      interval_hours: Number(intervalHours),
    });
    if (res.success && res.data) {
      applyStatus(res.data as OffsiteStatus);
      notice = { kind: 'ok', text: $t('settings.offsite_export_saved') };
    } else {
      notice = {
        kind: 'error',
        text: res.message || res.error || $t('settings.offsite_export_save_error'),
      };
    }
    busy = false;
  }

  async function runNow() {
    busy = true;
    notice = null;
    const res = await api.runOffsiteExport();
    if (res.success && res.data) {
      applyStatus(res.data as OffsiteStatus);
      notice = {
        kind: 'ok',
        text: $t('settings.offsite_export_run_ok', {
          snapshot: (res.data as OffsiteStatus).last_snapshot_id ?? '',
        }),
      };
    } else {
      notice = {
        kind: 'error',
        text: res.message || res.error || $t('settings.offsite_export_run_error'),
      };
      await load();
    }
    busy = false;
  }
</script>

<SettingsCard
  title={$t('settings.offsite_export_title')}
  subtitle={$t('settings.offsite_export_subtitle')}
  class={cn('offsite-export-card', klass)}
  data-testid="offsite-export-card"
>
  {#if loading}
    <p class={settingsHint}>{$t('common.loading')}</p>
  {:else}
    {#if loadError}
      <p class="m-0 text-xs text-[var(--hv-error)]" role="alert" data-testid="offsite-export-load-error">
        {loadError}
      </p>
    {/if}
    {#if notice}
      <p
        class={cn(
          'm-0 mb-2 text-xs',
          notice.kind === 'ok' ? 'text-[var(--hv-success)]' : 'text-[var(--hv-error)]',
        )}
        role={notice.kind === 'ok' ? 'status' : 'alert'}
        data-testid="offsite-export-notice"
      >
        {notice.text}
      </p>
    {/if}
    {#if status?.warning}
      <p
        class="m-0 mb-2 text-xs text-[var(--hv-warning)]"
        role="alert"
        data-testid="offsite-export-warning"
      >
        {status.warning}
      </p>
    {/if}

    <div class={settingsRowStacked} data-testid="offsite-export-enabled-row">
      <span id="offsite-export-enabled-label" class={settingsRowLabel}>
        {$t('settings.offsite_export_enabled')}
      </span>
      <Switch
        checked={enabled}
        ariaLabelledby="offsite-export-enabled-label"
        onchange={(value) => (enabled = value)}
      />
      <p class={settingsRowHint}>{$t('settings.offsite_export_enabled_hint')}</p>
    </div>

    <div class={settingsRow}>
      <label class={settingsRowLabel} for="offsite-export-repository">
        {$t('settings.offsite_export_repository')}
      </label>
      <select
        id="offsite-export-repository"
        class={cn(settingsSelect, 'max-w-[360px]')}
        bind:value={repositoryId}
        disabled={remoteRepos.length === 0}
        aria-label={$t('settings.offsite_export_repository')}
      >
        <option value="">{$t('settings.offsite_export_choose')}</option>
        {#each remoteRepos as repo (repo.id)}
          <option value={repo.id}>{repo.name} — {repo.repository}</option>
        {/each}
      </select>
    </div>
    {#if remoteRepos.length === 0}
      <p class={settingsHint} data-testid="offsite-export-no-remote">
        {$t('settings.offsite_export_no_remote')}
      </p>
    {:else}
      <p class={settingsHint}>{$t('settings.offsite_export_repository_hint')}</p>
    {/if}

    <div class={settingsRow}>
      <label class={settingsRowLabel} for="offsite-export-interval">
        {$t('settings.offsite_export_interval')}
      </label>
      <input
        id="offsite-export-interval"
        class={cn(settingsInput, 'max-w-[120px]')}
        type="number"
        min="1"
        max="168"
        bind:value={intervalHours}
        aria-label={$t('settings.offsite_export_interval')}
      />
    </div>

    {#if status?.last_export_at}
      <p class={settingsHint} data-testid="offsite-export-last">
        {$t('settings.offsite_export_last', { date: status.last_export_at ?? '' })}
      </p>
    {:else}
      <p class={settingsHint} data-testid="offsite-export-never">
        {$t('settings.offsite_export_never')}
      </p>
    {/if}
    {#if status?.destination}
      <p class={settingsHint} data-testid="offsite-export-destination">
        {$t('settings.offsite_export_destination', { destination: status.destination ?? '' })}
      </p>
    {/if}

    <div class={cn(settingsCardFooter, 'flex gap-2 flex-wrap')}>
      <button
        class={cn(settingsBtn, settingsBtnPrimary)}
        onclick={save}
        disabled={busy}
        data-testid="offsite-export-save"
      >
        {busy ? $t('common.saving') : $t('settings.offsite_export_save')}
      </button>
      <button
        class={cn(settingsBtn, settingsBtnGhost)}
        onclick={runNow}
        disabled={busy || !status?.settings.enabled || !status?.settings.repository_id}
        data-testid="offsite-export-run"
      >
        {busy ? $t('settings.offsite_export_running') : $t('settings.offsite_export_run')}
      </button>
    </div>
  {/if}
</SettingsCard>
