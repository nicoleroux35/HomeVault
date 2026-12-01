<!-- ========================================================================
     File          : Explorer.svelte
     Author        : Nicolas Le Roux
     Created       : 28/09/2026
     Last modified : 13/10/2026 by Nicolas Le Roux
     Version       : 1.0.0

     Description:
     The File Explorer app: browse/search within the user's allowed roots,
     create/rename/delete/copy/move, uploads (multipart + resumable chunks),
     downloads via tickets, previews and thumbnails, archive extract/compress,
     trash with restore/purge, share-by-link, and per-folder permissions —
     with the a11y row-activation helpers and confirm dialogs.

     Dependencies:
       - svelte (>= 5), theme primitives, app/ composites, utils
         (confirmDialog, activateOnEnterOrSpace), $lib/services/api

     Usage:
     Opened as a desktop window app.
     ======================================================================== -->
<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { Icon, Button, Modal } from '$lib/components/theme';
  import { PageLayout, ConfirmDialog } from '$lib/components/app';
  import { createConfirmState } from '$lib/utils/confirmDialog.svelte';
  import { notifyError, notifySuccess } from '$lib/utils/notify';
  import { activateOnEnterOrSpace } from '$lib/utils/activateOnEnterOrSpace';
  import WindowSidebarItem from '$lib/components/desktop/WindowSidebarItem.svelte';
  import WindowSidebarSection from '$lib/components/desktop/WindowSidebarSection.svelte';
  import { cn } from '$lib/utils.js';
  import { api } from '$lib/services/api';
  import WindowHeader from '$lib/components/desktop/WindowHeader.svelte';
  import { t, translate, languageStore } from '$lib/stores/i18n';
  import { transferDetailLine } from '$lib/utils/transferFormat';
  import { isGoneFailure } from '$lib/utils/listingFailure';
  import { explorerShareIntent } from '$lib/stores/explorerShareIntent';
  import { explorerIntent } from '$lib/stores/explorerIntent';
  import { get } from 'svelte/store';
  import FolderPicker from '$lib/components/theme/FolderPicker.svelte';
  import { IconAlertCircle, IconArchive, IconArrowBackUp, IconArrowUp, IconBolt, IconClock, IconCloud, IconCloudCheck, IconCloudUpload, IconCopy, IconDatabase, IconDownload, IconHistory, IconInbox, IconPlayerEject, IconPencil, IconEye, IconFileZip, IconFolderMinus, IconFolderOpen, IconFolderPlus, IconLink, IconServer, IconHome, IconLayoutGrid, IconList, IconLoader, IconLock, IconPlus, IconRefresh, IconSearch, IconShare, IconShield, IconShieldCheckered, IconStar, IconStarFilled, IconTag, IconTrash, IconUpload, IconUsb, IconX, IconArrowsExchange, IconNetwork } from '$lib/icons/lucide';
  import ShareLinkModal from '$lib/components/explorer/ShareLinkModal.svelte';
  import FileRequestModal from '$lib/components/explorer/FileRequestModal.svelte';
  import TransferTray from '$lib/components/explorer/TransferTray.svelte';
  import ExplorerWidget from '$lib/components/explorer/ExplorerWidget.svelte';
  import IsoMountPanel from '$lib/components/explorer/IsoMountPanel.svelte';
  import RemoteMountPanel from '$lib/components/explorer/RemoteMountPanel.svelte';

  interface FileEntry {
    name: string;
    path: string;
    is_directory: boolean;
    size_bytes: number;
    modified: string;
    permissions: string;
    owner: string;
    filesystem: string | null;
  }

  interface DirectoryListing {
    path: string;
    parent: string | null;
    entries: FileEntry[];
    total_size: number;
    file_count: number;
    directory_count: number;
    // The caller's effective grant on this directory (`deny`/`read`/`write`/
    // `full`) and the share's advanced restrictions. The server enforces both;
    // the UI mirrors them so it never offers an action that will be refused.
    permission: 'deny' | 'read' | 'write' | 'full';
    restrictions: {
      disable_browsing: boolean;
      disable_modification: boolean;
      disable_download: boolean;
    };
    // Set by the backend when the directory held more than 10,000 items and
    // only the first 10,000 (dirs first, then alphabetical) were returned.
    truncated?: boolean;
  }

  interface DiskInfo {
    name: string;
    path: string;
    mount_point: string;
    filesystem: string;
    size_bytes: number;
    used_bytes: number;
    category: string;
  }

  interface StorageDisk {
    name: string;
    device: string;
    // Backend's DiskInfo serializes this field as "size", not "size_bytes"
    // (src/disk.rs has #[serde(rename = "size")]) — mismatched here before,
    // which silently rendered every physical disk's size as "NaN undefined".
    size: number;
    vendor: string;
    model: string;
    role: string;
    connection_type: string;
    mount_point?: string;
  }

  let listing = $state<DirectoryListing | null>(null);
  let loading = $state(true);
  let error = $state('');
  let currentPath = $state('/');
  let selected = $state<Set<string>>(new Set());
  let lastSelectedIndex = -1;
  let view = $state<'list' | 'grid'>('list');
  let sortBy = $state<'name' | 'size' | 'modified'>('name');
  let sortDir = $state<'asc' | 'desc'>('asc');
  let disks = $state<{
    system: DiskInfo[];
    internal: DiskInfo[];
    raid: DiskInfo[];
    external: DiskInfo[];
    cloud: DiskInfo[];
    network: DiskInfo[];
  } | null>(null);
  let storageDisks = $state<StorageDisk[]>([]);
  let showNewFolder = $state(false);
  let showRename = $state(false);
  let showPermissions = $state(false);
  let showPreview = $state(false);
  let newFolderName = $state('');
  let renameName = $state('');
  let renameTarget = $state<FileEntry | null>(null);
  let chmodMode = $state('');
  let chmodTarget = $state<FileEntry | null>(null);
  /** Reading the real mode is an API call; the Apply button stays disabled
   *  until it answers, so a dialog can never submit a guessed octal value. */
  let chmodLoading = $state(false);
  /** Inline refusal inside the chmod dialog (the name dialogs compute theirs
   *  live from the field, so a disabled button always explains itself). */
  let chmodError = $state('');
  let previewContent = $state<{ name: string; content: string; is_truncated: boolean; size_bytes: number; mime_type: string; path: string; previewable: boolean } | null>(null);
  let uploading = $state(false);
  let uploadProgress = $state(0);
  /** Uploaded / total bytes of the file being uploaded, for the
   *  "45.3 MB / 128.7 MB" line under the window's progress bar (HV-UX-02). */
  let uploadLoaded = $state(0);
  let uploadTotal = $state(0);
  // Transfer tray (HV-UX-01): a badge on the toolbar button, refreshed from
  // the same endpoint the tray polls. Paused while the tray is open so the two
  // never double-poll the server.
  let showTransfers = $state(false);
  let transferCount = $state(0);
  let transferTimer: ReturnType<typeof setTimeout> | undefined;
  let searchQuery = $state('');
  let searchResults = $state<FileEntry[] | null>(null);
  let searching = $state(false);
  let searchDebounceTimer: ReturnType<typeof setTimeout> | null = null;
  // Directory-scoped thumbnail ticket (see `api.getThumbnailTicket`) — lets
  // `<img>` thumbnails authenticate without the session token in the URL.
  let thumbnailTicket = $state('');
  let fileInputEl: HTMLInputElement | null = $state(null);
  let folderPickerAction = $state<'copy' | 'move' | 'extract' | null>(null);
  let extractTarget = $state<FileEntry | null>(null);

  // Labelled sidebar roots ("My files", "Shares", …) + real-time filesystem watcher.
  let roots = $state<{ path: string; kind: string; name: string; permission: string }[]>([]);
  let watchEventSource: EventSource | null = null;
  let watchTicket = '';

  // Pinned folders (sidebar "Favorites"), synced server-side.
  let favorites = $state<{ path: string; label: string }[]>([]);
  let tags = $state<{ path: string; tag: string }[]>([]);
  let tagInput = $state('');
  // The account's tags are listed by default — tagging a file and seeing
  // nothing in the sidebar reads as "the tag did not take". Narrowing to the
  // folder you are standing in is the opt-in, not the other way round.
  let onlyThisFolder = $state(false);

  // Recently opened locations (sidebar "Recents"), synced server-side.
  let recents = $state<{ path: string; label: string }[]>([]);

  // Fuzzy (subsequence) search toggle next to the search box.
  let fuzzySearch = $state(false);

  // Whether the current session may format drives (admin-only endpoint).
  let isAdmin = $state(false);

  // Read-only browsing of a past ZFS snapshot ("time travel").
  let snapshots = $state<{ name: string; created: string; browse_path: string }[]>([]);
  let showSnapshots = $state(false);
  let snapshotsLoading = $state(false);
  let snapshotMode = $state(false);
  /** The live path we were looking at before entering a snapshot. */
  let snapshotLivePath = $state('');

  // Inline text/code editor (inside the preview modal).
  let editing = $state(false);
  let editContent = $state('');
  let editSaving = $state(false);
  let editError = $state('');
  // True once the user has typed in the editor since the last save — gates
  // closing the preview so unsaved edits are never silently discarded.
  let editDirty = $state(false);
  let showDiscardConfirm = $state(false);

  // "Share by link" modal (file rows).
  let showShareLink = $state(false);
  let shareLinkTarget = $state<FileEntry | null>(null);

  // "Request files" modal (folder rows): a public upload link.
  let showFileRequest = $state(false);
  let fileRequestTarget = $state<FileEntry | null>(null);

  // Copy/move/upload collision prompt (Replace / Keep both / Skip).
  let collisionPrompt = $state<{ name: string } | null>(null);
  let collisionResolve: ((v: 'overwrite' | 'keep_both' | 'skip' | null) => void) | null = null;

  type Strategy = 'overwrite' | 'keep_both' | 'skip';

  function askCollision(name: string): Promise<Strategy | null> {
    return new Promise((resolve) => {
      collisionPrompt = { name };
      collisionResolve = resolve;
    });
  }

  function resolveCollision(choice: Strategy | null) {
    collisionPrompt = null;
    const r = collisionResolve;
    collisionResolve = null;
    r?.(choice);
  }

  /** Given the names about to land in `destDir`, ask the user how to handle
   *  any name clash and return the chosen strategy (applied to the whole
   *  batch). `null` means the user cancelled the operation. */
  async function resolveStrategy(names: string[], destDir: string): Promise<Strategy | null> {
    let existing = new Set<string>();
    if (destDir === currentPath && listing) {
      existing = new Set(listing.entries.map((e) => e.name));
    } else {
      try {
        const r = await api.listDirectory(destDir);
        if (r.success && r.data?.entries) {
          existing = new Set(r.data.entries.map((e: FileEntry) => e.name));
        }
      } catch {
        /* can't list the destination — proceed and let the backend decide */
      }
    }
    const clashes = names.filter((n) => existing.has(n));
    if (clashes.length === 0) return 'overwrite'; // no conflict — value is moot
    return await askCollision(clashes.join(', '));
  }

  interface TrashEntry {
    id: string;
    name: string;
    original_path: string;
    deleted_at: string;
    is_directory: boolean;
    size_bytes: number;
  }

  let showTrash = $state(false);
  let trashItems = $state<TrashEntry[]>([]);
  let trashLoading = $state(false);
  let showRetention = $state(false);
  let retentionDaysDraft = $state(30);
  let maxSizeGbDraft = $state(10);
  let retentionSaving = $state(false);
  let purging = $state(false);

  let showCompress = $state(false);
  let compressName = $state('archive.tar.gz');
  let compressFormat = $state<'tar.gz' | 'zip'>('tar.gz');

  // --- Instant copy (reflink) policy ----------------------------------------
  //
  // One appliance-wide switch, shown as a row of two explicit choices rather
  // than a bare checkbox: "Instant" vs "Always copy" says what each does in
  // plain words, and the evidence line below reports which of the user's
  // folders can share extents, so the choice is never a blind bet.
  interface ReflinkMount { mount_point: string; fs_type: string; reflink: boolean; }
  let showInstantCopy = $state(false);
  let instantCopyMode = $state<'auto' | 'off'>('auto');
  interface InstantCopySettings { mode: 'auto' | 'off'; mounts: ReflinkMount[]; }
  let instantCopyMounts = $state<ReflinkMount[]>([]);
  let instantCopyLoading = $state(false);
  let instantCopySaving = $state(false);
  let instantCopyError = $state('');

  async function openInstantCopy() {
    instantCopyError = '';
    showInstantCopy = true;
    instantCopyLoading = true;
    const r = await api.getInstantCopySettings();
    instantCopyLoading = false;
    if (r.success && r.data) {
      instantCopyMode = r.data.mode === 'off' ? 'off' : 'auto';
      instantCopyMounts = Array.isArray(r.data.mounts) ? r.data.mounts : [];
    } else {
      instantCopyError = r.message || (r as any).error || translate('explorer.instant_copy_load_failed');
    }
  }

  async function saveInstantCopy(mode: 'auto' | 'off') {
    if (instantCopySaving || mode === instantCopyMode) return;
    instantCopySaving = true;
    instantCopyError = '';
    const previous = instantCopyMode;
    instantCopyMode = mode;
    const r = await api.setInstantCopyMode(mode);
    instantCopySaving = false;
    if (r.success && r.data) {
      instantCopyMode = r.data.mode === 'off' ? 'off' : 'auto';
      instantCopyMounts = Array.isArray(r.data.mounts) ? r.data.mounts : instantCopyMounts;
      // A saved policy is visible, but must not block the radio group with a
      // modal alert: the user may want to compare both choices in one visit.
      // Like tag creation and other non-destructive repeats, use a toast.
      notifySuccess('explorer.instant_copy_saved');
    } else {
      // Roll the control back so what the screen shows is what is stored.
      instantCopyMode = previous;
      instantCopyError = r.message || (r as any).error || translate('explorer.instant_copy_save_failed');
    }
  }

  let jobProgress = $state<{ message: string; progress: number } | null>(null);
  let jobUnsubscribe: (() => void) | null = null;
  const dlg = createConfirmState();

  const IMAGE_EXTS = new Set(['png', 'jpg', 'jpeg', 'gif', 'webp', 'bmp', 'svg']);
  const ARCHIVE_EXTS = new Set(['zip', 'tar', 'gz', 'tgz', 'bz2', 'xz', '7z']);
  const TEXT_EXTS = new Set(['txt', 'md', 'json', 'xml', 'csv', 'log', 'yml', 'yaml', 'ini', 'conf', 'html', 'css', 'js', 'ts']);

  function isImage(name: string) {
    const ext = name.split('.').pop()?.toLowerCase() || '';
    return IMAGE_EXTS.has(ext);
  }

  function isArchive(name: string) {
    const lower = name.toLowerCase();
    if (ARCHIVE_EXTS.has(lower.split('.').pop() || '')) return true;
    if (lower.endsWith('.tar.gz') || lower.endsWith('.tgz')) return true;
    return false;
  }

  function isText(name: string) {
    const ext = name.split('.').pop()?.toLowerCase() || '';
    return TEXT_EXTS.has(ext);
  }

  function getFileIcon(entry: FileEntry): string {
    if (entry.is_directory) return 'folder';
    if (isImage(entry.name)) return 'image';
    if (isArchive(entry.name)) return 'archive';
    if (isText(entry.name)) return 'file-text';
    return 'file';
  }

  function formatSize(bytes: number): string {
    if (bytes === 0) return '0 B';
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    const i = Math.floor(Math.log(bytes) / Math.log(1024));
    return (bytes / Math.pow(1024, i)).toFixed(1) + ' ' + units[i];
  }

  function joinPath(base: string, name: string): string {
    if (base === '/' || base === '') return '/' + name;
    if (base.endsWith('/')) return base + name;
    return base + '/' + name;
  }

  /** A ZFS snapshot's `creation` is Unix epoch seconds (as a string). */
  function formatSnapDate(epoch: string): string {
    const n = Number(epoch);
    if (!Number.isFinite(n) || n <= 0) return epoch;
    try {
      return new Date(n * 1000).toLocaleString();
    } catch {
      return epoch;
    }
  }

  function parentPath(p: string): string {
    if (!p || p === '/') return '/';
    const parts = p.split('/').filter(Boolean);
    parts.pop();
    return '/' + parts.join('/');
  }

  let diskRefreshInterval: ReturnType<typeof setInterval>;
  let watchSeq = 0;
  let loadSeq = 0;

  async function connectWatcher(path: string) {
    const seq = ++watchSeq;
    // Close any existing watcher
    if (watchEventSource) {
      watchEventSource.close();
      watchEventSource = null;
    }
    try {
      const ticketRes = await api.getExplorerWatchTicket(path);
      if (seq !== watchSeq || currentPath !== path) return;
      if (!ticketRes.success || !ticketRes.data?.ticket) return;
      watchTicket = ticketRes.data.ticket;
      const url = api.getExplorerWatchUrl(watchTicket, path);
      const es = new EventSource(url);
      es.addEventListener('change', () => {
        if (seq === watchSeq && currentPath === path) {
          refreshCurrentDir();
        }
      });
      es.onerror = () => {
        // Reconnect after a delay
        es.close();
        if (watchEventSource === es) watchEventSource = null;
        setTimeout(() => {
          if (seq === watchSeq && !watchEventSource && currentPath === path) {
            connectWatcher(path);
          }
        }, 5000);
      };
      watchEventSource = es;
    } catch {
      // Ticket fetch failed — fall back to a delayed retry
      setTimeout(() => {
        if (seq === watchSeq && currentPath === path) connectWatcher(path);
      }, 5000);
    }
  }

  /** Refresh the toolbar badge. One indexed read plus the in-memory job
   *  registry; skipped while the tray is open, which polls itself. */
  async function pollTransferCount() {
    if (!showTransfers) {
      try {
        const res = await api.getActiveTransfers();
        if (res.success && res.data) transferCount = res.data.counts.total;
      } catch {
        /* a badge is not worth an error state */
      }
    }
    transferTimer = setTimeout(pollTransferCount, 5000);
  }

  onMount(async () => {
    pollTransferCount();
    await loadFavorites();
    await loadRecents();
    await loadDisks();
    await loadRoots();
    await loadTags();
    try {
      const me = await api.getCurrentUser();
      isAdmin = (me as any)?.data?.is_admin === true || (me as any)?.is_admin === true;
    } catch {
      isAdmin = false;
    }
    await loadDirectory('/');

    // Deep link from the global search (QW-12): "open this folder, and select
    // this entry". Consumed once and cleared, so reopening the Explorer later
    // never jumps back to a stale folder.
    const intent = get(explorerIntent);
    if (intent?.path) {
      explorerIntent.set(null);
      await openExplorerIntent(intent.path, intent.select);
    }

    // Deep link: ?rewind=open starts the Rewind drawer for the live folder.
    if (typeof window !== 'undefined' && new URLSearchParams(window.location.search).get('rewind') === 'open') {
      openRewindFor(currentPath, currentPath);
    }

    diskRefreshInterval = setInterval(loadDisks, 30000);

    if (typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', onVisibilityChange);
      window.addEventListener('mousemove', onMarqueeMove);
      window.addEventListener('mouseup', onMarqueeUp);
    }
  });

  onDestroy(() => {
    if (transferTimer) clearTimeout(transferTimer);
    if (diskRefreshInterval) clearInterval(diskRefreshInterval);
    if (watchEventSource) watchEventSource.close();
    if (typeof document !== 'undefined') {
      document.removeEventListener('visibilitychange', onVisibilityChange);
    }
    if (typeof window !== 'undefined') {
      window.removeEventListener('mousemove', onMarqueeMove);
      window.removeEventListener('mouseup', onMarqueeUp);
    }
  });

  function onVisibilityChange() {
    if (document.visibilityState === 'visible') {
      loadDisks();
      loadRoots();
      loadTags();
      // Re-list the current directory (replaces the toolbar refresh button —
      // the live watcher normally keeps it fresh, this covers a stale reconnect).
      if (!snapshotMode && !showTrash) loadDirectory(currentPath);
      // Reconnect the watcher if it was closed while the tab was hidden
      if (!watchEventSource) {
        connectWatcher(currentPath);
      }
    }
  }

  async function loadRoots() {
    try {
      const r = await api.getExplorerRoots();
      if (r.success && Array.isArray(r.data)) roots = r.data;
    } catch (e) {
      console.error('Failed to load explorer roots:', e);
    }
  }

  // --- File tags (server-side) ---------------------------------------------

  /**
   * Load the caller's tags. Called once on mount and after every mutation —
   * never per directory change: the sidebar lists the account's tags and the
   * "this folder only" view narrows them client-side, so navigating must not
   * cost a request (the Explorer's opening request budget is asserted by E2E
   * `12.2`).
   */
  async function loadTags() {
    try {
      const r = await api.getExplorerTags();
      if (r.success && Array.isArray(r.data)) {
        tags = r.data.map((item: any) => ({ path: item.path, tag: item.tag }));
      }
    } catch {
      tags = [];
    }
  }

  async function addCurrentTag() {
    const tag = tagInput.trim();
    if (!tag || !currentPath || currentPath === '/') return;
    const previous = [...tags];
    if (tags.some((item) => item.path === currentPath && item.tag.toLowerCase() === tag.toLowerCase())) {
      tagInput = '';
      return;
    }
    tags = [...tags, { path: currentPath, tag }];
    const r = await api.addExplorerTag(currentPath, tag);
    if (r.success) {
      tagInput = '';
      await loadTags();
      // A toast, not `dlg.notify`: adding several tags in a row must not
      // require dismissing a modal between each one.
      notifySuccess('explorer.tag_added');
    } else {
      tags = previous;
      notifyError(r, 'explorer.tag_add_failed');
    }
  }

  /** `true` when a tag labels the current folder or one of its entries. */
  function tagIsInCurrentFolder(path: string): boolean {
    if (path === currentPath) return true;
    const parent = path.replace(/\/+$/, '').split('/').slice(0, -1).join('/') || '/';
    return parent === currentPath;
  }

  async function removeTag(path: string, tag: string) {
    const previous = [...tags];
    tags = tags.filter((item) => item.path !== path || item.tag !== tag);
    const r = await api.removeExplorerTag(path, tag);
    if (!r.success) {
      tags = previous;
      notifyError(r, 'explorer.tag_remove_failed');
    }
  }

  // --- Favorites (server-side) ---------------------------------------------

  async function loadFavorites() {
    try {
      const r = await api.getExplorerFavorites();
      if (r.success && Array.isArray(r.data)) {
        favorites = r.data.map((f: any) => ({ path: f.path, label: f.label || f.path.split('/').filter(Boolean).pop() || f.path }));
      }
    } catch {
      favorites = [];
    }
  }

  function isFavorite(path: string): boolean {
    return favorites.some((f) => f.path === path);
  }

  async function toggleFavorite(path: string) {
    if (!path || path === '/') return;
    if (isFavorite(path)) {
      // Optimistic removal
      favorites = favorites.filter((f) => f.path !== path);
      try { await api.removeExplorerFavorite(path); } catch { /* keep optimistic */ }
    } else {
      const label = path.split('/').filter(Boolean).pop() || path;
      favorites = [...favorites, { path, label }];
      try { await api.addExplorerFavorite(path, label); } catch { /* keep optimistic */ }
    }
  }

  // --- Recents (server-side) -----------------------------------------------

  async function loadRecents() {
    try {
      const r = await api.getExplorerRecents();
      if (r.success && Array.isArray(r.data)) {
        // `available` is the server's own verdict: a folder can be renamed,
        // trashed or live on an ejected disk, and offering a dead link lands
        // the user on "Path not found" (seen live 2026-11-22).
        recents = r.data
          .filter((e: any) => e.available !== false)
          .map((e: any) => ({ path: e.path, label: e.label || e.path.split('/').filter(Boolean).pop() || e.path }));
      }
    } catch {
      recents = [];
    }
  }

  /** Record a visit (fire-and-forget) and mirror it at the top locally. */
  function recordRecent(path: string) {
    if (!path || path === '/') return;
    const label = path.split('/').filter(Boolean).pop() || path;
    recents = [{ path, label }, ...recents.filter((e) => e.path !== path)].slice(0, 50);
    api.touchExplorerRecent(path).catch(() => {});
  }

  async function clearRecents() {
    recents = [];
    try { await api.clearExplorerRecents(); } catch { /* keep optimistic */ }
  }

  // --- Rewind (per-file version timeline) -----------------------------------

  interface RewindVersion { name: string; created: string; browse_path: string; }

  let showRewind = $state(false);
  let rewindLabel = $state('');
  let rewindLivePath = $state('');
  let rewindVersions = $state<RewindVersion[]>([]);
  let rewindLoading = $state(false);

  async function openRewindFor(path: string, label: string) {
    rewindLabel = label;
    rewindLivePath = path;
    rewindVersions = [];
    rewindLoading = true;
    showRewind = true;
    try {
      const r = await api.getExplorerHistory(path);
      if (r.success && r.data && Array.isArray(r.data.versions)) {
        rewindVersions = r.data.versions;
      }
    } catch {
      rewindVersions = [];
    } finally {
      rewindLoading = false;
    }
  }

  function closeRewind() {
    showRewind = false;
    // Drop `rewind=open` from the URL so a reload doesn't reopen the drawer.
    if (typeof window !== 'undefined' && new URLSearchParams(window.location.search).get('rewind') === 'open') {
      const url = new URL(window.location.href);
      url.searchParams.delete('rewind');
      window.history.replaceState(null, '', url.toString());
    }
  }

  /** Copy a past version back into the live tree (a "restore"). */
  async function restoreRewindVersion(v: RewindVersion) {
    const destDir = parentPath(rewindLivePath) === rewindLivePath ? rewindLivePath : parentPath(rewindLivePath);
    const liveName = rewindLivePath.split('/').filter(Boolean).pop() || v.name;
    const strategy = await resolveStrategy([liveName], destDir);
    if (strategy === null) return;
    const r = await api.copyItem(v.browse_path, joinPath(destDir, liveName), strategy);
    if (r.success && r.data?.job_id) {
      if (await watchJob(r.data.job_id)) {
        closeRewind();
        await loadDirectory(currentPath);
      }
    } else if (r.success) {
      closeRewind();
      await loadDirectory(currentPath);
    }
  }

  // --- Network discovery + drive formatting ---------------------------------

  interface Neighbour { host: string; address?: string; share?: string; source: string; }

  let showNetwork = $state(false);
  let neighbours = $state<Neighbour[]>([]);
  let networkLoading = $state(false);
  /** Which discovery helpers exist on the host (`smbtree`, `avahi-browse`). */
  let networkTools = $state<{ smbtree: boolean; avahi: boolean } | null>(null);

  async function openNetwork() {
    showNetwork = true;
    networkLoading = true;
    try {
      const r = await api.getNetworkDiscovery();
      if (r.success && r.data && Array.isArray(r.data.neighbours)) {
        neighbours = r.data.neighbours;
        networkTools = r.data.tools ?? null;
      } else {
        neighbours = [];
        networkTools = null;
      }
    } catch {
      neighbours = [];
      networkTools = null;
    } finally {
      networkLoading = false;
    }
  }

  let showFormat = $state(false);
  let formatDevice = $state('');
  let formatFstype = $state<'ext4' | 'exfat'>('ext4');
  let formatLabel = $state('');
  let formatBusy = $state(false);
  let formatError = $state('');

  async function handleFormat() {
    if (!formatDevice.trim() || formatBusy) return;
    formatBusy = true;
    formatError = '';
    try {
      const r = await api.formatDrive(formatDevice.trim(), formatFstype, formatLabel.trim() || undefined);
      if (r.success) {
        showFormat = false;
        formatDevice = '';
        formatLabel = '';
        await loadDisks();
      } else {
        formatError = r.message || (r as any).error || translate('explorer.eject_failed');
      }
    } catch (e: any) {
      formatError = String(e?.message || e);
    } finally {
      formatBusy = false;
    }
  }

  // --- Virtualised rendering (windowing) ------------------------------------

  const VIRTUAL_PAGE = 200;
  let visibleLimit = $state(VIRTUAL_PAGE);
  // `$derived.by` (not `$derived`) so the slice is evaluated lazily inside a
  // closure: `sortedEntries` is declared further down and a direct reference
  // here would read it before its declaration.
  let visibleEntries = $derived.by(() => sortedEntries.slice(0, visibleLimit));
  let sentinelEl: HTMLElement | null = $state(null);

  function resetPaging() {
    visibleLimit = VIRTUAL_PAGE;
  }

  $effect(() => {
    const el = sentinelEl;
    if (!el || typeof IntersectionObserver === 'undefined') return;
    const obs = new IntersectionObserver((entries) => {
      if (entries.some((e) => e.isIntersecting)) {
        visibleLimit += VIRTUAL_PAGE;
      }
    }, { root: fileAreaEl });
    obs.observe(el);
    return () => obs.disconnect();
  });

  // --- Marquee (rubber-band) multi-select -----------------------------------
  // Mouse enhancement only: every row stays a keyboard-operable button, and
  // shift/ctrl-click selection is unchanged.

  let fileAreaEl: HTMLElement | null = $state(null);
  let marquee = $state<{ sx: number; sy: number; cx: number; cy: number } | null>(null);

  function marqueeStyle(): string {
    if (!marquee || !fileAreaEl) return 'display:none';
    const r = fileAreaEl.getBoundingClientRect();
    const x0 = Math.min(marquee.sx, marquee.cx) - r.left + fileAreaEl.scrollLeft;
    const x1 = Math.max(marquee.sx, marquee.cx) - r.left + fileAreaEl.scrollLeft;
    const y0 = Math.min(marquee.sy, marquee.cy) - r.top + fileAreaEl.scrollTop;
    const y1 = Math.max(marquee.sy, marquee.cy) - r.top + fileAreaEl.scrollTop;
    return `left:${x0}px;top:${y0}px;width:${x1 - x0}px;height:${y1 - y0}px`;
  }

  function onFileAreaMouseDown(e: MouseEvent) {
    if (e.button !== 0 || e.shiftKey || e.ctrlKey || e.metaKey || !fileAreaEl) return;
    const t = e.target as HTMLElement;
    if (t.closest('button, a, input, select, textarea, [role="button"], [data-testid="explorer-file-row"], [data-testid="explorer-grid-item"]')) return;
    marquee = { sx: e.clientX, sy: e.clientY, cx: e.clientX, cy: e.clientY };
  }

  function onMarqueeMove(e: MouseEvent) {
    if (marquee) marquee = { ...marquee, cx: e.clientX, cy: e.clientY };
  }

  function onMarqueeUp(e: MouseEvent) {
    if (!marquee || !fileAreaEl) return;
    const m = marquee;
    marquee = null;
    const moved = Math.hypot(m.cx - m.sx, m.cy - m.sy);
    if (moved < 4) return; // plain click on empty space — leave selection alone
    const x0 = Math.min(m.sx, m.cx), x1 = Math.max(m.sx, m.cx);
    const y0 = Math.min(m.sy, m.cy), y1 = Math.max(m.sy, m.cy);
    const next = new Set<string>();
    const rows = fileAreaEl.querySelectorAll('[data-path]');
    rows.forEach((row) => {
      const r = (row as HTMLElement).getBoundingClientRect();
      const overlap = r.left < x1 && r.right > x0 && r.top < y1 && r.bottom > y0;
      if (overlap) {
        const p = (row as HTMLElement).dataset.path;
        if (p) next.add(p);
      }
    });
    if (next.size > 0) {
      selected = next;
      lastSelectedIndex = -1;
    }
  }

  // --- Internal drag & drop (move onto a folder) -----------------------------

  let dragPaths = $state<string[]>([]);

  function onRowDragStart(e: DragEvent, entry: FileEntry) {
    if (snapshotMode || showTrash) return;
    dragPaths = selected.has(entry.path) ? [...selected] : [entry.path];
    if (e.dataTransfer) {
      e.dataTransfer.effectAllowed = 'move';
      e.dataTransfer.setData('text/plain', entry.path);
    }
  }

  function onFolderDragOver(e: DragEvent) {
    if (snapshotMode || showTrash || dragPaths.length === 0) return;
    e.preventDefault();
  }

  async function onFolderDrop(e: DragEvent, destDir: string) {
    e.preventDefault();
    e.stopPropagation();
    if (snapshotMode || showTrash || dragPaths.length === 0) return;
    const names = dragPaths.map((p) => p.split('/').filter(Boolean).pop() || p);
    const strategy = await resolveStrategy(names, destDir);
    const paths = dragPaths;
    dragPaths = [];
    if (strategy === null) return;
    let moved = 0;
    let refused = 0;
    let firstReason = '';
    for (const src of paths) {
      const name = src.split('/').filter(Boolean).pop() || src;
      if (src === joinPath(destDir, name)) continue; // dropped onto its own folder
      const r = await api.moveItem(src, joinPath(destDir, name), strategy);
      if (r.success) moved++;
      else {
        refused++;
        if (!firstReason) firstReason = r.message || r.error || '';
      }
    }
    if (refused > 0) {
      // A drag-and-drop that silently moved nothing is the worst feedback:
      // the row stays where it was and the person assumes the click missed.
      notifyError({ success: false, message: firstReason }, 'explorer.move_failed');
    }
    if (moved > 0) {
      selected = new Set();
      await loadDirectory(currentPath);
    }
  }

  function endInternalDrag() {
    dragPaths = [];
  }

  // --- Snapshot browsing --------------------------------------------------

  async function toggleSnapshots() {
    showSnapshots = !showSnapshots;
    if (showSnapshots && !snapshotMode) {
      snapshotsLoading = true;
      try {
        const r = await api.getExplorerSnapshots(currentPath);
        snapshots = r.success && Array.isArray(r.data) ? r.data : [];
      } catch {
        snapshots = [];
      } finally {
        snapshotsLoading = false;
      }
    }
  }

  async function enterSnapshot(snap: { name: string; browse_path: string }) {
    showSnapshots = false;
    if (!snapshotMode) snapshotLivePath = currentPath;
    snapshotMode = true;
    await loadDirectory(snap.browse_path);
  }

  async function exitSnapshot() {
    const back = snapshotLivePath || '/';
    snapshotMode = false;
    snapshotLivePath = '';
    snapshots = [];
    await loadDirectory(back);
  }

  /** Every mutating action bails while browsing a read-only snapshot. */
  function blockedInSnapshot(): boolean {
    return snapshotMode;
  }

  // --- Share this folder (hand off to the Shares app) ---------------------

  function shareFolder(entry: FileEntry) {
    explorerShareIntent.set({ path: entry.path });
    if (typeof window !== 'undefined') {
      window.dispatchEvent(new CustomEvent('hv-open-app', { detail: { id: 'shares' } }));
    }
  }


  /** The single selected entry as an absolute path, or `null` when the
   *  selection is empty or holds more than one item. The ISO panel uses it so
   *  "mount this image" acts on what the user actually selected rather than on
   *  the current folder. */
  function selectionPath(): string | null {
    if (selected.size !== 1 || !listing) return null;
    const name = [...selected][0];
    const entry = listing.entries.find((e) => e.name === name);
    return entry ? `${currentPath.replace(/\/$/, '')}/${entry.name}` : null;
  }

  /** `file` / `directory` for the single selected entry, or `null`. */
  function selectionKind(): string | null {
    if (selected.size !== 1 || !listing) return null;
    const name = [...selected][0];
    const entry = listing.entries.find((e) => e.name === name);
    if (!entry) return null;
    return entry.is_directory ? 'directory' : 'file';
  }

  // --- Safe-eject a USB / external drive --------------------------------

  async function ejectDrive(mountPoint: string) {
    if (!(await dlg.ask(translate('explorer.confirm_eject', { name: mountPoint })))) return;
    const r = await api.ejectDrive(mountPoint);
    if (r.success) {
      if (currentPath === mountPoint || currentPath.startsWith(mountPoint + '/')) {
        await loadDirectory('/');
      }
      await loadDisks();
    } else {
      dlg.notify(r.message || r.error || translate('explorer.eject_failed'));
    }
  }

  /** Quiet re-list of the current directory for the background watcher —
   *  no spinner, keeps the user's selection (minus items that vanished),
   *  and never runs while the user is mid-task. */
  async function refreshCurrentDir() {
    if (
      loading ||
      uploading ||
      searchResults !== null ||
      showTrash ||
      folderPickerAction !== null ||
      showNewFolder ||
      showRename ||
      showPermissions ||
      editing ||
      collisionPrompt !== null
    ) {
      return;
    }
    const pathAtStart = currentPath;
    const seqAtStart = loadSeq;
    try {
      const result = await api.listDirectory(pathAtStart);
      if (seqAtStart !== loadSeq || currentPath !== pathAtStart) return;
      if (result.success && result.data) {
        listing = result.data;
        const paths = new Set(result.data.entries.map((e: FileEntry) => e.path));
        const next = new Set([...selected].filter((p) => paths.has(p)));
        if (next.size !== selected.size) selected = next;
      } else if (isGoneFailure(result.error || result.message || '', pathNotFoundMarker())) {
        // The folder went away while it was open (deleted or renamed from
        // another session, or its disk was ejected). Keeping the old listing
        // showed "This folder is empty" forever, with no way to understand
        // why; a background refresh may stay silent on a *transient* failure,
        // never on a folder that no longer exists (2026-11-22).
        listing = null;
        resetPaging();
        error = listingErrorMessage(result.error || result.message || '');
      }
    } catch {
      /* ignore transient errors on a background refresh */
    }
  }

  async function loadDisks() {
    try {
      const [mountsResult, storageResult] = await Promise.all([
        api.getDisks(),
        api.getStorageDisks()
      ]);
      if (mountsResult.success && mountsResult.data) {
        disks = mountsResult.data;
      }
      if (storageResult.success && storageResult.data) {
        storageDisks = storageResult.data;
      }
    } catch (e) {
      console.error('Failed to load disks:', e);
    }
  }

  function getStorageDiskByName(name: string): StorageDisk | undefined {
    return storageDisks.find(d => d.name === name);
  }

  function storageDiskLabel(disk: StorageDisk): string {
    const clean = (s?: string) => (s && s.trim() && s.trim().toLowerCase() !== 'unknown' ? s.trim() : '');
    return clean(disk.model) || clean(disk.vendor) || disk.name;
  }

  /**
   * Open `path` and, when `select` names one of its entries, highlight it.
   *
   * The selection is applied **after** the listing lands and is silent when
   * the entry is gone by then — a folder renamed between the search and the
   * click must not throw, and the user still gets the folder they asked for.
   */
  async function openExplorerIntent(path: string, select?: string) {
    await loadDirectory(path);
    if (!select) return;
    if (listing?.entries?.some((e) => e.path === select)) {
      selected = new Set([select]);
    }
  }

  /** The sentence a failed listing shows: a permission refusal has its own
   *  wording, everything else is the (already localised, see `api.ts`) server
   *  message, with a generic fallback. */
  function listingErrorMessage(raw: string): string {
    if (/permission denied|os error 13/i.test(raw)) return translate('explorer.error_permission');
    return raw || translate('explorer.load_failed');
  }

  /** This locale's "Path not found: " prefix, rebuilt from the catalogue key so
   *  `isGoneFailure` recognises the sentence `api.ts` already translated. */
  function pathNotFoundMarker(): string {
    return translate('explorer.path_not_found', { path: '\u0000' }).split('\u0000')[0];
  }

  async function loadDirectory(path: string) {
    const seq = ++loadSeq;
    currentPath = path;
    loading = true;
    error = '';
    selected = new Set();
    searchQuery = '';
    searchResults = null;
    showTrash = false;
    try {
      // Fetch the directory-scoped thumbnail ticket together with the
      // listing so the grid's `<img>`s are authenticated from the very first
      // render (a ticket arriving *after* the images would leave them hidden,
      // because their `onerror` hides them on the initial 401).
      const [result, ticket] = await Promise.all([
        api.listDirectory(path),
        api.getThumbnailTicket(path),
      ]);
      if (seq !== loadSeq) return;
      if (result.success && result.data) {
        listing = result.data;
        if (ticket) thumbnailTicket = ticket;
        resetPaging();
        recordRecent(path);
        // Reconnect the real-time watcher for the new directory
        connectWatcher(path);
      } else {
        const raw = result.error || result.message || '';
        // Drop the previous listing: keeping it left the footer showing the
        // last folder's "20 foders · 2.0 GB" under an error for the new one.
        listing = null;
        resetPaging();
        error = listingErrorMessage(raw);
      }
    } catch (e: any) {
      if (seq !== loadSeq) return;
      listing = null;
      resetPaging();
      const raw = String(e?.message || e);
      error = /permission denied|os error 13/i.test(raw)
        ? translate('explorer.error_permission')
        : translate('explorer.error_prefix', { error: raw });
    }
    if (seq === loadSeq) {
      loading = false;
    }
  }

  function handleSearchInput(value: string) {
    searchQuery = value;
    if (searchDebounceTimer) clearTimeout(searchDebounceTimer);
    if (!value.trim()) {
      searchResults = null;
      searching = false;
      return;
    }
    searchDebounceTimer = setTimeout(() => runSearch(value.trim()), 300);
  }

  async function runSearch(query: string) {
    searching = true;
    try {
      const result = await api.searchFiles(currentPath, query, 200, fuzzySearch);
      if (result.success && result.data) {
        searchResults = result.data.results;
      } else {
        searchResults = [];
      }
    } finally {
      searching = false;
      resetPaging();
    }
  }

  function clearSearch() {
    searchQuery = '';
    searchResults = null;
    resetPaging();
  }

  let sortedEntries = $derived.by(() => {
    // While a recursive search is active, its results replace the current
    // directory's listing entirely (searching across subfolders, not just
    // filtering what's already loaded).
    const source = searchResults !== null ? searchResults : (listing?.entries ?? []);
    if (source.length === 0) return [];
    let entries = [...source];
    entries.sort((a, b) => {
      if (a.is_directory !== b.is_directory) return a.is_directory ? -1 : 1;
      let cmp = 0;
      if (sortBy === 'name') cmp = a.name.localeCompare(b.name, undefined, { sensitivity: 'base' });
      else if (sortBy === 'size') cmp = a.size_bytes - b.size_bytes;
      else if (sortBy === 'modified') cmp = a.modified.localeCompare(b.modified);
      return sortDir === 'asc' ? cmp : -cmp;
    });
    return entries;
  });

  function toggleSelect(entry: FileEntry, index: number, e: MouseEvent) {
    const newSet = new Set(selected);
    if (e.shiftKey && lastSelectedIndex >= 0) {
      const start = Math.min(lastSelectedIndex, index);
      const end = Math.max(lastSelectedIndex, index);
      for (let i = start; i <= end; i++) {
        newSet.add(sortedEntries[i].path);
      }
    } else if (e.ctrlKey || e.metaKey) {
      if (newSet.has(entry.path)) newSet.delete(entry.path);
      else newSet.add(entry.path);
    } else {
      if (newSet.has(entry.path) && newSet.size === 1) {
        newSet.clear();
      } else {
        newSet.clear();
        newSet.add(entry.path);
      }
    }
    selected = newSet;
    lastSelectedIndex = index;
  }

  async function navigateToEntry(entry: FileEntry) {
    if (entry.is_directory) {
      await loadDirectory(entry.path);
    }
  }

  // Reflow-proof double-click: selecting a row inserts the selection toolbar
  // above the list, which shifts every row down between the two native
  // clicks of a `dblclick` — the second click (and the resulting `dblclick`
  // event) then lands on the wrong row or misses entirely. Instead, detect
  // the double-click ourselves from consecutive `click` events on the *same*
  // entry (matched by path, not by screen position, so a reflow can't break
  // it) and drive navigation from there.
  let lastRowClick: { path: string; at: number } = { path: '', at: 0 };
  const DOUBLE_CLICK_MS = 400;

  function handleRowClick(entry: FileEntry, index: number, e: MouseEvent) {
    const now = Date.now();
    if (
      lastRowClick.path === entry.path &&
      now - lastRowClick.at < DOUBLE_CLICK_MS &&
      !e.shiftKey &&
      !e.ctrlKey &&
      !e.metaKey
    ) {
      lastRowClick = { path: '', at: 0 };
      navigateToEntry(entry);
      return;
    }
    lastRowClick = { path: entry.path, at: now };
    toggleSelect(entry, index, e);
  }

  function navigateToParent() {
    if (!listing) return;
    if (listing.parent && listing.parent !== listing.path) {
      loadDirectory(listing.parent);
    } else if (currentPath !== '/') {
      loadDirectory(parentPath(currentPath));
    }
  }

  async function handleMkdir() {
    if (blockedInSnapshot() || blockedByReadOnly()) return;
    // The button is disabled while the name is invalid; this is the belt for
    // the Enter key, and it stays silent only because the rule is already on
    // screen next to the field.
    if (validateEntryName(newFolderName)) return;
    const fullPath = joinPath(currentPath, newFolderName.trim());
    const result = await api.mkdir(fullPath);
    if (result.success) {
      showNewFolder = false;
      newFolderName = '';
      await loadDirectory(currentPath);
    } else {
      dlg.notify(result.message || result.error || translate('explorer.mkdir_failed'));
    }
  }

  function openRename(entry: FileEntry) {
    if (blockedInSnapshot()) return;
    renameTarget = entry;
    renameName = entry.name;
    showRename = true;
  }

  async function handleRename() {
    if (blockedInSnapshot() || blockedByReadOnly()) return;
    if (!renameTarget) return;
    if (validateEntryName(renameName)) return;
    const newPath = joinPath(parentPath(renameTarget.path), renameName.trim());
    const result = await api.renameItem(renameTarget.path, newPath);
    if (result.success) {
      showRename = false;
      renameTarget = null;
      await loadDirectory(currentPath);
    } else {
      dlg.notify(result.message || result.error || translate('explorer.rename_failed'));
    }
  }

  async function handleDelete(entry?: FileEntry) {
    if (blockedInSnapshot() || blockedByReadOnly()) return;
    const targets = entry ? [entry] : sortedEntries.filter(e => selected.has(e.path));
    if (targets.length === 0) return;
    const msg = targets.length === 1
      ? translate('explorer.confirm_trash_one', { name: targets[0].name })
      : translate('explorer.confirm_trash_many', { count: String(targets.length) });
    if (!(await dlg.ask(msg))) return;

    let successCount = 0;
    let failCount = 0;
    for (const t of targets) {
      const result = await api.trashItem(t.path);
      if (result.success) successCount++;
      else failCount++;
    }
    if (successCount > 0) {
      selected = new Set();
      await loadDirectory(currentPath);
    }
    // Batch delete never fails silently — the user sees what did not move.
    if (failCount > 0) {
      dlg.notify(
        failCount === targets.length
          ? translate('explorer.delete_failed')
          : translate('explorer.delete_partial', { done: String(successCount), total: String(targets.length) })
      );
    }
  }

  async function loadTrash() {
    trashLoading = true;
    const result = await api.getTrash();
    if (result.success && result.data) {
      trashItems = result.data;
    } else {
      dlg.notify(result.message || result.error || translate('explorer.trash_load_failed'));
    }
    trashLoading = false;
  }

  function openTrash() {
    showTrash = true;
    loadTrash();
    if (isAdmin) loadTrashPolicy();
  }

  async function loadTrashPolicy() {
    const r = await api.getTrashPolicy();
    if (r.success && r.data) {
      retentionDaysDraft = r.data.retention_days;
      maxSizeGbDraft = Math.round(r.data.max_bytes / (1024 ** 3));
    }
  }

  async function saveTrashPolicy() {
    retentionSaving = true;
    const r = await api.setTrashPolicy(retentionDaysDraft, Math.round(maxSizeGbDraft) * (1024 ** 3));
    retentionSaving = false;
    if (r.success) {
      dlg.notify(translate('explorer.retention_saved'));
    } else {
      dlg.notify(r.message || r.error || translate('explorer.retention_save_failed'));
    }
  }

  async function purgeTrashNow() {
    if (!(await dlg.ask(translate('explorer.confirm_purge_now')))) return;
    purging = true;
    const r = await api.purgeTrashNow();
    purging = false;
    if (r.success && r.data) {
      dlg.notify(translate('explorer.purge_now_done', { count: String(r.data.purged) }));
      await loadTrash();
    } else {
      dlg.notify(r.message || r.error || translate('explorer.purge_now_failed'));
    }
  }

  function closeTrash() {
    showTrash = false;
  }

  async function restoreTrash(item: TrashEntry) {
    const result = await api.restoreTrashItem(item.id);
    if (result.success) {
      await loadTrash();
    } else {
      dlg.notify(result.message || result.error || translate('explorer.restore_failed'));
    }
  }

  async function purgeTrash(item: TrashEntry) {
    if (!(await dlg.ask(translate('explorer.confirm_purge', { name: item.name })))) return;
    const result = await api.purgeTrashItem(item.id);
    if (result.success) {
      await loadTrash();
    } else {
      dlg.notify(result.message || result.error || translate('explorer.purge_failed'));
    }
  }

  async function emptyTrash() {
    if (trashItems.length === 0) return;
    if (!(await dlg.ask(translate('explorer.confirm_empty_trash', { count: String(trashItems.length) })))) return;
    const result = await api.emptyTrash();
    if (result.success) {
      await loadTrash();
    } else {
      dlg.notify(result.message || result.error || translate('explorer.empty_trash_failed'));
    }
  }

  async function handleDownload(entry: FileEntry) {
    if (entry.is_directory) {
      return;
    }
    if (blockedByDownloadRestriction()) return;
    const result = await api.downloadFile(entry.path, entry.name);
    if (!result.success) {
      dlg.notify(result.error || translate('explorer.download_failed'));
    }
  }

  function handleExtract(entry: FileEntry) {
    if (blockedInSnapshot()) return;
    extractTarget = entry;
    folderPickerAction = 'extract';
  }

  async function extractTo(dest: string) {
    if (blockedInSnapshot()) return;
    if (!extractTarget) return;
    const result = await api.extractArchive(extractTarget.path, dest);
    if (result.success) {
      if (dest === currentPath) await loadDirectory(currentPath);
    } else {
      dlg.notify(result.message || result.error || translate('explorer.extract_failed'));
    }
    extractTarget = null;
  }

  /**
   * Why this entry name is refused, or the empty string when it is fine.
   *
   * A file manager's "New folder" and "Rename" take a *name*, not a path: a
   * typed `/` used to become a path separator (2026-11-22 — "mauvais/nom"
   * silently created a two-level tree, and the rename failed with a raw
   * "IO error: No such file or directory"). `.`/`..` are refused for the same
   * reason, and a control character would produce an unlistable entry.
   */
  function validateEntryName(name: string): string {
    const trimmed = name.trim();
    if (!trimmed) return translate('explorer.name_required');
    if (trimmed === '.' || trimmed === '..') return translate('explorer.name_dot');
    if (/[/\\]/.test(trimmed)) return translate('explorer.name_separator');
    // eslint-disable-next-line no-control-regex
    if (/[\u0000-\u001f]/.test(trimmed)) return translate('explorer.name_control');
    if (new TextEncoder().encode(trimmed).length > 255) return translate('explorer.name_too_long');
    return '';
  }

  async function openPermissions(entry: FileEntry) {
    if (blockedInSnapshot()) return;
    chmodTarget = entry;
    chmodMode = '';
    chmodError = '';
    chmodLoading = true;
    showPermissions = true;
    // The real mode, never one rebuilt from the listing's `rw-` summary: that
    // summary is the owner triad only, so a 0664 file used to be offered as
    // `006` — and applying it removed the owner's own read/write.
    const r = await api.getPermissions(entry.path);
    chmodLoading = false;
    if (r.success && r.data?.mode) {
      chmodMode = String(r.data.mode);
    } else {
      chmodError = r.message || r.error || translate('explorer.permission_failed');
    }
  }

  async function handleChmod() {
    if (blockedInSnapshot()) return;
    if (!canChangePermissions) {
      notifyError(null, 'explorer.permission_requires_full');
      return;
    }
    if (!chmodTarget) return;
    if (!/^[0-7]{3,4}$/.test(chmodMode)) {
      // A refused action is never silent: the dialog stays open with the rule.
      chmodError = translate('explorer.mode_invalid');
      return;
    }
    chmodError = '';
    const result = await api.setPermissions(chmodTarget.path, chmodMode);
    if (result.success) {
      showPermissions = false;
      chmodTarget = null;
      await loadDirectory(currentPath);
    } else {
      dlg.notify(result.message || result.error || translate('explorer.permission_failed'));
    }
  }

  async function handlePreview(entry: FileEntry) {
    if (entry.is_directory) return;
    if (blockedByDownloadRestriction()) return;
    const result = await api.previewFile(entry.path);
    if (result.success && result.data) {
      previewContent = result.data;
      editing = false;
      editDirty = false;
      editError = '';
      showPreview = true;
    } else {
      dlg.notify(result.message || result.error || translate('explorer.preview_unavailable'));
    }
  }

  /** Guarded close: refuses to drop unsaved editor changes without asking. */
  function closePreview() {
    if (editing && editDirty) {
      // The confirm modal is layered on top — the preview closes so its
      // Dialog's own close state can't fight the reopen, and "continue
      // editing" restores it with the in-progress editContent intact.
      showPreview = false;
      showDiscardConfirm = true;
      return;
    }
    closePreviewForce();
  }

  /** Unconditional close, used by the discard/save-confirm paths. */
  function closePreviewForce() {
    showPreview = false;
    previewContent = null;
    editing = false;
    editDirty = false;
    editError = '';
  }

  function startEdit() {
    if (!previewContent) return;
    editContent = previewContent.content;
    editError = '';
    editDirty = false;
    editing = true;
  }

  function discardEdit() {
    showDiscardConfirm = false;
    closePreviewForce();
  }

  async function saveEditAndClose() {
    await saveEdit();
    if (!editing) {
      showDiscardConfirm = false;
      closePreviewForce();
    }
  }

  async function saveEdit() {
    if (blockedInSnapshot()) return;
    const pc = previewContent;
    if (!pc) return;
    editSaving = true;
    editError = '';
    const r = await api.saveFile(pc.path, editContent);
    editSaving = false;
    if (r.success) {
      previewContent = { ...pc, content: editContent, size_bytes: new Blob([editContent]).size };
      editing = false;
      editDirty = false;
      await refreshCurrentDir();
    } else {
      editError = r.message || r.error || translate('explorer.save_failed');
    }
  }

  function openShareLink(entry: FileEntry) {
    if (blockedInSnapshot()) return;
    if (blockedByDownloadRestriction()) return;
    shareLinkTarget = entry;
    showShareLink = true;
  }

  function openFileRequest(entry: FileEntry) {
    if (blockedInSnapshot() || blockedByReadOnly()) return;
    fileRequestTarget = entry;
    showFileRequest = true;
  }

  // Subscribes to an SSE progress job (used for directory copy/move, see
  // `spawn_tracked_copy_job` on the backend) and resolves once it's done.
  // The backend's "done" SSE event only fires on success (a pre-existing
  // quirk — a Failed job just stops sending events), so failure is also
  // detected directly from a `state === 'failed'` progress event.
  function watchJob(jobId: string): Promise<boolean> {
    return new Promise((resolve) => {
      let settled = false;
      jobProgress = { message: '', progress: 0 };
      const finish = (ok: boolean) => {
        if (settled) return;
        settled = true;
        jobProgress = null;
        unsubscribe();
        resolve(ok);
      };
      const unsubscribe = api.subscribeToProgress(
        jobId,
        (event: any) => {
          jobProgress = { message: event.message, progress: event.progress };
          if (event.state === 'failed') {
            finish(false);
          }
        },
        () => finish(true),
        () => finish(false)
      );
    });
  }

  async function copySelectedTo(dest: string) {
    // Copying OUT of a snapshot is allowed — it's how you restore an old
    // version. (Copying into a snapshot dir just fails at the backend.)
    const items = sortedEntries.filter(e => selected.has(e.path));
    const strategy = await resolveStrategy(items.map(i => i.name), dest);
    if (strategy === null) return; // cancelled at the collision prompt
    let success = 0;
    let failCount = 0;
    // How many single-file copies the server reported as instant. Only
    // shown when it actually happened — the reply is the authority, so a
    // filesystem that cannot clone never produces a "copied instantly" toast.
    let instant = 0;
    for (const it of items) {
      const targetPath = joinPath(dest, it.name);
      const r = await api.copyItem(it.path, targetPath, strategy);
      if (r.success && r.data?.job_id) {
        if (await watchJob(r.data.job_id)) success++;
      } else if (r.success) {
        success++;
        if (r.data?.instant === true) instant++;
      } else {
        failCount++;
      }
    }
    if (failCount > 0) {
      dlg.notify(
        failCount === items.length
          ? translate('explorer.copy_failed')
          : translate('explorer.copy_partial', { done: String(success), total: String(items.length) })
      );
    } else if (instant > 0 && instant === success) {
      // Every file was shared instead of rewritten: say so, because the whole
      // benefit is invisible otherwise (no progress bar, no waiting).
      dlg.notify(translate('explorer.copied_instantly', { count: String(instant) }));
    }
    if (success > 0) {
      selected = new Set();
      if (dest === currentPath) await loadDirectory(currentPath);
    }
  }

  async function moveSelectedTo(dest: string) {
    if (blockedInSnapshot() || blockedByReadOnly()) return;
    const items = sortedEntries.filter(e => selected.has(e.path));
    const strategy = await resolveStrategy(items.map(i => i.name), dest);
    if (strategy === null) return;
    let success = 0;
    let failCount = 0;
    for (const it of items) {
      const targetPath = joinPath(dest, it.name);
      const r = await api.moveItem(it.path, targetPath, strategy);
      if (r.success && r.data?.job_id) {
        if (await watchJob(r.data.job_id)) success++;
      } else if (r.success) {
        success++;
      } else {
        failCount++;
      }
    }
    if (failCount > 0) {
      dlg.notify(
        failCount === items.length
          ? translate('explorer.move_failed')
          : translate('explorer.move_partial', { done: String(success), total: String(items.length) })
      );
    }
    if (success > 0) {
      selected = new Set();
      if (dest === currentPath || dest === parentPath(currentPath)) await loadDirectory(currentPath);
    }
  }

  function openCompress() {
    if (blockedInSnapshot()) return;
    const items = sortedEntries.filter(e => selected.has(e.path));
    if (items.length === 0) return;
    compressName = items.length === 1 ? `${items[0].name}.tar.gz` : 'archive.tar.gz';
    compressFormat = 'tar.gz';
    showCompress = true;
  }

  async function handleCompress() {
    if (blockedInSnapshot() || blockedByReadOnly()) return;
    const items = sortedEntries.filter(e => selected.has(e.path));
    if (items.length === 0 || !compressName.trim()) return;
    const destination = joinPath(currentPath, compressName.trim());
    const result = await api.compressItems(items.map(i => i.path), destination, compressFormat);
    if (result.success) {
      showCompress = false;
      selected = new Set();
      await loadDirectory(currentPath);
    } else {
      dlg.notify(result.message || result.error || translate('explorer.compress_failed'));
    }
  }

  function promptDestination(action: 'copy' | 'move'): void {
    folderPickerAction = action;
  }

  function handleFolderPickerSelect(dest: string) {
    const action = folderPickerAction;
    folderPickerAction = null;
    if (action === 'copy') copySelectedTo(dest);
    else if (action === 'move') moveSelectedTo(dest);
    else if (action === 'extract') extractTo(dest);
  }

  async function triggerUpload() {
    fileInputEl?.click();
  }

  async function handleUploadFile(e: Event) {
    const target = e.target as HTMLInputElement;
    const files = target.files;
    if (!files || files.length === 0) return;
    await uploadFiles(Array.from(files));
    if (fileInputEl) fileInputEl.value = '';
  }

  async function uploadFiles(files: File[]) {
    await uploadFilesTo(files, currentPath);
  }

  /** Upload to an arbitrary directory — used by the drop zone (current dir)
   *  and by the sidebar destinations (drop an OS file onto a location to
   *  upload it there). */
  async function uploadFilesTo(files: File[], dest: string) {
    if (blockedInSnapshot()) return;
    // Uploading into the folder currently shown needs `write` there; a
    // sidebar destination is checked by the server (the UI does not know its
    // grant until it is opened).
    if (dest === currentPath && blockedByReadOnly()) return;
    if (files.length === 0) return;
    const strategy = await resolveStrategy(files.map(f => f.name), dest);
    if (strategy === null) return; // cancelled at the collision prompt
    uploading = true;
    uploadProgress = 0;
    let uploaded = 0;
    let failedName = '';
    try {
      for (const file of files) {
        const result = await api.uploadFile(dest, file, (loaded: number, total: number) => {
          uploadProgress = total > 0 ? Math.round((loaded / total) * 100) : 0;
          uploadLoaded = loaded;
          uploadTotal = total;
        }, strategy);
        if (result.success) {
          uploaded++;
        } else if (!failedName) {
          failedName = file.name;
        }
      }
      if (failedName) {
        // Partial uploads are reported with what succeeded and what failed —
        // never swallowed.
        dlg.notify(
          files.length === 1
            ? translate('explorer.upload_failed', { name: failedName })
            : translate('explorer.upload_partial', { done: String(uploaded), total: String(files.length) })
        );
      }
      if (dest === currentPath) await loadDirectory(currentPath);
    } finally {
      uploading = false;
      uploadProgress = 0;
      uploadLoaded = 0;
      uploadTotal = 0;
    }
  }

  // --- Sidebar destinations accept an OS file drag to upload there ----------
  let sidebarDropTarget = $state('');

  function sidebarDragOver(e: DragEvent, path: string) {
    if (snapshotMode || showTrash) return;
    if (!e.dataTransfer?.types.includes('Files')) return;
    e.preventDefault();
    sidebarDropTarget = path;
  }

  function sidebarDragLeave(e: DragEvent) {
    e.preventDefault();
    sidebarDropTarget = '';
  }

  async function sidebarDrop(e: DragEvent, path: string) {
    e.preventDefault();
    sidebarDropTarget = '';
    const files = e.dataTransfer?.files;
    if (!files || files.length === 0) return;
    await uploadFilesTo(Array.from(files), path);
  }

  let isDraggingOver = $state(false);
  let dragDepth = 0;

  // Icon-rail collapse of the sidebar (Aurora-style): the rail narrows to a
  // 64px icon strip instead of vanishing, and the per-disk sub-labels hide.
  let sidebarCollapsed = $state(false);

  function handleDragOver(e: DragEvent) {
    e.preventDefault();
  }

  function handleDragEnter(e: DragEvent) {
    e.preventDefault();
    if (snapshotMode) return;
    if (!e.dataTransfer?.types.includes('Files')) return;
    dragDepth++;
    isDraggingOver = true;
  }

  function handleDragLeave(e: DragEvent) {
    e.preventDefault();
    dragDepth = Math.max(0, dragDepth - 1);
    if (dragDepth === 0) isDraggingOver = false;
  }

  async function handleDrop(e: DragEvent) {
    e.preventDefault();
    dragDepth = 0;
    isDraggingOver = false;
    const files = e.dataTransfer?.files;
    if (!files || files.length === 0) return;
    await uploadFiles(Array.from(files));
  }

  function navigateToDisk(d: DiskInfo) {
    loadDirectory(d.mount_point);
  }

  // The deepest configured root that contains the current path, so the
  // breadcrumb can read "My files / photos / 2024" instead of the raw
  // "home / nicolas / photos / 2024".
  let breadcrumbRoot = $derived.by(() => {
    let best: { path: string; kind: string; name: string } | null = null;
    for (const r of roots) {
      if (currentPath === r.path || currentPath.startsWith(r.path.replace(/\/$/, '') + '/')) {
        if (!best || r.path.length > best.path.length) best = r;
      }
    }
    return best;
  });

  let breadcrumbParts = $derived.by(() => {
    if (!currentPath || currentPath === '/') return [];
    const base = breadcrumbRoot ? breadcrumbRoot.path.replace(/\/$/, '') : '';
    return currentPath.slice(base.length).split('/').filter(Boolean);
  });

  function rootLabel(root: { path?: string; kind: string; name: string }): string {
    const key = `explorer.root_${root.kind}`;
    const label = translate(key);
    if (label === key) return root.name;
    // When multiple roots share the same translated kind (e.g. `/media` and
    // `/mnt` both carry `kind === "media"`), disambiguate with the root path
    // so the sidebar and breadcrumb do not render two identical labels.
    if (roots.filter((r) => r.kind === root.kind).length > 1 && root.path) {
      return `${label} (${root.path})`;
    }
    return label;
  }

  // The inline editor is offered only for text/code previews that were not
  // truncated (saving a truncated preview would chop the real file).
  let canEditPreview = $derived(
    !!previewContent &&
      previewContent.previewable &&
      !previewContent.mime_type.startsWith('image/') &&
      !previewContent.is_truncated,
  );

  // Effective access mirror of the server's decision (`listing.permission` +
  // restrictions). Mutations are refused server-side; these flags keep the UI
  // from offering a control that can only fail.
  let canModify = $derived(
    !snapshotMode &&
      !!listing &&
      listing.permission !== 'deny' &&
      listing.permission !== 'read' &&
      !listing.restrictions?.disable_modification,
  );
  let canDownload = $derived(
    !!listing &&
      listing.permission !== 'deny' &&
      !listing.restrictions?.disable_download,
  );
  let canChangePermissions = $derived(
    isAdmin || (!!listing && listing.permission === 'full'),
  );
  let readOnlyNotice = $derived(
    !snapshotMode &&
      !showTrash &&
      !!listing &&
      (listing.permission === 'read' ||
        listing.permission === 'deny' ||
        !!listing.restrictions?.disable_modification),
  );

  /** Guard for every mutating action. Returns `true` when it must stop. */
  function blockedByReadOnly(): boolean {
    if (canModify) return false;
    notifyError(null, 'explorer.read_only_action');
    return true;
  }

  /** Guard for every byte-returning action (download, preview, link). */
  function blockedByDownloadRestriction(): boolean {
    if (canDownload) return false;
    notifyError(null, 'explorer.download_restricted');
    return true;
  }
  const toolbarBtn = 'grid place-items-center w-9 h-9 flex-none rounded-lg border-none bg-transparent text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)] hover:text-[var(--hv-shell-text-strong)] hv-ic';
  const efRowAction = 'grid place-items-center w-8 h-8 flex-none rounded-lg border-none bg-transparent text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)] hover:text-[var(--hv-shell-text-strong)] hv-ic';
  const efRowDanger = 'hover:bg-[var(--hv-error-bg)] hover:text-[var(--hv-error)]';
  const stateMessage = 'flex flex-col items-center gap-2 py-14 text-center text-[var(--hv-shell-text-2)]';
</script>
<PageLayout
  title={$t('explorer.title')}
  data-testid="explorer-page"
  sidebarLabel={$t('explorer.locations')}
  sidebarTestId="explorer-sidebar"
  sidebarCollapseable
  bind:sidebarCollapsed
  footerMode="status"
>
  {#snippet icon()}
    <IconFolderOpen strokeWidth={1.8} />
  {/snippet}

  {#snippet sidebar()}
    {#if roots.length > 0}
      <WindowSidebarSection label={$t('explorer.locations')}>
        {#each roots as root (root.path)}
          <WindowSidebarItem
            label={rootLabel(root)}
            class="disk-btn"
            active={!showTrash && currentPath === root.path}
            dropActive={sidebarDropTarget === root.path}
            onclick={() => loadDirectory(root.path)}
            ondragover={(e) => sidebarDragOver(e, root.path)}
            ondragleave={sidebarDragLeave}
            ondrop={(e) => sidebarDrop(e, root.path)}
          >
            {#snippet icon()}
              {#if root.kind === 'home'}<IconHome size={18} class="text-[var(--hv-shell-text-2)]" />{:else if root.kind === 'media'}<IconUsb size={18} class="text-[var(--hv-shell-text-2)]" />{:else if root.kind === 'network'}<IconNetwork size={18} class="text-[var(--hv-primary)]" />{:else if root.kind === 'appdata'}<IconServer size={18} class="text-[var(--hv-shell-text-2)]" />{:else if root.kind === 'virtualdisk'}<IconDatabase size={18} class="text-[var(--hv-primary)]" />{:else}<IconFolderOpen size={18} class="text-[var(--hv-shell-text-2)]" />{/if}
            {/snippet}
          </WindowSidebarItem>
        {/each}
      </WindowSidebarSection>
    {/if}

    <!-- Private per-user file tags (B1). The section lists the account's own
         tags — never another account's — and is shown whenever the current
         location can be tagged or the account already has tags. -->
    {#if tags.length > 0 || (currentPath && currentPath !== '/')}
    <WindowSidebarSection label={$t('explorer.tags')}>
      <form class="mx-3 flex gap-2" onsubmit={(event) => { event.preventDefault(); void addCurrentTag(); }}>
        <label class="sr-only" for="explorer-tag-input">{$t('explorer.tag_name')}</label>
        <input id="explorer-tag-input" class="min-w-0 flex-1" bind:value={tagInput} maxlength="32" placeholder={$t('explorer.tag_name')} />
        <button class="hv-ic" type="submit" aria-label={$t('explorer.add_tag')} disabled={!tagInput.trim() || currentPath === '/'}><IconPlus size={15} /></button>
      </form>
      {#if tags.length > 0}
        <label class="mx-3 flex items-center gap-2 text-t-body">
          <input type="checkbox" bind:checked={onlyThisFolder} />
          {$t('explorer.tags_this_folder_only')}
        </label>
      {/if}
      {#each tags.filter((item) => !onlyThisFolder || tagIsInCurrentFolder(item.path)) as item (`${item.path}:${item.tag}`)}
        <WindowSidebarItem
          label={`${item.tag} · ${item.path.split('/').filter(Boolean).pop() || item.path}`}
          class="disk-btn"
          active={!showTrash && currentPath === item.path}
          onclick={() => loadDirectory(item.path)}
        >
          {#snippet icon()}<IconTag size={15} class="text-[var(--hv-shell-text-2)]" />{/snippet}
          {#snippet action()}
            <button class="is-danger hv-ic" data-testid="explorer-tag-remove" aria-label={$t('explorer.remove_tag')} onclick={(event) => { event.stopPropagation(); void removeTag(item.path, item.tag); }}><IconX size={13} /></button>
          {/snippet}
        </WindowSidebarItem>
      {/each}
    </WindowSidebarSection>
    {/if}

    <!-- Read-only ISO/IMG mounting (phase B2). The panel is bounded to the
         same roots as everything else, and a mount only ever lands under the
         appliance-managed iso/ folder, so it appears as one more location. -->
    <IsoMountPanel
      selectedPath={selectionPath()}
      selectedKind={selectionKind()}
      onmounted={(point) => { void loadRoots(); void loadDirectory(point); }}
      onunmounted={(point) => {
        if (currentPath === point || currentPath.startsWith(point + '/')) {
          void loadDirectory('/');
        }
      }}
    />

    <!-- Network locations (CIFS/NFS). Admin-only: a mount carries a
         credential and runs root-owned `mount`; the server answers 403 to a
         member, so the section is not rendered for them. -->
    <RemoteMountPanel
      {isAdmin}
      askConfirm={(message) => dlg.ask(message)}
      onmounted={(point) => { void loadRoots(); void loadDirectory(point); }}
      onunmounted={(point) => {
        if (currentPath === point || currentPath.startsWith(point + '/')) {
          void loadDirectory('/');
          void loadRoots();
        }
      }}
    />

    {#if favorites.length > 0}
      <WindowSidebarSection label={$t('explorer.favorites')}>
        {#each favorites as fav (fav.path)}
          <WindowSidebarItem
            label={fav.label}
            labelClass="disk-name"
            class="disk-btn"
            active={!showTrash && currentPath === fav.path}
            dropActive={sidebarDropTarget === fav.path}
            onclick={() => loadDirectory(fav.path)}
            ondragover={(e) => sidebarDragOver(e, fav.path)}
            ondragleave={sidebarDragLeave}
            ondrop={(e) => sidebarDrop(e, fav.path)}
          >
            {#snippet icon()}<IconStarFilled size={15} class="text-[var(--hv-warning)]" />{/snippet}
            {#snippet action()}
              <button class="is-danger hv-ic" title={$t('explorer.unpin')} aria-label={$t('explorer.unpin')} onclick={() => toggleFavorite(fav.path)}><IconX size={13} /></button>
            {/snippet}
          </WindowSidebarItem>
        {/each}
      </WindowSidebarSection>
    {/if}

    {#if recents.length > 0}
      <WindowSidebarSection label={$t('explorer.recents')}>
        {#each recents as recent (recent.path)}
          <WindowSidebarItem
            label={recent.label}
            labelClass="disk-name"
            class="disk-btn"
            active={!showTrash && currentPath === recent.path}
            dropActive={sidebarDropTarget === recent.path}
            onclick={() => loadDirectory(recent.path)}
            ondragover={(e) => sidebarDragOver(e, recent.path)}
            ondragleave={sidebarDragLeave}
            ondrop={(e) => sidebarDrop(e, recent.path)}
          >
            {#snippet icon()}<IconClock size={15} class="text-[var(--hv-shell-text-2)]" />{/snippet}
          </WindowSidebarItem>
        {/each}
        <button data-testid="explorer-recents-clear" class="mx-3 mt-1 border-none bg-transparent text-c-xs text-[var(--hv-shell-text-2)] cursor-pointer hover:text-[var(--hv-shell-text-strong)] hv-ic" onclick={clearRecents}>{$t('explorer.clear_recents')}</button>
      </WindowSidebarSection>
    {/if}

    <WindowSidebarSection>
      <WindowSidebarItem
        label={$t('explorer.trash')}
        class="disk-btn"
        active={showTrash}
        onclick={openTrash}
      >
        {#snippet icon()}<IconTrash size={18} class="text-[var(--hv-shell-text-2)]" />{/snippet}
      </WindowSidebarItem>
    </WindowSidebarSection>

    <WindowSidebarSection label={$t('explorer.storage_section_title')}>
      {#if storageDisks.length > 0}
        {#if !sidebarCollapsed}
          <div class="flex items-center gap-1.5 px-3 py-1 text-c-xs text-[var(--hv-shell-text-2)]"><IconServer size={14} /> <span>{$t('explorer.category_physical_disks')}</span></div>
        {/if}
        {#each storageDisks as disk}
          {@const mountPoint = disk.mount_point}
          <WindowSidebarItem
            label={storageDiskLabel(disk)}
            detail={formatSize(disk.size)}
            class="disk-btn"
            dropActive={!!mountPoint && sidebarDropTarget === mountPoint}
            onclick={() => mountPoint ? loadDirectory(mountPoint) : null}
            ondragover={mountPoint ? (e) => sidebarDragOver(e, mountPoint) : undefined}
            ondragleave={sidebarDragLeave}
            ondrop={mountPoint ? (e) => sidebarDrop(e, mountPoint) : undefined}
          >
            {#snippet icon()}<Icon name={disk.connection_type === 'nvme' ? 'memory' : 'hard-drive'} size={18} class="text-[var(--hv-primary)]" />{/snippet}
          </WindowSidebarItem>
        {/each}
      {/if}
      {#if disks}
        {#if disks.external && disks.external.length > 0}
          {#if !sidebarCollapsed}
            <div class="flex items-center gap-1.5 px-3 py-1 text-c-xs text-[var(--hv-shell-text-2)]"><IconUsb size={14} /> <span>{$t('explorer.category_external_media')}</span></div>
          {/if}
          {#each disks.external as disk}
            <WindowSidebarItem
              label={disk.mount_point}
              detail={formatSize(disk.size_bytes)}
              class="disk-btn"
              dropActive={sidebarDropTarget === disk.mount_point}
              onclick={() => navigateToDisk(disk)}
              ondragover={(e) => sidebarDragOver(e, disk.mount_point)}
              ondragleave={sidebarDragLeave}
              ondrop={(e) => sidebarDrop(e, disk.mount_point)}
            >
              {#snippet icon()}<IconUsb size={18} class="text-[var(--hv-warning)]" />{/snippet}
              {#snippet action()}
                <button class="is-danger hv-ic" title={$t('explorer.eject')} aria-label={$t('explorer.eject')} onclick={() => ejectDrive(disk.mount_point)}><IconPlayerEject size={14} /></button>
              {/snippet}
            </WindowSidebarItem>
          {/each}
        {/if}
        {#if disks.network && disks.network.length > 0}
          {#if !sidebarCollapsed}
            <div class="flex items-center gap-1.5 px-3 py-1 text-c-xs text-[var(--hv-shell-text-2)]"><IconCloud size={14} /> <span>{$t('explorer.category_network_storage')}</span></div>
          {/if}
          {#each disks.network as disk}
            <WindowSidebarItem label={disk.mount_point} detail={formatSize(disk.size_bytes)} class="disk-btn" dropActive={sidebarDropTarget === disk.mount_point} onclick={() => navigateToDisk(disk)} ondragover={(e) => sidebarDragOver(e, disk.mount_point)} ondragleave={sidebarDragLeave} ondrop={(e) => sidebarDrop(e, disk.mount_point)}>
              {#snippet icon()}<IconCloudUpload size={18} class="text-[var(--hv-app-dashboard-c)]" />{/snippet}
            </WindowSidebarItem>
          {/each}
        {/if}
        {#if disks.cloud && disks.cloud.length > 0}
          {#if !sidebarCollapsed}
            <div class="flex items-center gap-1.5 px-3 py-1 text-c-xs text-[var(--hv-shell-text-2)]"><IconCloudCheck size={14} /> <span>{$t('explorer.category_cloud_services')}</span></div>
          {/if}
          {#each disks.cloud as disk}
            <WindowSidebarItem label={disk.mount_point} detail={formatSize(disk.size_bytes)} class="disk-btn" dropActive={sidebarDropTarget === disk.mount_point} onclick={() => navigateToDisk(disk)} ondragover={(e) => sidebarDragOver(e, disk.mount_point)} ondragleave={sidebarDragLeave} ondrop={(e) => sidebarDrop(e, disk.mount_point)}>
              {#snippet icon()}<IconCloud size={18} class="text-[var(--hv-info)]" />{/snippet}
            </WindowSidebarItem>
          {/each}
        {/if}
        {#if disks.raid && disks.raid.length > 0}
          {#if !sidebarCollapsed}
            <div class="flex items-center gap-1.5 px-3 py-1 text-c-xs text-[var(--hv-shell-text-2)]"><IconShield size={14} /> <span>{$t('explorer.category_raid_arrays')}</span></div>
          {/if}
          {#each disks.raid as disk}
            <WindowSidebarItem label={disk.mount_point} detail={formatSize(disk.size_bytes)} class="disk-btn" dropActive={sidebarDropTarget === disk.mount_point} onclick={() => navigateToDisk(disk)} ondragover={(e) => sidebarDragOver(e, disk.mount_point)} ondragleave={sidebarDragLeave} ondrop={(e) => sidebarDrop(e, disk.mount_point)}>
              {#snippet icon()}<IconShieldCheckered size={18} class="text-[var(--hv-success)]" />{/snippet}
            </WindowSidebarItem>
          {/each}
        {/if}
      {:else}
        <div class="flex flex-col gap-2 px-3 py-2 text-xs text-[var(--hv-shell-text-2)]" role="status">
          <span class="sr-only">{$t('explorer.loading')}</span>
          <span class="hv-skeleton-text block" style="width: 70%" aria-hidden="true"></span>
          <span class="hv-skeleton-text block" style="width: 55%" aria-hidden="true"></span>
          <span class="hv-skeleton-text block" style="width: 62%" aria-hidden="true"></span>
        </div>
      {/if}
    </WindowSidebarSection>
  {/snippet}

  <div data-testid="explorer-toolbar" class="flex items-center gap-1.5 px-3 py-2 border-b border-[var(--hv-shell-border)] bg-[var(--hv-shell-fill)] flex-wrap">
    <button data-testid="explorer-back" class={toolbarBtn} onclick={navigateToParent} disabled={!listing || (!listing.parent && currentPath === '/')} title={$t('explorer.back')} aria-label={$t('explorer.back')}><IconArrowUp size={16} /></button>
    {#if !snapshotMode && !showTrash && listing}
      <button class={cn(toolbarBtn, isFavorite(currentPath) && 'text-[var(--hv-warning)]')} data-testid="explorer-pin" class:active={isFavorite(currentPath)} onclick={() => toggleFavorite(currentPath)} disabled={currentPath === '/'} title={isFavorite(currentPath) ? $t('explorer.unpin') : $t('explorer.pin')}>{#if isFavorite(currentPath)}<IconStarFilled size={16} />{:else}<IconStar size={16} />{/if}</button>
    {/if}
    {#if !showTrash}
      <div data-testid="explorer-history" class="relative">
        <button class={cn(toolbarBtn, (showSnapshots || snapshotMode) && 'text-[var(--hv-primary)]')} data-testid="explorer-history-btn" class:active={showSnapshots || snapshotMode} onclick={toggleSnapshots} title={$t('explorer.history')} aria-label={$t('explorer.history')}><IconHistory size={16} /></button>
        {#if showSnapshots}
          <div data-testid="explorer-history-menu" class="absolute top-full left-0 mt-1 z-[var(--hv-z-dropdown)] w-56 rounded-2xl bg-[var(--hv-shell-glass)] border border-[var(--hv-shell-border)] shadow-[var(--hv-shell-shadow-card)] p-1.5">
            {#if snapshotsLoading}
              <div data-testid="explorer-history-empty" class="px-3 py-4 text-xs text-[var(--hv-shell-text-2)]">{$t('explorer.loading')}</div>
            {:else if snapshots.length === 0}
              <div data-testid="explorer-history-empty" class="px-3 py-4 text-xs text-[var(--hv-shell-text-2)]">{$t('explorer.no_snapshots')}</div>
            {:else}
              {#each snapshots as snap (snap.name)}
                <button class="w-full flex items-center justify-between gap-2 px-3 py-2 rounded-lg text-left border-none bg-transparent cursor-pointer hover:bg-[var(--hv-subtle-hover)]" onclick={() => enterSnapshot(snap)}>
                  <span class="text-c-base font-medium text-[var(--hv-shell-text-strong)] truncate">{snap.name}</span>
                  <span class="text-c-xs text-[var(--hv-shell-text-2)] flex-none">{formatSnapDate(snap.created)}</span>
                </button>
              {/each}
            {/if}
          </div>
        {/if}
      </div>
    {/if}
    {#if !showTrash}
      <button data-testid="explorer-rewind-btn" class={cn(toolbarBtn, showRewind && 'text-[var(--hv-primary)]')} class:active={showRewind} onclick={() => openRewindFor(currentPath, currentPath)} title={$t('explorer.rewind')} aria-label={$t('explorer.rewind')}><IconClock size={16} /></button>
      <button data-testid="explorer-network-btn" class={cn(toolbarBtn, showNetwork && 'text-[var(--hv-primary)]')} onclick={openNetwork} title={$t('explorer.network')} aria-label={$t('explorer.network')}><IconServer size={16} /></button>
      {#if isAdmin}
        <button data-testid="explorer-format-btn" class={toolbarBtn} onclick={() => { formatError = ''; showFormat = true; }} title={$t('explorer.format_drive')} aria-label={$t('explorer.format_drive')}><IconDatabase size={16} /></button>
        <button data-testid="explorer-instant-copy-btn" class={toolbarBtn} onclick={openInstantCopy} title={$t('explorer.instant_copy_title')} aria-label={$t('explorer.instant_copy_title')}><IconBolt size={16} /></button>
      {/if}
    {/if}
    <div data-testid="explorer-breadcrumb" class="flex items-center gap-0.5 flex-1 min-w-0 px-1 overflow-hidden">
      {#if breadcrumbRoot}
        <button class="px-2 py-1 rounded-lg border-none bg-transparent text-c-base font-medium text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)]" onclick={() => breadcrumbRoot && loadDirectory(breadcrumbRoot.path)}>{rootLabel(breadcrumbRoot)}</button>
      {:else}
        <button class="px-2 py-1 rounded-lg border-none bg-transparent text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)]" onclick={() => loadDirectory('/')}><IconHome size={14} /></button>
      {/if}
      {#each breadcrumbParts as part, i}
        <span class="text-[var(--hv-shell-text-3)]">/</span>
        <button class="px-2 py-1 rounded-lg border-none bg-transparent text-c-base font-medium text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)]" onclick={() => { const base = breadcrumbRoot ? breadcrumbRoot.path.replace(/\/$/, '') : ''; loadDirectory(base + '/' + breadcrumbParts.slice(0, i + 1).join('/')); }}>{part}</button>
      {/each}
    </div>
    <!-- Page-level actions live in the file toolbar, never in the window
         header bar (which is icon + title + window controls only). -->
    {#if !snapshotMode}
      <Button onclick={() => { newFolderName = ''; showNewFolder = true; }} disabled={!canModify}>
        <IconFolderPlus size={16} />
        <span>{$t('explorer.new_folder')}</span>
      </Button>
      <Button variant="ghost" onclick={triggerUpload} disabled={uploading || !canModify}>
        <IconUpload size={16} />
        <span>{$t('explorer.upload')}</span>
      </Button>
    {/if}
    <div class="flex flex-wrap items-center gap-1.5 ml-auto min-w-0">
      <div class="relative flex items-center">
        <IconSearch size={14} class="absolute left-2.5 text-[var(--hv-shell-text-3)]" />
        <input type="search" data-testid="explorer-search-input" class="h-9 w-44 pl-8 pr-7 rounded-lg border border-[var(--hv-shell-border)] bg-[var(--hv-shell-glass)] text-c-base outline-none focus:border-[var(--hv-primary)]" placeholder={$t('explorer.search_placeholder')} value={searchQuery} oninput={(e) => handleSearchInput((e.target as HTMLInputElement).value)} />
        {#if searching}
          <IconLoader size={14} class="absolute right-2 animate-spin text-[var(--hv-shell-text-3)]" />
        {:else if searchQuery}
          <button data-testid="explorer-search-clear" class="absolute right-1.5 border-none bg-transparent text-[var(--hv-shell-text-2)] cursor-pointer hv-ic-abs" onclick={clearSearch} title={$t('explorer.search_clear')} aria-label={$t('explorer.search_clear')}><IconX size={14} /></button>
        {/if}
      </div>
      {#if searchResults !== null}
        <span class="text-c-xs text-[var(--hv-shell-text-2)]">{$t('explorer.search_results_count', { count: String(searchResults.length) })}</span>
      {/if}
      <button data-testid="explorer-fuzzy-toggle" class={cn(toolbarBtn, fuzzySearch && 'bg-[var(--hv-primary-light)] text-[var(--hv-primary-700)]')} class:active={fuzzySearch} aria-pressed={fuzzySearch} onclick={() => { fuzzySearch = !fuzzySearch; if (searchQuery.trim()) runSearch(searchQuery.trim()); }} title={$t('explorer.fuzzy_search')} aria-label={$t('explorer.fuzzy_search')}><span class="text-sm font-bold" aria-hidden="true">≈</span></button>
      <button
        data-testid="explorer-transfers-btn"
        class={cn(toolbarBtn, 'relative')}
        aria-label={$t('explorer.transfers')}
        title={$t('explorer.transfers')}
        onclick={() => { showTransfers = true; }}
      >
        <IconArrowsExchange size={16} />
        {#if transferCount > 0}
          <span
            data-testid="explorer-transfers-badge"
            class="absolute -top-1 -right-1 min-w-4 rounded-full bg-[var(--hv-primary)] px-1 text-center text-c-xs font-semibold leading-4 text-[var(--hv-on-primary)]"
            aria-hidden="true"
          >{transferCount}</span>
        {/if}
      </button>
      <div data-testid="explorer-view-toggle" class="flex gap-0.5">
        <button class={cn(toolbarBtn, view === 'list' && 'bg-[var(--hv-primary-light)] text-[var(--hv-primary-700)]')} class:active={view === 'list'} data-testid="explorer-view-list" onclick={() => view = 'list'} title={$t('explorer.view_list')}><IconList size={16} /></button>
        <button class={cn(toolbarBtn, view === 'grid' && 'bg-[var(--hv-primary-light)] text-[var(--hv-primary-700)]')} class:active={view === 'grid'} data-testid="explorer-view-grid" onclick={() => view = 'grid'} title={$t('explorer.view_grid')}><IconLayoutGrid size={16} /></button>
      </div>
      {#if selected.size > 0}
        <span class="text-c-xs text-[var(--hv-shell-text-2)]">{$t('explorer.selected_count', { count: String(selected.size) })}</span>
        <button class={toolbarBtn} onclick={() => promptDestination('copy')} title={snapshotMode ? $t('explorer.restore_here') : $t('explorer.copy')}><IconCopy size={16} /></button>
        {#if !snapshotMode}
          <button class={toolbarBtn} onclick={() => promptDestination('move')} disabled={!canModify} title={$t('explorer.move')}><IconFolderMinus size={16} /></button>
          <button data-testid="explorer-compress" class={toolbarBtn} onclick={openCompress} disabled={!canModify} title={$t('explorer.compress_selection')} aria-label={$t('explorer.compress_selection')}><IconFileZip size={16} /></button>
          <button class={cn(toolbarBtn, 'hover:bg-[var(--hv-error-bg)] hover:text-[var(--hv-error)]')} onclick={() => handleDelete()} disabled={!canModify} title={$t('explorer.delete_to_trash')}><IconTrash size={16} /></button>
        {/if}
      {/if}
      <input type="file" multiple bind:this={fileInputEl} onchange={handleUploadFile} style="display: none;" />
    </div>
  </div>

  {#if snapshotMode}
    <div class="flex items-center gap-2 px-4 py-2 bg-[var(--hv-primary-light)] border-b border-[var(--hv-primary)]/30 text-sm text-[var(--hv-primary-700)]">
      <IconHistory size={16} />
      <span>{$t('explorer.snapshot_readonly')}</span>
      <Button variant="ghost" onclick={exitSnapshot} class="ml-auto"><IconArrowBackUp size={14} /> {$t('explorer.snapshot_exit')}</Button>
    </div>
  {/if}

  {#if readOnlyNotice}
    <div data-testid="explorer-readonly-banner" class="flex items-center gap-2 px-4 py-2 bg-[var(--hv-warning-bg)] border-b border-[var(--hv-warning)]/30 text-sm text-[var(--hv-shell-text-strong)]" role="status">
      <IconLock size={16} aria-hidden="true" />
      <span>{$t('explorer.read_only_notice')}</span>
    </div>
  {/if}

  {#if uploading || jobProgress}
    <div class="flex items-center gap-2 px-4 py-2 bg-[var(--hv-shell-fill)] border-b border-[var(--hv-shell-border)] text-sm text-[var(--hv-shell-text-2)]">
      <IconLoader size={16} class="animate-spin" />
      <span>{jobProgress ? (jobProgress.message || $t('explorer.working')) : $t('explorer.uploading', { percent: String(uploadProgress) })}</span>
      {#if !jobProgress && uploadTotal > 0}
        <span data-testid="explorer-upload-bytes" class="text-c-xs text-[var(--hv-shell-text-3)]">
          {transferDetailLine({ bytes_processed: uploadLoaded, bytes_total: uploadTotal }, { language: $languageStore, etaLabel: $t('explorer.transfer_eta_left') })}
        </span>
      {/if}
      <div class="flex-1 h-1.5 rounded-full bg-[var(--hv-shell-border-soft)] overflow-hidden">
        <div class="h-full bg-[var(--hv-primary)]" style="width: {jobProgress ? jobProgress.progress : uploadProgress}%"></div>
      </div>
    </div>
  {/if}

  <!-- The marquee (rubber-band) selection is a pointer-only enhancement on
       top of the file rows/buttons: onmousedown starts a drag rectangle over
       empty space and never replaces a keyboard path (rows/grids are
       buttons, reachable and selectable with Tab + Enter). The region stays
       announced along with its drag listeners. -->
  <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
  <div data-testid="explorer-file-area" class:drag-active={isDraggingOver} class="relative flex-1 min-h-0 overflow-y-auto" bind:this={fileAreaEl} onmousedown={onFileAreaMouseDown} ondragover={handleDragOver} ondragenter={handleDragEnter} ondragleave={handleDragLeave} ondrop={handleDrop} role="region" aria-label={$t('explorer.drop_zone_label')}>
    {#if marquee}
      <div data-testid="explorer-marquee" class="pointer-events-none absolute z-20 border border-[var(--hv-primary)] bg-[var(--hv-primary-light)]/60" style={marqueeStyle()} aria-hidden="true"></div>
    {/if}
    {#if showTrash}
      <div data-testid="explorer-trash-toolbar" class="flex items-center justify-between gap-2 px-4 py-3">
        <h3 class="m-0 text-c-card-title font-semibold text-[var(--hv-shell-text-strong)]">{$t('explorer.trash')}</h3>
        <Button variant="ghost" onclick={emptyTrash} disabled={trashItems.length === 0}><IconTrash size={14} /> {$t('explorer.empty_trash')}</Button>
      </div>
      {#if isAdmin}
        <div data-testid="explorer-trash-retention" class="mx-4 mb-3 rounded-xl border border-[var(--hv-shell-border)] bg-[var(--hv-shell-border-soft)]">
          <button
            type="button"
            data-testid="explorer-trash-retention-toggle"
            class="flex w-full items-center justify-between gap-2 bg-transparent border-0 px-3 py-2.5 cursor-pointer text-left"
            aria-expanded={showRetention}
            onclick={() => (showRetention = !showRetention)}
          >
            <span class="text-c-base font-semibold text-[var(--hv-shell-text-strong)]">{$t('explorer.retention_title')}</span>
            <span class="text-c-xs text-[var(--hv-shell-text-2)]">{showRetention ? $t('explorer.retention_hide') : $t('explorer.retention_show')}</span>
          </button>
          {#if showRetention}
            <div class="flex flex-col gap-3 px-3 pb-3">
              <p class="m-0 text-c-xs text-[var(--hv-shell-text-2)] leading-relaxed">{$t('explorer.retention_desc')}</p>
              <label class="flex flex-wrap items-center justify-between gap-2 text-c-base text-[var(--hv-shell-text)]">
                <span>{$t('explorer.retention_days_label')}</span>
                <select
                  data-testid="explorer-trash-retention-days"
                  class="h-10 min-w-[150px] rounded-lg border border-[var(--hv-shell-border-strong)] bg-[var(--hv-shell-card)] px-3 text-sm outline-none focus:border-[var(--hv-primary)]"
                  bind:value={retentionDaysDraft}
                >
                  <option value={0}>{$t('explorer.retention_forever')}</option>
                  <option value={7}>{$t('explorer.retention_days_value', { count: '7' })}</option>
                  <option value={30}>{$t('explorer.retention_days_value', { count: '30' })}</option>
                  <option value={90}>{$t('explorer.retention_days_value', { count: '90' })}</option>
                </select>
              </label>
              <label class="flex flex-wrap items-center justify-between gap-2 text-c-base text-[var(--hv-shell-text)]">
                <span>{$t('explorer.retention_size_label')}</span>
                <input
                  data-testid="explorer-trash-retention-size"
                  class="h-10 w-[150px] rounded-lg border border-[var(--hv-shell-border-strong)] bg-[var(--hv-shell-card)] px-3 text-sm outline-none focus:border-[var(--hv-primary)]"
                  type="number"
                  min="0"
                  step="1"
                  bind:value={maxSizeGbDraft}
                />
              </label>
              <div class="flex flex-wrap gap-2">
                <Button variant="primary" onclick={saveTrashPolicy} disabled={retentionSaving}>{$t('explorer.retention_save')}</Button>
                <Button variant="ghost" onclick={purgeTrashNow} disabled={purging}>{$t('explorer.purge_now')}</Button>
              </div>
            </div>
          {/if}
        </div>
      {/if}
      {#if trashLoading}
        <div data-testid="explorer-state-message" class={stateMessage} role="status">
          <span class="sr-only">{$t('explorer.loading')}</span>
          {#each Array(5) as _, i}
            <span class="hv-skeleton-text block" style="width: {45 + ((i * 31 + 17) % 36)}%" aria-hidden="true"></span>
          {/each}
        </div>
      {:else if trashItems.length === 0}
        <div data-testid="explorer-state-message" class={stateMessage}><IconTrash size={40} /><p class="m-0">{$t('explorer.trash_empty')}</p></div>
      {:else}
        <div data-testid="explorer-file-table" class="px-4">
          {#each trashItems as item (item.id)}
            <div data-testid="explorer-file-row" class="grid grid-cols-[minmax(0,1fr)_auto_auto_auto] items-center gap-3 px-3 py-2 border-b border-[var(--hv-shell-border-soft)]">
              <span class="flex items-center gap-2 min-w-0"><Icon name={item.is_directory ? 'folder' : 'insert_drive_file'} size={18} class="text-[var(--hv-shell-text-2)]" /><span class="min-w-0"><span class="block text-c-base font-medium text-[var(--hv-shell-text-strong)] truncate">{item.name}</span><span class="block text-c-xs text-[var(--hv-shell-text-2)] truncate">{item.original_path}</span></span></span>
              <span class="text-xs text-[var(--hv-shell-text-2)]">{item.is_directory ? '—' : formatSize(item.size_bytes)}</span>
              <span class="text-xs text-[var(--hv-shell-text-2)]">{item.deleted_at}</span>
              <span class="flex gap-1"><button class={efRowAction} onclick={() => restoreTrash(item)} title={$t('explorer.restore')} aria-label={$t('explorer.restore')}><IconRefresh size={14} /></button><button class={cn(efRowAction, efRowDanger)} onclick={() => purgeTrash(item)} title={$t('explorer.purge')} aria-label={$t('explorer.purge')}><IconTrash size={14} /></button></span>
            </div>
          {/each}
        </div>
      {/if}
    {:else}
    {#if !loading && !error && listing && searchResults === null && !showTrash && !snapshotMode && currentPath === '/'}
      <ExplorerWidget onopen={(p) => loadDirectory(p)} />
    {/if}
    {#if isDraggingOver}
      <div class="absolute inset-0 z-10 flex flex-col items-center justify-center gap-2 bg-[var(--hv-primary-light)]/70">
        <IconUpload size={40} />
        <p>{$t('explorer.drop_here')}</p>
      </div>
    {/if}
    {#if loading}
      <div data-testid="explorer-state-message" class={stateMessage} role="status">
        <span class="sr-only">{$t('explorer.loading')}</span>
        {#each Array(5) as _, i}
          <span class="hv-skeleton-text block" style="width: {45 + ((i * 31 + 17) % 36)}%" aria-hidden="true"></span>
        {/each}
      </div>
    {:else if error}
      <div data-testid="explorer-state-error" class={stateMessage}><IconAlertCircle size={32} /><p class="m-0">{error}</p><Button variant="ghost" onclick={() => loadDirectory(currentPath)}>{$t('explorer.retry')}</Button></div>
    {:else if listing}
      {#if view === 'list'}
        <div data-testid="explorer-file-table" class="px-4">
          <div data-testid="explorer-file-header" class="grid grid-cols-[minmax(0,1fr)_auto_auto_auto_auto] items-center gap-3 px-3 py-2 border-b border-[var(--hv-shell-border)]">
            <button class="sort-btn border-none bg-transparent rounded-lg text-c-xs font-bold uppercase tracking-wide text-[var(--hv-shell-text-2)] cursor-pointer" onclick={() => { sortBy = 'name'; sortDir = sortDir === 'asc' ? 'desc' : 'asc'; }}>{$t('explorer.col_name')} {sortBy === 'name' ? (sortDir === 'asc' ? '\u25B2' : '\u25BC') : ''}</button>
            <button class="sort-btn border-none bg-transparent rounded-lg text-c-xs font-bold uppercase tracking-wide text-[var(--hv-shell-text-2)] cursor-pointer" onclick={() => { sortBy = 'size'; sortDir = sortDir === 'asc' ? 'desc' : 'asc'; }}>{$t('explorer.col_size')} {sortBy === 'size' ? (sortDir === 'asc' ? '\u25B2' : '\u25BC') : ''}</button>
            <button class="sort-btn border-none bg-transparent rounded-lg text-c-xs font-bold uppercase tracking-wide text-[var(--hv-shell-text-2)] cursor-pointer" onclick={() => { sortBy = 'modified'; sortDir = sortDir === 'asc' ? 'desc' : 'asc'; }}>{$t('explorer.modified')} {sortBy === 'modified' ? (sortDir === 'asc' ? '\u25B2' : '\u25BC') : ''}</button>
            <span class="text-c-xs font-bold uppercase tracking-wide text-[var(--hv-shell-text-2)]">{$t('explorer.permissions')}</span>
            <span class="text-c-xs font-bold uppercase tracking-wide text-[var(--hv-shell-text-2)]">{$t('explorer.col_actions')}</span>
          </div>
          {#each visibleEntries as entry, vi (entry.path)}
            <div data-testid="explorer-file-row" data-path={entry.path} draggable="true" ondragstart={(e) => onRowDragStart(e, entry)} ondragend={endInternalDrag} ondragover={entry.is_directory ? onFolderDragOver : undefined} ondrop={entry.is_directory ? (e) => onFolderDrop(e, entry.path) : undefined} class:selected={selected.has(entry.path)} class="grid grid-cols-[minmax(0,1fr)_auto_auto_auto_auto] items-center gap-3 px-3 py-2 border-b border-[var(--hv-shell-border-soft)] cursor-pointer hover:bg-[var(--hv-subtle-hover)]" onclick={(e) => handleRowClick(entry, sortedEntries.indexOf(entry), e)} onkeydown={(e) => activateOnEnterOrSpace(e, () => navigateToEntry(entry))} role="button" tabindex="0" aria-label={entry.name}>
              <span class="flex items-center gap-3 min-w-0">
                <span class="grid place-items-center w-7 h-7 rounded-badge bg-[var(--hv-shell-card)] flex-none">
                  <Icon name={getFileIcon(entry)} size={16} className={entry.is_directory ? 'folder-icon' : ''} class="text-[var(--hv-shell-text-2)]" />
                </span>
                <span class="text-c-base text-[var(--hv-shell-text-strong)] truncate">{entry.name}</span>
              </span>
              <span class="text-xs text-[var(--hv-shell-text-2)]">{entry.is_directory ? '\u2014' : formatSize(entry.size_bytes)}</span>
              <span class="text-xs text-[var(--hv-shell-text-2)]">{entry.modified}</span>
              <span class="text-xs text-[var(--hv-shell-text-2)]">{entry.permissions}</span>
              <span class="flex gap-1">
                {#if !entry.is_directory}
                  <button class={efRowAction} data-testid="explorer-row-download" onclick={(e) => { e.stopPropagation(); handleDownload(entry); }} disabled={!canDownload} title={$t('explorer.download')} aria-label={$t('explorer.download')}><IconDownload size={14} /></button>
                  {#if !snapshotMode}
                    <button class={efRowAction} data-testid="explorer-row-share-link" onclick={(e) => { e.stopPropagation(); openShareLink(entry); }} disabled={!canDownload} title={$t('explorer.share_link')} aria-label={$t('explorer.share_link')}><IconShare size={14} /></button>
                  {/if}
                  {#if isText(entry.name) || isImage(entry.name)}
                    <button class={efRowAction} data-testid="explorer-row-preview" onclick={(e) => { e.stopPropagation(); handlePreview(entry); }} disabled={!canDownload} title={$t('explorer.preview')} aria-label={$t('explorer.preview')}><IconEye size={14} /></button>
                  {/if}
                  <button class={efRowAction} data-testid="explorer-row-rewind" onclick={(e) => { e.stopPropagation(); openRewindFor(entry.path, entry.name); }} title={$t('explorer.rewind')} aria-label={$t('explorer.rewind')}><IconClock size={14} /></button>
                  {#if isArchive(entry.name) && !snapshotMode}
                    <button class={efRowAction} data-testid="explorer-row-extract" onclick={(e) => { e.stopPropagation(); handleExtract(entry); }} title={$t('explorer.extract')} aria-label={$t('explorer.extract')}><IconArchive size={14} /></button>
                  {/if}
                {/if}
                {#if entry.is_directory && !snapshotMode}
                  <button class={efRowAction} data-testid="explorer-row-share" onclick={(e) => { e.stopPropagation(); shareFolder(entry); }} title={$t('explorer.share')} aria-label={$t('explorer.share')}><IconShare size={14} /></button>
                  <button class={efRowAction} data-testid="explorer-row-folder-share-link" onclick={(e) => { e.stopPropagation(); openShareLink(entry); }} disabled={!canDownload} title={$t('explorer.share_link')} aria-label={$t('explorer.share_link')}><IconLink size={14} /></button>
                  <button class={efRowAction} data-testid="explorer-row-file-request" onclick={(e) => { e.stopPropagation(); openFileRequest(entry); }} disabled={!canModify} title={$t('explorer.file_request_title')} aria-label={$t('explorer.file_request_title')}><IconInbox size={14} /></button>
                {/if}
                {#if !snapshotMode}
                  <button class={efRowAction} data-testid="explorer-row-rename" onclick={(e) => { e.stopPropagation(); openRename(entry); }} disabled={!canModify} title={$t('explorer.rename')} aria-label={$t('explorer.rename')}><IconPencil size={14} /></button>
                  <button class={efRowAction} data-testid="explorer-row-permissions" onclick={(e) => { e.stopPropagation(); openPermissions(entry); }} title={$t('explorer.permissions')} aria-label={$t('explorer.permissions')}><IconLock size={14} /></button>
                  <button class={cn(efRowAction, efRowDanger)} data-testid="explorer-row-delete" onclick={(e) => { e.stopPropagation(); handleDelete(entry); }} disabled={!canModify} title={$t('explorer.delete_to_trash')} aria-label={$t('explorer.delete_to_trash')}><IconTrash size={14} /></button>
                {/if}
              </span>
            </div>
          {/each}
          {#if sortedEntries.length === 0}
            <div data-testid="explorer-state-message" class={stateMessage}><IconFolderOpen size={40} /><p class="m-0">{searchResults !== null ? $t('explorer.search_no_results', { query: searchQuery }) : $t('explorer.empty_folder')}</p></div>
          {/if}
          {#if visibleLimit < sortedEntries.length}
            <div bind:this={sentinelEl} class="flex justify-center py-3">
              <Button variant="ghost" onclick={() => visibleLimit += VIRTUAL_PAGE}>{$t('explorer.show_more', { remaining: String(sortedEntries.length - visibleLimit) })}</Button>
            </div>
          {/if}
        </div>
      {:else}
        <div data-testid="explorer-file-grid" class="grid gap-2 p-4 [grid-template-columns:repeat(auto-fill,minmax(110px,1fr))]">
          {#each visibleEntries as entry, vi (entry.path)}
            <button data-testid="explorer-grid-item" data-path={entry.path} draggable="true" ondragstart={(e) => onRowDragStart(e, entry)} ondragend={endInternalDrag} ondragover={entry.is_directory ? onFolderDragOver : undefined} ondrop={entry.is_directory ? (e) => onFolderDrop(e, entry.path) : undefined} class:selected={selected.has(entry.path)} class="flex flex-col items-center gap-1.5 p-3 rounded-lg border border-transparent bg-transparent cursor-pointer hover:bg-[var(--hv-subtle-hover)] text-center" onclick={(e) => handleRowClick(entry, sortedEntries.indexOf(entry), e)}>
              {#if !entry.is_directory && isImage(entry.name)}
                <img class="w-12 h-12 object-cover rounded-lg" src={api.getThumbnailUrl(entry.path, thumbnailTicket)} alt={entry.name} loading="lazy" onerror={(e) => { (e.target as HTMLImageElement).style.display = 'none'; (e.target as HTMLImageElement).nextElementSibling?.classList.remove('explorer-grid-icon--hidden'); }} />
                <span class="explorer-grid-icon explorer-grid-icon--hidden"><Icon name="image" size={48} /></span>
              {:else}
                <Icon name={getFileIcon(entry)} size={48} className={entry.is_directory ? 'folder-icon' : ''} />
              {/if}
              <span class="text-c-sm text-[var(--hv-shell-text-strong)] leading-tight break-words">{entry.name}</span>
              <span class="text-micro text-[var(--hv-shell-text-2)]">{entry.is_directory ? $t('explorer.folder_label') : formatSize(entry.size_bytes)}</span>
            </button>
          {/each}
          {#if sortedEntries.length === 0}
            <div data-testid="explorer-state-message" class={stateMessage}><IconFolderOpen size={40} /><p class="m-0">{searchResults !== null ? $t('explorer.search_no_results', { query: searchQuery }) : $t('explorer.empty_folder')}</p></div>
          {/if}
          {#if visibleLimit < sortedEntries.length}
            <div bind:this={sentinelEl} class="flex justify-center py-3 [grid-column:1/-1]">
              <Button variant="ghost" onclick={() => visibleLimit += VIRTUAL_PAGE}>{$t('explorer.show_more', { remaining: String(sortedEntries.length - visibleLimit) })}</Button>
            </div>
          {/if}
        </div>
      {/if}
    {/if}
    {/if}
  </div>

  {#snippet footer()}
    {#if listing && !showTrash}
      <span data-testid="explorer-footer" class="flex items-center gap-2 min-w-0">
        <span>{$t('explorer.footer_summary', { dirs: String(listing.directory_count), files: String(listing.file_count) })}</span>
        {#if listing.total_size > 0}<span>&middot; {formatSize(listing.total_size)}</span>{/if}
        {#if listing.truncated}<span class="text-[var(--hv-warning)]">&middot; {$t('explorer.listing_truncated')}</span>{/if}
      </span>
      {#if selected.size > 0}
        <span data-testid="explorer-selection-summary">{$t('explorer.selected_count', { count: String(selected.size) })}</span>
      {/if}
    {/if}
  {/snippet}
</PageLayout><!-- New folder modal -->
<Modal open={showNewFolder} title={$t('explorer.new_folder')} size="sm" onclose={() => { showNewFolder = false; newFolderName = ''; }}>
  <p class="m-0 mb-2 text-xs text-[var(--hv-shell-text-2)]">{$t('explorer.in_folder', { path: currentPath })}</p>
  <input type="text" class="w-full h-11 px-3 border border-[var(--hv-shell-border-strong)] rounded-lg bg-[var(--hv-shell-border-soft)] text-sm outline-none focus:border-[var(--hv-primary)]" data-testid="explorer-new-folder-input" bind:value={newFolderName} placeholder={$t('explorer.folder_name_placeholder')} onkeydown={(e) => { if (e.key === 'Enter') handleMkdir(); }} />
  {#if newFolderName.trim() && validateEntryName(newFolderName)}
    <p class="mt-2 mb-0 text-xs text-[var(--hv-error)]" role="alert" data-testid="explorer-name-error">{validateEntryName(newFolderName)}</p>
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => { showNewFolder = false; newFolderName = ''; }}>{$t('common.cancel')}</Button>
      <Button variant="primary" onclick={handleMkdir} disabled={!!validateEntryName(newFolderName)}>{$t('common.create')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- Compress modal -->
<Modal open={showCompress} title={$t('explorer.compress_selection')} size="sm" onclose={() => showCompress = false}>
  <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mb-1" for="compressName">{$t('explorer.archive_name')}</label>
  <input id="compressName" type="text" class="w-full h-11 px-3 border border-[var(--hv-shell-border-strong)] rounded-lg bg-[var(--hv-shell-border-soft)] text-sm outline-none focus:border-[var(--hv-primary)]" bind:value={compressName} onkeydown={(e) => { if (e.key === 'Enter') handleCompress(); }} />
  <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mt-3 mb-1" for="compressFormat">{$t('explorer.archive_format')}</label>
  <select id="compressFormat" class="w-full h-11 px-3 border border-[var(--hv-shell-border-strong)] rounded-lg bg-[var(--hv-shell-border-soft)] text-sm outline-none focus:border-[var(--hv-primary)]" bind:value={compressFormat}>
    <option value="tar.gz">tar.gz</option>
    <option value="zip">zip</option>
  </select>
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => showCompress = false}>{$t('common.cancel')}</Button>
      <Button variant="primary" onclick={handleCompress}>{$t('explorer.compress_selection')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- Rename modal -->
<Modal open={showRename && !!renameTarget} title={$t('explorer.rename')} size="sm" onclose={() => showRename = false}>
  {#if renameTarget}
    <p class="m-0 mb-2 text-xs text-[var(--hv-shell-text-2)]">{renameTarget.path}</p>
    <input type="text" class="w-full h-11 px-3 border border-[var(--hv-shell-border-strong)] rounded-lg bg-[var(--hv-shell-border-soft)] text-sm outline-none focus:border-[var(--hv-primary)]" data-testid="explorer-rename-input" bind:value={renameName} onkeydown={(e) => { if (e.key === 'Enter') handleRename(); }} />
    {#if renameName.trim() && validateEntryName(renameName)}
      <p class="mt-2 mb-0 text-xs text-[var(--hv-error)]" role="alert" data-testid="explorer-name-error">{validateEntryName(renameName)}</p>
    {/if}
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => showRename = false}>{$t('common.cancel')}</Button>
      <Button variant="primary" onclick={handleRename} disabled={!!validateEntryName(renameName)}>{$t('explorer.rename')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- Permissions modal -->
<Modal open={showPermissions && !!chmodTarget} title={$t('explorer.change_permissions')} size="sm" onclose={() => showPermissions = false}>
  {#if chmodTarget}
    <p class="m-0 mb-2 text-xs text-[var(--hv-shell-text-2)]">{chmodTarget.path}</p>
    <p class="m-0 mb-2 text-xs text-[var(--hv-shell-text-2)]">{$t('explorer.current_mode', { mode: chmodTarget.permissions })}</p>
    <p class="m-0 mb-2 text-xs text-[var(--hv-shell-text-2)]" data-testid="explorer-effective-permission">
      {$t('explorer.effective_permission', { level: listing?.permission ?? 'read' })}
    </p>
    {#if canChangePermissions}
      <input type="text" class="w-full h-11 px-3 border border-[var(--hv-shell-border-strong)] rounded-lg bg-[var(--hv-shell-border-soft)] text-sm outline-none focus:border-[var(--hv-primary)]" data-testid="explorer-chmod-input" bind:value={chmodMode} placeholder="755" disabled={chmodLoading} onkeydown={(e) => { if (e.key === 'Enter') handleChmod(); }} />
      <p class="m-0 mt-2 text-xs text-[var(--hv-shell-text-2)]">{$t('explorer.octal_mode_hint')}</p>
      {#if chmodError}<p class="m-0 mt-2 text-xs text-[var(--hv-error)]" role="alert" data-testid="explorer-chmod-error">{chmodError}</p>{/if}
      <p class="m-0 mt-2 text-xs text-[var(--hv-warning)]">{$t('explorer.chmod_acl_warning')}</p>
    {:else}
      <p class="m-0 mt-2 text-xs text-[var(--hv-shell-text-2)]">{$t('explorer.permission_requires_full')}</p>
    {/if}
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => showPermissions = false}>{$t('common.cancel')}</Button>
      {#if canChangePermissions}
        <Button variant="primary" onclick={handleChmod} disabled={chmodLoading || !!chmodError || !/^[0-7]{3,4}$/.test(chmodMode)}>{$t('common.apply')}</Button>
      {/if}
    </div>
  {/snippet}
</Modal>

<!-- Preview modal -->
<Modal open={showPreview && !!previewContent} title={previewContent?.name ?? ''} size="lg" onclose={closePreview}>
  {#if previewContent}
    <p class="m-0 mb-3 text-xs text-[var(--hv-shell-text-2)]">
      {formatSize(previewContent.size_bytes)} &middot; {previewContent.mime_type}
      {#if previewContent.is_truncated}<span class="ml-1 px-1.5 py-0.5 rounded bg-[var(--hv-warning-bg)] text-[var(--hv-warning)] text-micro font-bold uppercase">{$t('explorer.truncated')}</span>{/if}
    </p>
    {#if previewContent.mime_type.startsWith('image/')}
      <img src={api.getThumbnailUrl(previewContent.path, thumbnailTicket)} alt={previewContent.name} class="max-w-full max-h-[50vh] object-contain mx-auto" />
    {:else if previewContent.previewable}
      {#if editing}
        <textarea data-testid="explorer-preview-editor" class="w-full min-h-[40vh] p-3 border border-[var(--hv-shell-border-strong)] rounded-lg bg-[var(--hv-shell-border-soft)] text-sm font-[family-name:var(--hv-font-mono)] outline-none focus:border-[var(--hv-primary)]" bind:value={editContent} spellcheck="false" oninput={() => (editDirty = true)}></textarea>
        {#if editError}<p class="mt-2 text-xs text-[var(--hv-error)]">{editError}</p>{/if}
      {:else}
        <pre data-testid="explorer-preview-text" class="m-0 p-3 rounded-lg bg-[var(--hv-shell-border-soft)] border border-[var(--hv-shell-border)] text-c-base font-[family-name:var(--hv-font-mono)] overflow-auto max-h-[50vh]">{previewContent.content}</pre>
      {/if}
    {:else}
      <div class="flex flex-col items-center gap-2 py-10 text-center text-[var(--hv-shell-text-2)]">
        <p class="m-0">{ $t('explorer.preview_unavailable')}</p>
        <Button variant="ghost" onclick={() => handleDownload({ path: previewContent!.path, name: previewContent!.name, is_directory: false } as FileEntry)}><IconDownload size={14} /> {$t('explorer.download')}</Button>
      </div>
    {/if}
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      {#if canEditPreview && editing}
        <Button variant="ghost" onclick={() => { editing = false; editError = ''; }}>{$t('common.cancel')}</Button>
        <Button variant="primary" disabled={editSaving} onclick={saveEdit}>{$t('explorer.save')}</Button>
      {:else}
        {#if canEditPreview}
          <Button variant="ghost" onclick={startEdit}><IconPencil size={14} /> {$t('explorer.edit')}</Button>
        {/if}
        <Button variant="primary" onclick={closePreview}>{$t('common.close')}</Button>
      {/if}
    </div>
  {/snippet}
</Modal>

<!-- Transfer tray (HV-UX-01): one panel for in-flight uploads, downloads and
     copies, with a per-row cancel. `Modal` supplies the focus trap and the
     focus restore, so the tray needs no overlay logic of its own. -->
<Modal
  open={showTransfers}
  title={$t('explorer.transfers')}
  size="md"
  onclose={() => { showTransfers = false; }}
>
  {#if showTransfers}
    <TransferTray onclose={() => { showTransfers = false; }} />
  {/if}
</Modal>

<!-- Copy/move/upload name-collision prompt -->
<Modal open={!!collisionPrompt} title={$t('explorer.collision_title')} size="md" onclose={() => resolveCollision(null)}>
  {#if collisionPrompt}
    <p class="m-0 text-sm text-[var(--hv-shell-text)]">{$t('explorer.collision_body', { name: collisionPrompt.name })}</p>
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end flex-wrap">
      <Button variant="ghost" onclick={() => resolveCollision(null)}>{$t('common.cancel')}</Button>
      <Button variant="ghost" onclick={() => resolveCollision('skip')}>{$t('explorer.collision_skip')}</Button>
      <Button variant="ghost" onclick={() => resolveCollision('keep_both')}>{$t('explorer.collision_keep_both')}</Button>
      <Button variant="primary" onclick={() => resolveCollision('overwrite')}>{$t('explorer.collision_replace')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- Share by link -->
<ShareLinkModal open={showShareLink && !!shareLinkTarget} initialPath={shareLinkTarget?.path ?? ''} onclose={() => { showShareLink = false; shareLinkTarget = null; }} />
<FileRequestModal open={showFileRequest && !!fileRequestTarget} initialPath={fileRequestTarget?.path ?? ''} onclose={() => { showFileRequest = false; fileRequestTarget = null; }} />

<!-- Rewind: per-file version timeline -->
<Modal open={showRewind} title={$t('explorer.rewind_title')} size="md" onclose={closeRewind}>
  <p class="m-0 mb-1 text-xs text-[var(--hv-shell-text-2)]">{rewindLabel}</p>
  {#if rewindLoading}
    <div class="flex items-center gap-2 py-6 text-sm text-[var(--hv-shell-text-2)]" role="status"><IconLoader size={16} class="animate-spin" /> {$t('explorer.loading')}</div>
  {:else if rewindVersions.length === 0}
    <p class="m-0 py-6 text-sm text-[var(--hv-shell-text-2)]">{$t('explorer.rewind_empty')}</p>
  {:else}
    <div class="flex flex-col gap-1.5">
      {#each rewindVersions as v (v.browse_path)}
        <div class="flex items-center gap-2 rounded-lg border border-[var(--hv-shell-border-soft)] px-3 py-2">
          <IconHistory size={16} class="shrink-0 text-[var(--hv-shell-text-2)]" />
          <span class="min-w-0 flex-1">
            <span class="block truncate text-c-base font-medium text-[var(--hv-shell-text-strong)]">{v.name}</span>
            <span class="block text-c-xs text-[var(--hv-shell-text-2)]">{formatSnapDate(v.created)}</span>
          </span>
          <Button variant="ghost" onclick={() => restoreRewindVersion(v)}>{$t('explorer.rewind_restore')}</Button>
        </div>
      {/each}
    </div>
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={closeRewind}>{$t('common.close')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- Network discovery -->
<Modal open={showNetwork} title={$t('explorer.network')} size="md" onclose={() => showNetwork = false}>
  {#if networkLoading}
    <div class="flex items-center gap-2 py-6 text-sm text-[var(--hv-shell-text-2)]" role="status"><IconLoader size={16} class="animate-spin" /> {$t('explorer.loading')}</div>
  {:else if neighbours.length === 0}
    <p class="m-0 py-6 text-sm text-[var(--hv-shell-text-2)]">{$t('explorer.network_empty')}</p>
    {#if networkTools && !networkTools.smbtree && !networkTools.avahi}
      <p class="m-0 pb-4 text-xs text-[var(--hv-warning)]" role="status" data-testid="explorer-network-no-tools">{$t('explorer.network_no_tools')}</p>
    {/if}
  {:else}
    <div class="flex flex-col gap-1.5">
      {#each neighbours as n (`${n.source}:${n.host}:${n.share ?? ''}`)}
        <div class="flex items-center gap-2 rounded-lg border border-[var(--hv-shell-border-soft)] px-3 py-2">
          <IconServer size={16} class="shrink-0 text-[var(--hv-shell-text-2)]" />
          <span class="min-w-0 flex-1">
            <span class="block truncate text-c-base font-medium text-[var(--hv-shell-text-strong)]">{n.share ? `${n.host} / ${n.share}` : n.host}</span>
            <span class="block truncate text-c-xs text-[var(--hv-shell-text-2)]">{[n.address, n.source].filter(Boolean).join(' · ')}</span>
          </span>
        </div>
      {/each}
    </div>
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => showNetwork = false}>{$t('common.close')}</Button>
      <Button variant="primary" onclick={openNetwork}>{$t('explorer.network_scan')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- Instant copy (reflink) policy — admin only, non-destructive -->
<Modal open={showInstantCopy} title={$t('explorer.instant_copy_title')} size="md" onclose={() => (showInstantCopy = false)}>
  <p class="m-0 mb-3 text-c-base text-[var(--hv-shell-text-2)] leading-relaxed">{$t('explorer.instant_copy_desc')}</p>
  {#if instantCopyLoading}
    <div class="flex items-center gap-2 py-6 text-sm text-[var(--hv-shell-text-2)]" role="status">
      <IconLoader size={16} class="animate-spin" /> {$t('explorer.loading')}
    </div>
  {:else}
    <!-- Two explicit choices, each with its consequence spelled out. A
         radio group (not a bare checkbox) so the current policy is always
         announced, and each option keeps a 44px touch target. -->
    <fieldset class="m-0 border-0 p-0">
      <legend class="mb-2 text-c-label font-medium text-[var(--hv-shell-text-strong)]">{$t('explorer.instant_copy_mode_label')}</legend>
      <div class="flex flex-col gap-2">
        <label class="flex cursor-pointer items-start gap-3 rounded-xl border border-[var(--hv-shell-border)] px-3 py-3 hover:bg-[var(--hv-subtle-hover)]">
          <input
            data-testid="explorer-instant-copy-auto"
            class="mt-1 h-4 w-4 flex-none accent-[var(--hv-primary)]"
            type="radio"
            name="instant-copy-mode"
            value="auto"
            checked={instantCopyMode === 'auto'}
            disabled={instantCopySaving}
            onchange={() => saveInstantCopy('auto')}
          />
          <span class="min-w-0">
            <span class="block text-c-base font-medium text-[var(--hv-shell-text-strong)]">{$t('explorer.instant_copy_auto')}</span>
            <span class="block text-c-xs text-[var(--hv-shell-text-2)] leading-relaxed">{$t('explorer.instant_copy_auto_desc')}</span>
          </span>
        </label>
        <label class="flex cursor-pointer items-start gap-3 rounded-xl border border-[var(--hv-shell-border)] px-3 py-3 hover:bg-[var(--hv-subtle-hover)]">
          <input
            data-testid="explorer-instant-copy-off"
            class="mt-1 h-4 w-4 flex-none accent-[var(--hv-primary)]"
            type="radio"
            name="instant-copy-mode"
            value="off"
            checked={instantCopyMode === 'off'}
            disabled={instantCopySaving}
            onchange={() => saveInstantCopy('off')}
          />
          <span class="min-w-0">
            <span class="block text-c-base font-medium text-[var(--hv-shell-text-strong)]">{$t('explorer.instant_copy_off')}</span>
            <span class="block text-c-xs text-[var(--hv-shell-text-2)] leading-relaxed">{$t('explorer.instant_copy_off_desc')}</span>
          </span>
        </label>
      </div>
    </fieldset>

    <!-- Evidence: which folders can actually share extents. Knowing this
         before copying is the difference between a feature and a guess. -->
    <div class="mt-4" data-testid="explorer-instant-copy-mounts">
      <h4 class="m-0 mb-1.5 text-c-label font-medium text-[var(--hv-shell-text-strong)]">{$t('explorer.instant_copy_mounts_title')}</h4>
      {#if instantCopyMounts.length === 0}
        <p class="m-0 text-c-xs text-[var(--hv-shell-text-2)]">{$t('explorer.instant_copy_mounts_empty')}</p>
      {:else}
        <!-- Bounded so a host with many mounted filesystems scrolls the list
             instead of pushing the policy radios out of the dialog. -->
        <ul class="m-0 flex max-h-64 list-none flex-col gap-1 overflow-y-auto p-0">
          {#each instantCopyMounts as m (m.mount_point)}
            <li class="flex items-center justify-between gap-2 rounded-lg border border-[var(--hv-shell-border-soft)] px-3 py-2">
              <span class="min-w-0 flex-1 truncate text-c-base text-[var(--hv-shell-text)]" title={m.mount_point}>{m.mount_point}</span>
              <span class="flex-none text-c-xs text-[var(--hv-shell-text-2)]">{m.fs_type}</span>
              <span class="flex-none text-c-xs" class:text-[var(--hv-success)]={m.reflink} class:text-[var(--hv-shell-text-2)]={!m.reflink}>
                {m.reflink ? $t('explorer.instant_copy_mount_yes') : $t('explorer.instant_copy_mount_no')}
              </span>
            </li>
          {/each}
        </ul>
      {/if}
    </div>
  {/if}
  {#if instantCopyError}
    <p data-testid="explorer-instant-copy-error" class="mt-3 mb-0 flex items-start gap-1.5 text-c-xs text-[var(--hv-error)]" role="alert">
      <IconAlertCircle size={14} class="mt-0.5 flex-none" />{instantCopyError}
    </p>
  {/if}
  {#snippet footer()}
    <div class="flex justify-end gap-2.5">
      <Button variant="ghost" onclick={() => (showInstantCopy = false)}>{$t('common.close')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- Drive formatting (admin only, destructive) -->
<Modal open={showFormat} title={$t('explorer.format_drive')} size="sm" onclose={() => showFormat = false}>
  <label class="mb-1.5 block text-c-label font-medium text-[var(--hv-shell-text-strong)]" for="formatDevice">/dev/…</label>
  <input id="formatDevice" type="text" class="h-11 w-full rounded-lg border border-[var(--hv-shell-border-strong)] bg-[var(--hv-shell-border-soft)] px-3 text-sm outline-none focus:border-[var(--hv-primary)]" bind:value={formatDevice} placeholder="/dev/sdb1" autocomplete="off" />
  <label class="mb-1.5 mt-4 block text-c-label font-medium text-[var(--hv-shell-text-strong)]" for="formatFstype">ext4 / exFAT</label>
  <select id="formatFstype" class="h-11 w-full rounded-lg border border-[var(--hv-shell-border-strong)] bg-[var(--hv-shell-border-soft)] px-3 text-sm outline-none focus:border-[var(--hv-primary)]" bind:value={formatFstype}>
    <option value="ext4">ext4</option>
    <option value="exfat">exFAT</option>
  </select>
  <label class="mb-1.5 mt-4 block text-c-label font-medium text-[var(--hv-shell-text-strong)]" for="formatLabel">{$t('explorer.format_label')}</label>
  <input id="formatLabel" type="text" class="h-11 w-full rounded-lg border border-[var(--hv-shell-border-strong)] bg-[var(--hv-shell-border-soft)] px-3 text-sm outline-none focus:border-[var(--hv-primary)]" bind:value={formatLabel} maxlength="16" autocomplete="off" />
  {#if formatDevice.trim()}
    <p class="m-0 mt-3 text-xs font-medium text-[var(--hv-error)]">{$t('explorer.format_warning', { device: formatDevice.trim() })}</p>
  {/if}
  {#if formatError}
    <p class="m-0 mt-2 text-xs text-[var(--hv-error)]" role="alert">{formatError}</p>
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => showFormat = false}>{$t('common.cancel')}</Button>
      <Button variant="danger" onclick={handleFormat} disabled={formatBusy || !formatDevice.trim()}>{#if formatBusy}<IconLoader size={16} class="animate-spin" />{/if} {$t('explorer.format_confirm')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- Unsaved editor changes — never drop them silently -->
<Modal open={showDiscardConfirm} title={$t('explorer.unsaved_title')} size="sm" closeOnBackdrop={false} onclose={() => (showDiscardConfirm = false)}>
  <p class="m-0 text-sm text-[var(--hv-shell-text)]">{$t('explorer.unsaved_body')}</p>
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => { showDiscardConfirm = false; showPreview = true; }}>{$t('common.cancel')}</Button>
      <Button variant="danger" onclick={discardEdit}>{$t('explorer.unsaved_discard')}</Button>
      <Button variant="primary" disabled={editSaving} onclick={saveEditAndClose}>{$t('explorer.save')}</Button>
    </div>
  {/snippet}
</Modal>

<FolderPicker open={folderPickerAction !== null} value={currentPath} onselect={handleFolderPickerSelect} onclose={() => { folderPickerAction = null; extractTarget = null; }} />

<!-- The confirm/alert dialog is mounted LAST, after every action modal:
     all of them share `z-index: 50`, so the DOM order decides which one is
     on top. Inside the PageLayout it was rendered *before* the action
     modals, and a refusal raised while "New folder" or "Rename" was open
     (mkdir/rename denied by the OS) was painted under them — its "Close"
     button was unreachable and the user could not dismiss the reason. -->
<ConfirmDialog
  {dlg}
  onconfirm={() => dlg.settle(true)}
  oncancel={() => dlg.settle(false)}
/>
