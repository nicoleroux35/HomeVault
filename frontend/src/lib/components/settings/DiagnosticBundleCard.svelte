<!-- ========================================================================
     File          : DiagnosticBundleCard.svelte
     Author        : Nicolas Le Roux
     Created       : 19/11/2026
     Version       : 1.0.0

     Description:
       Settings card for the local diagnostic bundle (FIAB-21): one admin click
       downloads a redacted JSON report (version, health, schedulers, storage,
       journal excerpt and settings). Nothing is uploaded.

     Dependencies:
       - svelte (>= 5), $lib/services/api, $lib/stores/i18n,
         ./SettingsCard, ./vocabulary

     Usage:
       Embedded in routes/Settings.svelte's `system` category.
     ======================================================================== -->
<script lang="ts">
  import { api } from '$lib/services/api';
  import { t } from '$lib/stores/i18n';
  import SettingsCard from './SettingsCard.svelte';
  import { cn } from '$lib/utils.js';
  import {
    settingsHint,
    settingsBtn,
    settingsBtnPrimary,
    settingsCardFooter,
  } from './vocabulary';

  let { class: klass = '' }: { class?: string } = $props();

  let busy = $state(false);
  let error = $state('');
  let notice = $state('');

  async function download() {
    busy = true;
    error = '';
    notice = '';
    try {
      const blob = await api.downloadDiagnostics();
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement('a');
      anchor.href = url;
      anchor.download = 'homevault-diagnostics.json';
      document.body.appendChild(anchor);
      anchor.click();
      anchor.remove();
      URL.revokeObjectURL(url);
      notice = $t('settings.diagnostics_ready');
    } catch (e) {
      error = e instanceof Error ? e.message : $t('settings.diagnostics_error');
    } finally {
      busy = false;
    }
  }
</script>

<SettingsCard
  title={$t('settings.diagnostics_title')}
  subtitle={$t('settings.diagnostics_subtitle')}
  class={cn('diagnostics-card', klass)}
  data-testid="diagnostics-card"
>
  <p class={settingsHint} data-testid="diagnostics-hint">
    {$t('settings.diagnostics_hint')}
  </p>

  {#if error}
    <p class="m-0 mt-1 text-xs text-[var(--hv-error)]" role="alert" data-testid="diagnostics-error">
      {error}
    </p>
  {/if}
  {#if notice}
    <p class="m-0 mt-1 text-xs text-[var(--hv-success)]" role="status" data-testid="diagnostics-ready">
      {notice}
    </p>
  {/if}

  <div class={cn(settingsCardFooter, 'flex gap-2 flex-wrap')}>
    <button
      class={cn(settingsBtn, settingsBtnPrimary)}
      onclick={download}
      disabled={busy}
      data-testid="diagnostics-download"
    >
      {busy ? $t('settings.diagnostics_downloading') : $t('settings.diagnostics_download')}
    </button>
  </div>
</SettingsCard>
