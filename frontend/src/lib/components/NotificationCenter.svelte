<!-- ========================================================================
     File          : NotificationCenter.svelte
     Author        : Nicolas Le Roux
     Created       : 28/09/2026
     Last modified : 19/10/2026 by Nicolas Le Roux
     Version       : 1.0.0

     Description:
       The bell panel: lists system notifications with relative timestamps
       (locale-aware), read/unread state, per-item dismiss and mark-all, and
       a live badge fed by the notifications store (30 s poll + SSE push).
       The canonical surface for system events; toasts are only ephemeral
       action feedback.

     Dependencies:
       - svelte (>= 5), date-fns, $lib/icons/lucide,
         stores/notifications, stores/i18n

     Usage:
       Mounted by the desktop shell's topbar bell.
     ======================================================================== -->
<script lang="ts">
  import { notificationsStore, type Notification } from '$lib/stores/notifications';
  import { api } from '$lib/services/api';
  import { formatDistanceToNow } from 'date-fns';
  import { fr, de, es, enUS } from 'date-fns/locale';
  import { toast } from 'svelte-sonner';
  import { IconCheck, IconX, IconArrowRight } from '$lib/icons/lucide';
  import { Icon } from '$lib/components/theme';
  import NotificationBellIcon from '$lib/components/shared/NotificationBellIcon.svelte';
  import { t, languageStore } from '$lib/stores/i18n';
  import { isAdmin } from '$lib/stores/auth';
  import { get } from 'svelte/store';
  import { fade } from 'svelte/transition';

  /** date-fns locale matching the active UI language (English fallback). */
  const DATE_LOCALES: Record<string, typeof enUS> = { fr, de, es, en: enUS };
  $: dateLocale = DATE_LOCALES[$languageStore] ?? enUS;

  /** Whether the notification panel is currently visible */
  export let isOpen = false;

  /**
   * Called after a mutation that empties or reshapes the feed (clear-all,
   * mark-all) so the panel resets its pagination window from the server
   * instead of guessing. Wired to Desktop.svelte's 30s poll loader.
   */
  export let onRefresh: () => Promise<void> | void = () => {};
  /** Closes the panel (the caller owns the topbar state). */
  export let onClose: () => void = () => {};

  /**
   * Persistent-centre filters. The panel is not just a toast list — it keeps
   * the full server-side history, so it needs the same affordances as any
   * inbox: severity, unread-only and a text search.
   */
  let severityFilter: 'all' | 'info' | 'warning' | 'error' = 'all';
  let unreadOnly = false;
  let query = '';

  const SEVERITY_FILTERS: Array<{ id: 'all' | 'info' | 'warning' | 'error'; label: string }> = [
    { id: 'all', label: 'notifications.filter_all' },
    { id: 'info', label: 'notifications.filter_info' },
    { id: 'warning', label: 'notifications.filter_warning' },
    { id: 'error', label: 'notifications.filter_error' },
  ];

  /** The list after applying severity / unread / search filters. */
  $: filteredNotifications = $notificationsStore.notifications.filter((n) => {
    if (unreadOnly && n.read) return false;
    if (severityFilter !== 'all' && n.type !== severityFilter) return false;
    if (query.trim()) {
      const q = query.trim().toLowerCase();
      if (!n.title.toLowerCase().includes(q) && !n.message.toLowerCase().includes(q)) {
        return false;
      }
    }
    return true;
  });

  function getTypeColor(type: Notification['type']): string {
    switch (type) {
      case 'success': return 'var(--hv-success)';
      case 'error': return 'var(--hv-error)';
      case 'warning': return 'var(--hv-warning)';
      default: return 'var(--hv-primary)';
    }
  }

  /** Read highlight on the light panel — severity is carried by the left
     border and the icon colour, so the unread fill is a uniform, slightly
     raised white tint (matching the light solid shells). */
  function getTypeBg(_type: Notification['type']): string {
    return 'var(--hv-primary-selected-bg)';
  }

  function getTypeIcon(type: Notification['type']): string {
    switch (type) {
      case 'success': return 'circle-check';
      case 'error': return 'circle-alert';
      case 'warning': return 'triangle-alert';
      default: return 'info';
    }
  }

  /**
   * Mutations are awaited and checked (ROADMAP 21.3): the old code fired the
   * request and updated the store optimistically, so a failure looked like a
   * success until the next 30s poll. The store now changes only after the
   * server confirms, and a failure surfaces as a toast.
   */
  async function handleMarkAsRead(id: string) {
    const res = await api.markNotificationRead(id);
    if (res.success) {
      notificationsStore.markAsRead(id);
    } else {
      toast.error($t('notifications.action_failed'));
    }
  }

  async function handleRemove(id: string) {
    const res = await api.deleteNotification(id);
    if (res.success) {
      notificationsStore.remove(id);
    } else {
      toast.error($t('notifications.action_failed'));
    }
  }

  async function handleMarkAllAsRead() {
    const res = await api.markAllNotificationsRead();
    if (res.success) {
      notificationsStore.markAllAsRead();
    } else {
      toast.error($t('notifications.action_failed'));
    }
  }

  /** One awaited bulk call instead of N unawaited DELETEs (ROADMAP 21.3). */
  async function handleClearAll() {
    const res = await api.clearNotifications();
    if (res.success) {
      notificationsStore.clear();
      await onRefresh();
    } else {
      toast.error($t('notifications.action_failed'));
    }
  }

  /** Opens the screen a notification points at (`app:<id>`) and closes the
   *  panel. Marking it read first keeps the badge truthful after the jump. */
  function handleOpen(notification: Notification) {
    if (!notification.link) return;
    if (!notification.read) handleMarkAsRead(notification.id);
    const id = notification.link.startsWith('app:')
      ? notification.link.slice(4)
      : notification.link;
    window.dispatchEvent(new CustomEvent('hv-open-app', { detail: { id } }));
    onClose();
  }

  /** Loads the next older page and appends it below the current window. */
  async function handleLoadOlder() {
    const state = get(notificationsStore);
    if (state.loadingOlder || !state.hasMore) return;
    notificationsStore.setLoadingOlder(true);
    // `offset` is the first row of the loaded window; `notifications.length`
    // grows by 50 per page but also by live pushes, so adding it skipped rows.
    const res = await api.getNotifications(50, state.offset + 50);
    if (res.success && res.data) {
      notificationsStore.appendFromServer(res.data);
    } else {
      notificationsStore.setLoadingOlder(false);
      toast.error($t('notifications.action_failed'));
    }
  }
</script>

{#if isOpen}
  <!-- svelte-ignore a11y_no_static_element_interactions a11y_click_events_have_key_events -->
  <!-- Same guard as the other two topbar popovers (`.hv-net-dropdown` and
       `.hv-user-dropdown` in Desktop.svelte): without it every click inside
       this panel bubbles to the shell's global `svelte:window onclick`, which
       closes all topbar panels — so a severity chip, the search field or a
       mark-as-read button dismissed the panel it lives in (E2E 16.2). -->
  <div class="notifications-panel hv-topbar-panel" onclick={(e) => e.stopPropagation()}>
    <div class="panel-header">
      <h3>{$t('notifications.title')}</h3>
      <div class="header-actions">
        {#if $notificationsStore.unreadCount > 0}
          <button class="action-link" onclick={handleMarkAllAsRead}>
            {$t('notifications.mark_all_read')}
          </button>
        {/if}
        {#if $isAdmin && $notificationsStore.notifications.length > 0}
          <button class="action-link" onclick={handleClearAll}>
            {$t('notifications.clear_all')}
          </button>
        {/if}
      </div>
    </div>

    <div class="panel-content">
      <div class="center-filters">
        <div class="severity-filters" role="group" aria-label={$t('notifications.filter_severity')}>
          {#each SEVERITY_FILTERS as f (f.id)}
            <button
              type="button"
              class="severity-chip"
              class:active={severityFilter === f.id}
              aria-pressed={severityFilter === f.id}
              onclick={() => (severityFilter = f.id)}
            >
              {$t(f.label)}
            </button>
          {/each}
        </div>
        <div class="center-filters-row">
          <input
            type="search"
            class="center-search"
            bind:value={query}
            placeholder={$t('notifications.search_placeholder')}
            aria-label={$t('notifications.search_placeholder')}
          />
          <label class="unread-toggle">
            <input type="checkbox" bind:checked={unreadOnly} />
            <span>{$t('notifications.unread_only')}</span>
          </label>
        </div>
      </div>

      {#if $notificationsStore.notifications.length === 0}
        <div class="empty-state">
          <NotificationBellIcon size={48} strokeWidth={1.8} />
          <p>{$t('notifications.empty')}</p>
        </div>
      {:else if filteredNotifications.length === 0}
        <div class="empty-state" data-testid="notifications-no-match">
          <p>{$t('notifications.no_match')}</p>
        </div>
      {:else}
        {#each filteredNotifications as notification (notification.id)}
          <div
            class="notification-item"
            class:unread={!notification.read}
            style="border-left-color: {getTypeColor(notification.type)}; background: {notification.read ? 'var(--hv-shell-card)' : getTypeBg(notification.type)};"
            transition:fade={{ duration: 150 }}
          >
            <div class="notification-icon" style="color: {getTypeColor(notification.type)};">
              <Icon name={getTypeIcon(notification.type)} size={20} />
            </div>
            <div class="notification-content">
              <div class="notification-title">{notification.title}</div>
              <div class="notification-message">{notification.message}</div>
              <div class="notification-time">
                {formatDistanceToNow(notification.timestamp, { addSuffix: true, locale: dateLocale })}
              </div>
            </div>
            <div class="notification-actions">
              {#if notification.link}
                <button
                  class="icon-btn hv-ic"
                  onclick={() => handleOpen(notification)}
                  title={$t('notifications.open')}
                  aria-label={$t('notifications.open')}
                  data-testid="notification-open"
                >
                  <IconArrowRight size={18} strokeWidth={1.8} />
                </button>
              {/if}
              {#if !notification.read}
                <button
                  class="icon-btn hv-ic"
                  onclick={() => handleMarkAsRead(notification.id)}
                  title={$t('notifications.mark_read')}
                  aria-label={$t('notifications.mark_read')}
                >
                  <IconCheck size={18} strokeWidth={1.8} />
                </button>
              {/if}
              {#if $isAdmin}
                <button
                  class="icon-btn hv-ic"
                  onclick={() => handleRemove(notification.id)}
                  title={$t('common.delete')}
                  aria-label={$t('common.delete')}
                >
                  <IconX size={18} strokeWidth={1.8} />
                </button>
              {/if}
            </div>
          </div>
        {/each}
        {#if $notificationsStore.hasMore}
          <button
            type="button"
            class="load-older"
            onclick={handleLoadOlder}
            disabled={$notificationsStore.loadingOlder}
          >
            {#if $notificationsStore.loadingOlder}
              {$t('notifications.loading_older')}
            {:else}
              {$t('notifications.load_older')}
            {/if}
          </button>
        {/if}
      {/if}
    </div>
  </div>
{/if}

<style>
  .notifications-panel {
    /* Placement, width clamp, and the whole solid-white card chrome
       (background, border, blur, shadow, radius, entrance animation) come
       from the shared `.hv-topbar-panel` class (theme/components.css) — this
       rule only owns what is specific to a scrollable list panel. */
    max-height: 560px;
    display: flex;
    flex-direction: column;
  }

  .panel-header {
    padding: var(--hv-space-3) var(--hv-space-3) var(--hv-space-3) var(--hv-space-6);
    background: var(--hv-shell-fill);
    border-bottom: 1px solid var(--hv-shell-border-soft);
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: var(--hv-space-3);
  }

  /* Panel-title step (15px) — the same as a window title, a settings card and
     the account menu's name. It was `--hv-font-size-lg` (17px, the *section*
     step), which made the popover's heading louder than the panel it titles. */
  .panel-header h3 {
    font-size: var(--hv-text-md);
    font-weight: var(--hv-font-weight-semibold);
    color: var(--hv-shell-text-strong);
    margin: 0;
    flex: 1;
  }

  .header-actions {
    display: flex;
    gap: var(--hv-space-2);
    flex-shrink: 0;
  }

  .action-link {
    min-height: var(--hv-touch-target-min);
    padding: 0 var(--hv-space-4);
    background: var(--hv-shell-fill);
    border: 1px solid var(--hv-shell-border);
    border-radius: var(--hv-radius-control);
    color: var(--hv-shell-text-strong);
    font-family: var(--hv-font-family);
    font-size: var(--hv-text-base);
    font-weight: var(--hv-font-weight-semibold);
    cursor: pointer;
    transition: background 150ms;
  }

  .action-link:hover {
    background: var(--hv-shell-border-soft);
  }

  .action-link:focus-visible {
    outline: none;
    box-shadow: var(--hv-focus-ring);
  }

  .panel-content {
    flex: 1;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: var(--hv-space-2-5);
    padding: 16px;
  }

  .empty-state {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    padding: var(--hv-space-14) var(--hv-space-5);
    color: var(--hv-shell-text-2);
  }

  .center-filters {
    display: flex;
    flex-direction: column;
    gap: var(--hv-space-2);
    padding-bottom: var(--hv-space-2);
    border-bottom: 1px solid var(--hv-shell-border-soft);
  }

  .severity-filters {
    display: flex;
    flex-wrap: wrap;
    gap: var(--hv-space-1-5);
  }

  /* Chip buttons are real buttons at the 44px shared hit-target minimum so
     they stay reachable with touch/pen/keyboard, not just a mouse. */
  .severity-chip {
    min-height: var(--hv-touch-target-min);
    padding: 0 var(--hv-space-3);
    background: transparent;
    border: 1px solid var(--hv-shell-border);
    border-radius: var(--hv-radius-full);
    color: var(--hv-shell-text-2);
    font-size: var(--hv-font-size-sm);
    font-weight: var(--hv-font-weight-semibold);
    cursor: pointer;
  }

  .severity-chip:hover {
    background: var(--hv-shell-border-soft);
    color: var(--hv-shell-text-strong);
  }

  .severity-chip.active {
    background: var(--hv-primary);
    border-color: var(--hv-primary);
    color: var(--hv-on-primary);
  }

  .severity-chip:focus-visible {
    outline: none;
    box-shadow: var(--hv-focus-ring);
  }

  .center-filters-row {
    display: flex;
    align-items: center;
    gap: var(--hv-space-2);
    flex-wrap: wrap;
  }

  .center-search {
    flex: 1;
    min-width: 8rem;
    min-height: var(--hv-touch-target-min);
    padding: 0 var(--hv-space-3);
    background: var(--hv-shell-fill);
    border: 1px solid var(--hv-shell-border);
    border-radius: var(--hv-radius-control);
    color: var(--hv-shell-text-strong);
    /* Form-field text is the body step (13px), like every other input on the
       theme — this one sat one rung lower at 12px. */
    font-family: var(--hv-font-family);
    font-size: var(--hv-text-base);
  }

  .center-search:focus-visible {
    outline: none;
    box-shadow: var(--hv-focus-ring);
  }

  .unread-toggle {
    display: inline-flex;
    align-items: center;
    gap: var(--hv-space-1-5);
    min-height: var(--hv-touch-target-min);
    color: var(--hv-shell-text-2);
    font-size: var(--hv-text-base);
    cursor: pointer;
  }

  .empty-state :global(svg) {
    color: var(--hv-shell-border-strong);
    margin-bottom: var(--hv-space-3);
  }

  .load-older {
    min-height: var(--hv-touch-target-min);
    padding: 0 var(--hv-space-4);
    background: transparent;
    border: 1px solid var(--hv-shell-border);
    border-radius: var(--hv-radius-control);
    color: var(--hv-shell-text-2);
    font-family: var(--hv-font-family);
    font-size: var(--hv-text-base);
    font-weight: var(--hv-font-weight-semibold);
    cursor: pointer;
    transition: background 150ms;
  }

  .load-older:hover:not(:disabled) {
    background: var(--hv-shell-border-soft);
    color: var(--hv-shell-text-strong);
  }

  .load-older:disabled {
    cursor: default;
    opacity: 0.6;
  }

  .load-older:focus-visible {
    outline: none;
    box-shadow: var(--hv-focus-ring);
  }

  .notification-item {
    display: flex;
    gap: var(--hv-space-3);
    padding: var(--hv-space-4);
    border-radius: var(--hv-radius-2xl);
    border-left: 4px solid transparent;
    transition: background 150ms, border-left-color 150ms;
  }

  .notification-item:not(.unread):hover {
    background: var(--hv-shell-border-soft) !important;
  }

  .notification-item.unread .notification-title {
    font-weight: var(--hv-font-weight-bold);
  }

  .notification-icon {
    flex-shrink: 0;
  }

  .notification-content {
    flex: 1;
    min-width: 0;
  }

  .notification-title {
    font-size: var(--hv-font-size-base);
    font-weight: var(--hv-font-weight-semibold);
    color: var(--hv-shell-text-strong);
    margin-bottom: var(--hv-space-1);
  }

  .notification-message {
    font-size: var(--hv-font-size-sm);
    color: var(--hv-shell-text-2);
    margin-bottom: var(--hv-space-1);
    word-wrap: break-word;
  }

  .notification-time {
    font-size: var(--hv-font-size-xs);
    color: var(--hv-shell-text-3);
  }

  .notification-actions {
    display: flex;
    gap: var(--hv-space-1);
    flex-shrink: 0;
  }

  .icon-btn {
    width: 28px;
    height: 28px;
    display: flex;
    align-items: center;
    justify-content: center;
    background: transparent;
    border: none;
    border-radius: var(--hv-radius-control);
    color: var(--hv-shell-text-2);
    cursor: pointer;
    transition:
      color var(--hv-transition-fast) var(--hv-ease-default),
      background-color var(--hv-transition-fast) var(--hv-ease-default);
  }

  .icon-btn:hover {
    background: var(--hv-shell-border);
    color: var(--hv-shell-text-strong);
  }
</style>
