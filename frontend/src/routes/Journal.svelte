<!-- ========================================================================
     File          : Journal.svelte
     Author        : Nicolas Le Roux
     Created       : 28/09/2026
     Last modified : 28/09/2026 by Nicolas Le Roux
     Version       : 1.0.0

     Description:
     The System Journal app: browse host and application log sources with
     paged entries, clear a source, and manage log-cleanup settings.

     Dependencies:
       - svelte (>= 5), theme + app/ composites, $lib/services/api

     Usage:
     Opened as a desktop window app.
     ======================================================================== -->
<script lang="ts">
  import { onMount } from 'svelte';
  import { api } from '$lib/services/api';
  import { t, translate } from '$lib/stores/i18n';
  import { isAdmin } from '$lib/stores/auth';
  import { Modal, Button, Alert } from '$lib/components/theme';
  import { PageLayout } from '$lib/components/app';
  import { cn } from '$lib/utils.js';
  import { notifyError, notifySuccess } from '$lib/utils/notify';
  import { IconNotes, IconSearch, IconFilter, IconTrash, IconAlertTriangle, IconSettings, IconDownload } from '$lib/icons/lucide';

  interface JournalSource {
    id: string;
    label: string;
  }

  interface JournalEntry {
    timestamp?: string | null;
    unit?: string | null;
    priority?: number | null;
    priority_text?: string | null;
    pid?: string | null;
    message: string;
    // Audit source only (P1-18): the structured fields the filters match on.
    actor?: string | null;
    action?: string | null;
    target?: string | null;
    client_ip?: string | null;
  }

  /** Audit page size. The backend caps an interactive page at 500. */
  const AUDIT_PAGE_SIZE = 200;

  let sources: JournalSource[] = [];
  let entries: JournalEntry[] = [];
  let loading = true;
  /**
   * Monotonic id of the newest entries request. A `system` read can take
   * seconds (it shells out to `journalctl`), so a slow answer for a source the
   * user has already left must never overwrite the current one — that race is
   * what made a fast "HomeVault Application Log" view flip back to the previous
   * "Command failed: sudo…" error (Journal E2E 11.1). Only the request whose id
   * is still the latest is allowed to touch the view.
   */
  let entriesRequestSeq = 0;
  let loadingSources = true;
  let selectedSource = 'app';
  let unitFilter = '';
  let priorityFilter = 6; // info and above
  let searchFilter = '';
  let autoRefresh = false;
  let autoRefreshInterval: ReturnType<typeof setInterval> | null = null;
  let showClearConfirm = false;
  let clearing = false;

  // Structured audit filters (P1-18). Only sent for the `audit` source; the
  // server refuses them on a source that has no such column rather than
  // silently returning unfiltered rows.
  let auditSeverity = '';
  let auditActor = '';
  let auditAction = '';
  let auditFrom = '';
  let auditTo = '';
  let auditOffset = 0;
  let auditTotal = 0;

  let showCleanupSettings = false;
  let cleanupEnabled = false;
  let cleanupIntervalDays = 30;
  let savingCleanupSettings = false;

  /**
   * A failed load is not an empty log. `loadError` replaces the entry list
   * (with a Retry) so "nothing matched" and "the read failed" never look the
   * same, and `actionError` carries a failed Clear / Save back to the user
   * instead of closing the modal as if it had worked.
   */
  let loadError = '';
  let actionError = '';
  /** Set when the source list itself failed, so a later entries success does
   *  not clear the message while the source picker is still empty. */
  let sourcesFailed = false;
  /** True when the backend only searched a bounded window (ROADMAP 20.2). */
  let searchTruncated = false;

  const priorityOptions: Array<{ value: number; key: string }> = [
    { value: 0, key: 'journal.prio_emerg' },
    { value: 1, key: 'journal.prio_alert' },
    { value: 2, key: 'journal.prio_crit' },
    { value: 3, key: 'journal.prio_err' },
    { value: 4, key: 'journal.prio_warning' },
    { value: 5, key: 'journal.prio_notice' },
    { value: 6, key: 'journal.prio_info' },
    { value: 7, key: 'journal.prio_debug' },
  ];

  // Priority → left border colour for an entry row (appliance tokens).
  const PRIO_BORDER: Record<string, string> = {
    'jr-crit': 'border-l-[var(--hv-error)]',
    'jr-err': 'border-l-[var(--hv-error)]',
    'jr-warn': 'border-l-[var(--hv-warning)]',
    'jr-notice': 'border-l-[var(--hv-info)]',
    'jr-info': 'border-l-[var(--hv-shell-border)]',
  };

  function priorityClass(entry: JournalEntry): string {
    const p = entry.priority;
    if (p === undefined || p === null) {
      // For text logs without a priority, guess from keywords.
      const m = entry.message.toLowerCase();
      if (m.includes('error') || m.includes('err') || m.includes('failed')) return 'jr-err';
      if (m.includes('warn')) return 'jr-warn';
      return 'jr-info';
    }
    if (p <= 2) return 'jr-crit';
    if (p === 3) return 'jr-err';
    if (p === 4) return 'jr-warn';
    if (p === 5) return 'jr-notice';
    return 'jr-info';
  }

  // Translated display label for a log source, falling back to the
  // backend's static English label if no translation key exists yet for
  // that source id (same fallback pattern as Docker's catalog descriptions
  // and Widgets' catalog names).
  function sourceLabel(source: JournalSource): string {
    const key = `journal.source_${source.id}`;
    const translated = translate(key);
    return translated === key ? source.label : translated;
  }

  function formatTimestamp(ts?: string | null): string {
    if (!ts) return '';
    const d = new Date(ts);
    if (isNaN(d.getTime())) return ts;
    return d.toLocaleString();
  }

  // Shared control shape for this screen's native inputs/selects.
  const fieldInput =
    'bg-[var(--hv-shell-border-soft)] border border-[var(--hv-shell-border)] text-[var(--hv-shell-text-strong)] ' +
    'rounded-[var(--hv-radius-default)] px-2.5 py-1.5 text-c-base outline-none transition-colors ' +
    'focus:border-[var(--hv-primary)] min-w-[160px]';

  onMount(() => {
    (async () => {
      await loadSources();
      await loadEntries();
      await loadCleanupSettings();
    })();
    return () => {
      if (autoRefreshInterval) clearInterval(autoRefreshInterval);
    };
  });

  async function loadSources() {
    loadingSources = true;
    const res = await api.getJournalSources();
    if (res.success && res.data) {
      sources = res.data;
      sourcesFailed = false;
      // A source that disappeared (or an admin demoted to a regular user)
      // must not leave the screen pointing at a source it can no longer read.
      if (!sources.some((s) => s.id === selectedSource)) {
        selectedSource = sources[0]?.id ?? 'app';
      }
    } else {
      sourcesFailed = true;
      loadError = res.error || res.message || translate('journal.load_failed');
    }
    loadingSources = false;
  }

  async function loadEntries() {
    const requestSeq = ++entriesRequestSeq;
    loading = true;
    if (!sourcesFailed) loadError = '';
    const isAudit = selectedSource === 'audit';
    const res = await api.getJournalEntries({
      source: selectedSource,
      unit: selectedSource === 'system' ? unitFilter || undefined : undefined,
      priority: selectedSource === 'system' ? priorityFilter : undefined,
      limit: isAudit ? AUDIT_PAGE_SIZE : 200,
      search: searchFilter || undefined,
      // The audit filters are only meaningful for that source; sending them
      // elsewhere is a 400 by design, so the screen does not send them.
      from: isAudit ? auditFrom || undefined : undefined,
      to: isAudit ? auditTo || undefined : undefined,
      severity: isAudit ? auditSeverity || undefined : undefined,
      actor: isAudit ? auditActor.trim() || undefined : undefined,
      action: isAudit ? auditAction.trim() || undefined : undefined,
      offset: isAudit ? auditOffset : undefined,
    });
    // A newer load started while this one was in flight: it owns the view now.
    if (requestSeq !== entriesRequestSeq) return;
    if (res.success && res.data) {
      entries = res.data;
      // The backend scans a bounded window wider than the page; when it filled
      // up under a search, older matches exist beyond it and the screen says so.
      searchTruncated = !!res.meta?.search_truncated;
      // The audit source is a table, so it knows the exact match count and the
      // pager can show "page 2 of 4" with no guessing.
      auditTotal = isAudit ? Number(res.meta?.total ?? entries.length) : 0;
    } else {
      entries = [];
      searchTruncated = false;
      auditTotal = 0;
      loadError = res.error || res.message || translate('journal.load_failed');
    }
    loading = false;
  }

  async function retryLoad() {
    await loadSources();
    await loadEntries();
  }

  function applyFilters() {
    // A new filter is a new result set: start at the first page.
    auditOffset = 0;
    actionError = '';
    if (selectedSource === 'audit' && auditFrom && auditTo && auditFrom > auditTo) {
      actionError = translate('journal.date_range_invalid');
      return;
    }
    loadEntries();
  }

  /** Clear every structured audit filter in one action. */
  function clearAuditFilters() {
    auditSeverity = '';
    auditActor = '';
    auditAction = '';
    auditFrom = '';
    auditTo = '';
    applyFilters();
  }

  /** Move the audit page. The date and actor filters stay applied. */
  function auditPage(direction: -1 | 1) {
    const next = auditOffset + direction * AUDIT_PAGE_SIZE;
    if (next < 0 || (direction === 1 && next >= auditTotal)) return;
    auditOffset = next;
    loadEntries();
  }

  /**
   * Export the current source + filters as CSV. The endpoint needs the session
   * token in a header, so this is a fetch + Blob download, not a plain link.
   */
  async function exportJournal() {
    actionError = '';
    const params = new URLSearchParams({ source: selectedSource, format: 'csv' });
    if (searchFilter.trim()) params.set('search', searchFilter.trim());
    if (selectedSource === 'system') {
      if (unitFilter.trim()) params.set('unit', unitFilter.trim());
      params.set('priority', String(priorityFilter));
    }
    if (selectedSource === 'audit') {
      if (auditFrom) params.set('from', auditFrom);
      if (auditTo) params.set('to', auditTo);
      if (auditSeverity) params.set('severity', auditSeverity);
      if (auditActor.trim()) params.set('actor', auditActor.trim());
      if (auditAction.trim()) params.set('action', auditAction.trim());
    }
    try {
      const headers: Record<string, string> = {};
      const token = localStorage.getItem('session-token');
      if (token) headers['x-session-token'] = token;
      const response = await fetch(`/api/journal/export?${params.toString()}`, { headers });
      if (!response.ok) {
        actionError = translate('journal.export_failed');
        return;
      }
      const blob = await response.blob();
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement('a');
      anchor.href = url;
      anchor.download = `homevault-journal-${selectedSource}.csv`;
      anchor.click();
      URL.revokeObjectURL(url);
    } catch {
      actionError = translate('journal.export_failed');
    }
  }

  function toggleAutoRefresh() {
    autoRefresh = !autoRefresh;
    if (autoRefresh) {
      autoRefreshInterval = setInterval(() => { loadEntries(); }, 5000);
    } else if (autoRefreshInterval) {
      clearInterval(autoRefreshInterval);
      autoRefreshInterval = null;
    }
  }

  async function confirmClearLogs() {
    clearing = true;
    actionError = '';
    const res = await api.clearJournalLogs();
    clearing = false;
    if (res.success) {
      showClearConfirm = false;
      if (selectedSource === 'app') {
        await loadEntries();
      }
    } else {
      // Keep the dialog open: closing it on a refusal is what made a rejected
      // clear look like a successful one.
      actionError = res.error || res.message || translate('journal.clear_failed');
    }
  }

  async function loadCleanupSettings() {
    const res = await api.getJournalCleanupSettings();
    if (res.success && res.data) {
      cleanupEnabled = !!res.data.auto_cleanup_enabled;
      cleanupIntervalDays = res.data.interval_days || 30;
    } else {
      actionError = res.error || res.message || translate('journal.cleanup_load_failed');
    }
  }

  async function saveCleanupSettings() {
    savingCleanupSettings = true;
    actionError = '';
    const days = Math.max(1, Math.floor(cleanupIntervalDays) || 1);
    const res = await api.updateJournalCleanupSettings({
      auto_cleanup_enabled: cleanupEnabled,
      interval_days: days,
    });
    savingCleanupSettings = false;
    if (res.success) {
      cleanupIntervalDays = days;
      showCleanupSettings = false;
    } else {
      actionError = res.error || res.message || translate('journal.cleanup_save_failed');
    }
  }

  async function copyEntry(entry: JournalEntry) {
    const line = [
      formatTimestamp(entry.timestamp),
      entry.unit || '',
      entry.priority_text || '',
      entry.pid || '',
      entry.message,
    ].filter(Boolean).join(' ');
    // Copying is a double-click / Enter action with no other visible effect,
    // so it must confirm itself (simplicity rule 5: never a silent click). A
    // refusal — the clipboard is unavailable on an insecure origin, or the
    // permission was denied — is reported too, instead of the old empty catch
    // that made a failed copy look like a working one.
    try {
      await navigator.clipboard.writeText(line);
      notifySuccess('journal.copied');
    } catch {
      notifyError(null, 'journal.copy_failed');
    }
  }
</script>

<PageLayout
  title={$t('journal.title')}
  data-testid="journal-page"
>
  {#snippet icon()}
    <IconNotes strokeWidth={1.8} />
  {/snippet}

  <!-- Page-level actions: a WindowToolbar row under the header, never inside
       it (the header bar is icon + title + window controls only).
       Both are admin-only on the wire (`DELETE /journal/clear` and
       `PUT /journal/cleanup-settings`), so a non-admin is never shown a
       control that can only answer 403 (ROADMAP 20.1). -->
  {#snippet toolbarRight()}
    {#if $isAdmin}
      <Button variant="danger" onclick={() => { actionError = ''; showClearConfirm = true; }} data-testid="journal-clear">
        <IconTrash size="14" /> {$t('journal.clear')}
      </Button>
      <Button variant="ghost" onclick={() => { actionError = ''; showCleanupSettings = true; }} data-testid="journal-settings">
        <IconSettings size="14" /> {$t('journal.cleanup_settings')}
      </Button>
    {/if}
  {/snippet}

  {#snippet toolbarLeft()}
    <div class="flex flex-wrap items-end gap-3">
      <div class="flex flex-col gap-1 text-c-sm text-muted-foreground">
        <label for="jr-source" class="font-semibold uppercase tracking-wide">{$t('journal.source')}</label>
        <select id="jr-source" class={fieldInput} bind:value={selectedSource} onchange={applyFilters} disabled={loadingSources}>
          {#each sources as s}
            <option value={s.id}>{sourceLabel(s)}</option>
          {/each}
        </select>
      </div>

      {#if selectedSource === 'system'}
        <div class="flex flex-col gap-1 text-c-sm text-muted-foreground">
          <label for="jr-unit" class="font-semibold uppercase tracking-wide">{$t('journal.unit')}</label>
          <input id="jr-unit" type="text" class={fieldInput} placeholder={$t('journal.unit_placeholder')} bind:value={unitFilter} onchange={applyFilters} />
        </div>

        <div class="flex flex-col gap-1 text-c-sm text-muted-foreground">
          <label for="jr-prio" class="font-semibold uppercase tracking-wide">{$t('journal.priority')}</label>
          <select id="jr-prio" class={fieldInput} bind:value={priorityFilter} onchange={applyFilters}>
            {#each priorityOptions as opt}
              <option value={opt.value}>{$t(opt.key)}</option>
            {/each}
          </select>
        </div>
      {/if}

      {#if selectedSource === 'audit'}
        <!-- Structured filters for the queryable audit trail (P1-18). They are
             exact-match fields, so an incident query is reproducible and
             exportable instead of relying on free text alone. -->
        <div
          class="flex flex-wrap items-end gap-3 w-full rounded-[var(--hv-radius-default)] border border-[var(--hv-shell-border-soft)] p-2.5"
          data-testid="journal-audit-filters"
        >
          <div class="flex flex-col gap-1 text-c-sm text-muted-foreground">
            <label for="jr-audit-severity" class="font-semibold uppercase tracking-wide">{$t('journal.severity')}</label>
            <select id="jr-audit-severity" class={fieldInput} bind:value={auditSeverity} onchange={applyFilters} data-testid="journal-audit-severity">
              <option value="">{$t('journal.severity_any')}</option>
              <option value="info">{$t('journal.severity_info')}</option>
              <option value="warning">{$t('journal.severity_warning')}</option>
            </select>
          </div>

          <div class="flex flex-col gap-1 text-c-sm text-muted-foreground">
            <label for="jr-audit-actor" class="font-semibold uppercase tracking-wide">{$t('journal.actor')}</label>
            <input id="jr-audit-actor" type="text" class={fieldInput} placeholder={$t('journal.actor_placeholder')} bind:value={auditActor} onchange={applyFilters} data-testid="journal-audit-actor" />
          </div>

          <div class="flex flex-col gap-1 text-c-sm text-muted-foreground">
            <label for="jr-audit-action" class="font-semibold uppercase tracking-wide">{$t('journal.action')}</label>
            <input id="jr-audit-action" type="text" class={fieldInput} placeholder={$t('journal.action_placeholder')} bind:value={auditAction} onchange={applyFilters} data-testid="journal-audit-action" />
          </div>

          <div class="flex flex-col gap-1 text-c-sm text-muted-foreground">
            <label for="jr-audit-from" class="font-semibold uppercase tracking-wide">{$t('journal.date_from')}</label>
            <input id="jr-audit-from" type="date" class={cn(fieldInput, 'min-w-[140px]')} bind:value={auditFrom} max={auditTo || undefined} onchange={applyFilters} data-testid="journal-audit-from" />
          </div>

          <div class="flex flex-col gap-1 text-c-sm text-muted-foreground">
            <label for="jr-audit-to" class="font-semibold uppercase tracking-wide">{$t('journal.date_to')}</label>
            <input id="jr-audit-to" type="date" class={cn(fieldInput, 'min-w-[140px]')} bind:value={auditTo} min={auditFrom || undefined} onchange={applyFilters} data-testid="journal-audit-to" />
          </div>

          <Button variant="ghost" onclick={clearAuditFilters} data-testid="journal-audit-clear">
            {$t('journal.clear_filters')}
          </Button>
          <p class="w-full m-0 text-c-xs text-muted-foreground">{$t('journal.source_audit_hint')}</p>
        </div>
      {/if}

      <div class="flex flex-col gap-1 text-c-sm text-muted-foreground min-w-[200px] flex-1">
        <label for="jr-search" class="font-semibold uppercase tracking-wide"><IconSearch size="14" /></label>
        <input id="jr-search" type="text" class={cn(fieldInput, 'w-full')} placeholder={$t('journal.search_placeholder')} bind:value={searchFilter} onkeydown={(e) => e.key === 'Enter' && applyFilters()} />
      </div>

      <!-- Auto-refresh belongs with the filters it re-runs. -->
      <label data-testid="journal-autorefresh" class="flex items-center gap-1.5 pb-2 text-c-base text-foreground cursor-pointer">
        <input type="checkbox" class="accent-[var(--hv-primary)]" checked={autoRefresh} onchange={toggleAutoRefresh} />
        {$t('journal.auto_refresh')}
      </label>

      <Button variant="primary" onclick={applyFilters} data-testid="journal-apply">
        <IconFilter size="14" /> {$t('journal.apply')}
      </Button>

      <Button variant="secondary" onclick={exportJournal} data-testid="journal-export">
        <IconDownload size="14" /> {$t('journal.export')}
      </Button>
    </div>
  {/snippet}

  {#if actionError}
    <div class="pb-2" data-testid="journal-action-error">
      <Alert variant="error" dismissible ondismiss={() => (actionError = '')}>{actionError}</Alert>
    </div>
  {/if}

  {#if loading}
    <div data-testid="journal-loading" class="flex flex-col" role="status">
      <span class="sr-only">{$t('journal.loading')}</span>
      {#each Array(6) as _, i}
        <div class="flex flex-col gap-1.5 border-b border-[var(--hv-shell-border-soft)] px-2.5 py-2" aria-hidden="true">
          <span class="hv-skeleton-text block" style="width: {35 + ((i * 31) % 40)}%"></span>
          <span class="hv-skeleton-text block" style="width: {55 + ((i * 17) % 30)}%"></span>
        </div>
      {/each}
    </div>
  {:else if loadError}
    <!-- A failed read is not an empty log: say what failed and offer the
         retry, instead of the empty state (ROADMAP 20's "failed load
         rendered as the empty state"). -->
    <div data-testid="journal-error" class="flex flex-col items-start gap-3 py-6">
      <Alert variant="error">{loadError}</Alert>
      <Button variant="secondary" onclick={retryLoad} data-testid="journal-retry">
        {$t('journal.retry')}
      </Button>
    </div>
  {:else if entries.length === 0}
    <!-- Two different "nothing here" states. A plain empty list really means
         nothing matched, but a *truncated* search only examined a bounded
         window (ROADMAP 20.2): saying "no log entries match" would claim
         more than the read can know, so the honest sentence names the window. -->
    {#if searchTruncated}
      <div data-testid="journal-empty" class="flex flex-col items-start gap-3 py-8">
        <Alert variant="warning">{$t('journal.empty_truncated')}</Alert>
      </div>
    {:else}
      <div data-testid="journal-empty" class="py-8 text-center text-muted-foreground">{$t('journal.empty')}</div>
    {/if}
  {:else}
    {#if searchTruncated}
      <div class="pb-2" data-testid="journal-search-truncated">
        <Alert variant="warning">{$t('journal.search_truncated')}</Alert>
      </div>
    {/if}
    <div data-testid="journal-list" class="flex flex-col">
      {#each entries as entry, i (i + '-' + entry.timestamp + '-' + entry.message.slice(0, 20) + '-' + entry.pid)}
        <div
          data-testid="journal-entry"
          class={cn(
            'flex flex-col gap-0.5 px-2.5 py-1.5 border-l-[3px] border-b border-[var(--hv-shell-border-soft)] cursor-pointer transition-colors hover:bg-[var(--hv-subtle-hover)] overflow-x-auto',
            PRIO_BORDER[priorityClass(entry)],
          )}
          role="button"
          tabindex="0"
          ondblclick={() => copyEntry(entry)}
          onkeydown={(e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); copyEntry(entry); } }}
        >
          <div class="flex flex-wrap gap-2 text-c-xs text-muted-foreground">
            {#if entry.timestamp}<span>{formatTimestamp(entry.timestamp)}</span>{/if}
            {#if entry.unit}<span>{entry.unit}</span>{/if}
            {#if entry.priority_text}<span class="uppercase font-bold">{entry.priority_text}</span>{/if}
            {#if entry.pid}<span>pid {entry.pid}</span>{/if}
            {#if entry.actor}<span data-testid="journal-entry-actor">{$t('journal.actor')}: {entry.actor}</span>{/if}
            {#if entry.target}<span data-testid="journal-entry-target">{$t('journal.target')}: {entry.target}</span>{/if}
            {#if entry.client_ip}<span data-testid="journal-entry-client">{entry.client_ip}</span>{/if}
          </div>
          <div class="whitespace-pre-wrap break-words text-foreground font-[family-name:var(--hv-font-mono)] text-c-base">{entry.message}</div>
        </div>
      {/each}
    </div>
  {/if}

  {#snippet footer()}
    <div class="flex flex-wrap items-center justify-between gap-3 w-full" data-testid="journal-footer">
      <span data-testid="journal-foot" class="text-c-sm text-muted-foreground">
        {#if selectedSource === 'audit' && auditTotal > 0}
          {translate('journal.entries_of_total', {
            shown: String(entries.length),
            total: String(auditTotal)
          })}
        {:else}
          {entries.length} {$t('journal.entries_shown')}
        {/if}
      </span>
      {#if selectedSource === 'audit' && auditTotal > AUDIT_PAGE_SIZE}
        <div class="flex items-center gap-2">
          <Button
            variant="ghost"
            onclick={() => auditPage(-1)}
            disabled={auditOffset === 0 || loading}
            data-testid="journal-page-prev"
          >
            {$t('journal.page_prev')}
          </Button>
          <span class="text-c-sm text-muted-foreground" data-testid="journal-page-position">
            {translate('journal.page_of', {
              page: String(Math.floor(auditOffset / AUDIT_PAGE_SIZE) + 1),
              pages: String(Math.ceil(auditTotal / AUDIT_PAGE_SIZE))
            })}
          </span>
          <Button
            variant="ghost"
            onclick={() => auditPage(1)}
            disabled={auditOffset + AUDIT_PAGE_SIZE >= auditTotal || loading}
            data-testid="journal-page-next"
          >
            {$t('journal.page_next')}
          </Button>
        </div>
      {/if}
    </div>
  {/snippet}
</PageLayout>

<Modal open={showClearConfirm} title={$t('journal.clear_confirm_title')} size="sm" onclose={() => (showClearConfirm = false)}>
  {#snippet icon()}
    <IconAlertTriangle size="28" strokeWidth={1.8} />
  {/snippet}
  {#snippet children()}
    <div class="flex flex-col gap-3">
      {#if actionError}
        <div data-testid="journal-clear-error"><Alert variant="error">{actionError}</Alert></div>
      {/if}
      <p class="m-0 text-center text-[var(--hv-text-secondary)] text-c-md leading-relaxed">{$t('journal.clear_confirm_message')}</p>
    </div>
  {/snippet}
  {#snippet footer()}
    <Button variant="secondary" onclick={() => (showClearConfirm = false)} disabled={clearing}>
      {$t('journal.clear_cancel')}
    </Button>
    <Button variant="danger" onclick={confirmClearLogs} loading={clearing}>
      <IconTrash size="16" /> {$t('journal.clear_confirm_button')}
    </Button>
  {/snippet}
</Modal>

<Modal open={showCleanupSettings} title={$t('journal.cleanup_settings')} size="sm" onclose={() => (showCleanupSettings = false)}>
  {#snippet icon()}
    <IconSettings size="24" strokeWidth={1.8} />
  {/snippet}
  {#snippet children()}
    <div class="flex flex-col gap-3">
      {#if actionError}
        <div data-testid="journal-cleanup-error"><Alert variant="error">{actionError}</Alert></div>
      {/if}
      <label data-testid="journal-cleanup-toggle" class="flex items-center gap-2 text-c-md text-foreground cursor-pointer">
        <input type="checkbox" class="accent-[var(--hv-primary)]" bind:checked={cleanupEnabled} />
        {$t('journal.cleanup_enable')}
      </label>
      <p class="m-0 text-c-base text-[var(--hv-text-secondary)] leading-relaxed">{$t('journal.cleanup_hint')}</p>
      <div class="flex items-center gap-2 text-c-md text-foreground">
        <label for="jr-cleanup-days">{$t('journal.cleanup_interval')}</label>
        <input
          id="jr-cleanup-days"
          type="number"
          min="1"
          step="1"
          class="w-[70px] bg-[var(--hv-shell-border-soft)] border border-[var(--hv-shell-border)] text-foreground rounded-[var(--hv-radius-default)] px-2 py-1 text-c-base disabled:opacity-50"
          bind:value={cleanupIntervalDays}
          disabled={!cleanupEnabled}
        />
        <span>{$t('journal.cleanup_days_suffix')}</span>
      </div>
    </div>
  {/snippet}
  {#snippet footer()}
    <Button variant="secondary" onclick={() => (showCleanupSettings = false)} disabled={savingCleanupSettings}>
      {$t('journal.clear_cancel')}
    </Button>
    <Button variant="primary" onclick={saveCleanupSettings} loading={savingCleanupSettings}>
      {$t('journal.cleanup_save')}
    </Button>
  {/snippet}
</Modal>