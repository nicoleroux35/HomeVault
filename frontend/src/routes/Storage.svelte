<!-- ========================================================================
     File          : Storage.svelte
     Author        : Nicolas Le Roux
     Created       : 28/09/2026
     Last modified : 10/10/2026 by Nicolas Le Roux
     Version       : 1.0.0

     Description:
     The Storage app: physical disks, partitions and SMART state, virtual
     disks (mdadm/ZFS/Btrfs) with lifecycle actions, scrub start/status,
     encrypted volumes, snapshots and importable foreign pools. Admin
     mutations; live refresh on visibility.

     Dependencies:
       - svelte (>= 5), theme primitives, app/ composites, utils
         (autoRevalidate), $lib/services/api

     Usage:
     Opened as a desktop window app.
     ======================================================================== -->
<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { get } from 'svelte/store';
  import { api } from '$lib/services/api';
  import { onAppVisible } from '$lib/utils/autoRevalidate';
  import { Spinner, Badge, Modal, Button, Toggle, Alert } from '$lib/components/theme';
  import { PageLayout, ConfirmDialog, StatCard, EmptyState } from '$lib/components/app';
  import GuidedRedundancyDialog from '$lib/components/storage/GuidedRedundancyDialog.svelte';
  import { createConfirmState } from '$lib/utils/confirmDialog.svelte';
  import { cn } from '$lib/utils.js';
  import WindowHeader from '$lib/components/desktop/WindowHeader.svelte';
  import { IconServer, IconDatabase, IconThermometer, IconUsb, IconActivity, IconLock, IconLockOpen, IconKey, IconShieldCheckered, IconTrash, IconBolt, IconPlus, IconPlayerPlay, IconClock, IconAlertTriangle, IconStack, IconTool, IconCamera, IconArrowsExchange, IconArrowBackUp } from '$lib/icons/lucide';
  import { t, translate } from '$lib/stores/i18n';
  import { isAdmin } from '$lib/stores/auth';
  import { localizeServerMessage } from '$lib/utils/serverMessages';
  import {
    byteParts,
    diskRoleKey,
    poolHealthKey,
    scrubStateKey,
    smartStatusKey,
  } from '$lib/utils/storageDisplay';

  interface PhysicalDisk {
    name: string;
    device: string;
    size: number;
    vendor?: string;
    model: string;
    serial: string;
    type: string;
    role: string;
    connection_type: string;
    smart_status: string;
    temperature?: number | null;
    partition_count: number;
    errors: number;
    partitions?: PartitionInfo[];
  }

  interface PartitionInfo {
    device: string;
    mount_point: string;
    filesystem: string;
    size: number;
    used: number;
    available: number;
    percent: number;
    uuid?: string;
  }

  interface RemovableDisk {
    name: string;
    device: string;
    size: number;
    model: string;
    filesystem?: string;
    mount_point?: string;
    label?: string;
    mounted: boolean;
  }

  interface EncryptedVolume {
    id: string;
    device_path: string;
    mapper_name: string;
    luks_uuid: string;
    filesystem: string;
    label: string;
    mount_point: string;
    created_at: string;
    unlocked: boolean;
  }

  interface AvailableDevice {
    name: string;
    size: number;
    model: string;
    inUse: boolean;
  }

  interface SmartCapabilities {
    available: boolean;
    supports_short_test: boolean;
    supports_long_test: boolean;
    supports_conveyance_test: boolean;
  }

  interface SmartTestStatus {
    in_progress: boolean;
    progress_pct: number;
    remaining_minutes: number;
    last_result: string | null;
  }

  let loading = true;
  let heroVisible = false;

  // --- Snapshot schedules (GFS) state --------------------------------
  interface SnapshotScheduleRow {
    id: string;
    pool: string;
    share: string | null;
    share_type: string | null;
    enabled: boolean;
    cron: string;
    prefix: string;
    recursive: boolean;
    gfs_hourly: number;
    gfs_daily: number;
    gfs_weekly: number;
    gfs_monthly: number;
    gfs_yearly: number;
    last_run_at: string | null;
    last_status: string | null;
    last_error: string | null;
    next_run_at: string | null;
  }
  interface PoolSnapshotRow {
    name: string;
    created: string;
    used: number;
    referenced: number;
    auto: boolean;
    browse_path?: string;
  }
  interface ShareOption {
    name: string;
    share_type: string;
    path: string;
    enabled: boolean;
  }
  let snapshotSchedules: SnapshotScheduleRow[] = [];
  let snapSchedulesLoaded = false;
  let snapScheduleModal = false;
  let shareOptions: ShareOption[] = [];
  let snapForm: {
    id: string | null; pool: string; share_target: string; cron: string; prefix: string; recursive: boolean;
    gfs_hourly: number; gfs_daily: number; gfs_weekly: number; gfs_monthly: number;
    gfs_yearly: number; enabled: boolean;
  } = { id: null, pool: '', share_target: '', cron: '0 */4 * * *', prefix: 'hv-auto', recursive: true,
        gfs_hourly: 24, gfs_daily: 7, gfs_weekly: 4, gfs_monthly: 12, gfs_yearly: 1, enabled: true };
  let snapFormError = '';
  /** Last "run now" failure, shown above the schedule list. */
  let snapActionError = '';
  let snapBusyId = '';
  let btrfsBusy = '';
  let snapViewPool = '';
  let snapViewShare: { name: string; share_type: string } | null = null;
  let snapViewRows: PoolSnapshotRow[] = [];
  let snapViewLoading = false;
  let restoreTarget: PoolSnapshotRow | null = null;
  let restorePath = '';
  let restoreConfirm = false;
  let restoreBusy = false;
  let restoreError = '';

  /**
   * Immutable snapshots (P2.5): a snapshot can be locked for a number of days.
   * The lock exists twice — a row here and a filesystem hold (`zfs hold` / a
   * read-only Btrfs subvolume) — so it survives a direct `zfs destroy`. A
   * release before its horizon is break-glass and needs the phrase the server
   * returns, typed exactly.
   */
  interface SnapshotLockRow {
    id: number;
    pool: string;
    snapshot: string;
    tag: string;
    locked_until: string;
    reason: string | null;
    created_by: string;
    created_at: string;
    expired: boolean;
    break_glass_phrase: string;
  }
  let snapshotLocks: SnapshotLockRow[] = [];
  let snapshotLocksLoaded = false;
  let snapLocksError = '';
  let lockModal = false;
  let lockBusy = false;
  let lockError = '';
  let lockBusyId = 0;
  let lockForm = { pool: '', snapshot: '', days: 30, reason: '' };
  let activeTab: 'disks' | 'virtual' | 'partitions' | 'removable' | 'encryption' | 'cache' | 'snapshots' | 'compression' = 'disks';

  // ── Btrfs compression policies (P2-11) ──
  interface BtrfsPolicy {
    path: string;
    level: string;
    defrag: boolean;
    last_applied_at: string | null;
  }
  let btrfsPolicies: BtrfsPolicy[] = [];
  let btrfsPolicyPath = '';
  let btrfsPolicyLevel = 'zstd:3';
  let btrfsPolicyDefrag = true;
  let btrfsPolicyBusy = false;
  let btrfsPolicyError = '';

  // ── Snapshot quiescence hooks (P2-13) ──
  interface QuiescenceHook {
    id: string;
    name: string;
    pre: string[];
    post: string[];
    enabled: boolean;
  }
  let quiescenceHooks: QuiescenceHook[] = [];
  let hookName = '';
  let hookPre = '';
  let hookPost = '';
  let hookBusy = false;
  let hookError = '';

  interface VirtualDisk {
    name: string;
    pool_type: 'Zfs' | 'Mdadm' | 'Btrfs' | 'Unknown';
    size_bytes: number;
    used_bytes: number;
    available_bytes: number;
    health: string;
    device_count: number;
    mount_point: string | null;
    raid_profile: string | null;
  }
  let virtualDisks: VirtualDisk[] = [];
  let virtualBusy = '';

  // ── RAID resync speed (FIAB-10) ──
  type RaidSpeed = 'low' | 'balanced' | 'fast';
  let raidSpeedProfile: RaidSpeed = 'low';
  let raidSpeedBusy = false;
  let raidSpeedNotice = '';

  async function loadRaidSpeed() {
    if (!get(isAdmin)) return;
    const r = await api.getRaidSpeed();
    if (r.success && r.data) {
      raidSpeedProfile = (r.data as { profile: RaidSpeed }).profile;
      const warning = (r.data as { warning?: string | null }).warning;
      raidSpeedNotice = warning || '';
    }
  }

  async function saveRaidSpeed() {
    raidSpeedBusy = true;
    const r = await api.setRaidSpeed(raidSpeedProfile);
    raidSpeedBusy = false;
    if (!r.success) {
      raidSpeedNotice = r.message || r.error || translate('storage.raid_speed_failed');
      return;
    }
    const data = r.data as { applied: boolean; warning?: string | null } | null;
    raidSpeedNotice = data?.applied
      ? translate('storage.raid_speed_saved')
      : data?.warning || translate('storage.raid_speed_pending');
    await loadVirtualDisks();
  }

  interface RaidLevelOption {
    level: string;
    allowed: boolean;
    reason?: string | null;
  }
  interface RaidLevelPlan {
    current_level: string;
    member_count: number;
    reshape_in_progress: boolean;
    options: RaidLevelOption[];
  }

  let disks: PhysicalDisk[] = [];
  let partitions: PartitionInfo[] = [];
  let removable: RemovableDisk[] = [];
  let encryptedVolumes: EncryptedVolume[] = [];
  let encryptionAvailableDevices: AvailableDevice[] = [];
  let encryptionBusy = false;
  let unlockPassphrase: Record<string, string> = {};

  let showDiskModal = false;
  let selectedDisk: PhysicalDisk | null = null;
  let showGuidedRedundancy = false;

  // SMART test state
  let smartCapabilities: SmartCapabilities | null = null;
  let smartTestStatus: SmartTestStatus | null = null;
  let smartTestType = 'short';
  /** Why the last SMART start failed — shown under the test controls. */
  let smartTestError = '';
  let smartBusy = false;
  let smartPoller: ReturnType<typeof setInterval> | null = null;
  let removableRefreshInterval: ReturnType<typeof setInterval>;

  // Circular diagram state
  let showDiskUsage = false;
  $: diskUsageSlices = selectedDisk ? diskPartitionUsageSlices(selectedDisk) : [];

  let showEncryptModal = false;
  let encryptDevice = '';
  let encryptFilesystem = 'ext4';
  let encryptLabel = '';
  let encryptPassphrase = '';
  let encryptPassphraseConfirm = '';
  /** `luksFormat` + `mkfs` + `mount` run in a tracked job (ROADMAP 9.1). */
  let encryptJobId: string | null = null;
  let encryptProgress = 0;
  let encryptProgressMsg = '';
  let encryptStopStream: (() => void) | null = null;
  const MIN_ENCRYPTION_PASSPHRASE = 12;

  // Passphrase rotation (ROADMAP 9 — there was no way to rotate at all).
  let rotateVolume: EncryptedVolume | null = null;
  let rotateOld = '';
  let rotateNew = '';
  let rotateNewConfirm = '';
  let rotateBusy = false;

  // ── Cache tier (HomeVault write caching) ──
  interface CacheSettingsLocal {
    cache_pool: string | null;
    mover_cron: string;
    mover_enabled: boolean;
    min_free_percent: number;
    mover_last_run_at: string | null;
    mover_age_days: number;
    mover_excludes: string | null;
    mover_bwlimit: number;
  }
  interface CachePoolLocal {
    name: string;
    pool_type: string;
    mount_point: string | null;
    size_bytes: number;
    used_bytes: number;
    available_bytes: number;
  }
  interface CacheShareLocal {
    id: string;
    name: string;
    cache_mode: 'yes' | 'no' | 'prefer' | 'only';
    target_pool: string;
    enabled: boolean;
    created_at: string;
    updated_at: string;
  }
  interface CacheMoverRunShareLocal {
    share_name: string;
    mode: string;
    status: string;
    files_moved: number;
    bytes_moved: number;
    message: string | null;
  }

  interface CacheMoverRunLocal {
    id: string;
    status: string;
    started_at: string;
    finished_at: string | null;
    files_moved: number;
    bytes_moved: number;
    error_message: string | null;
    shares: CacheMoverRunShareLocal[];
  }

  const CACHE_MODES = ['yes', 'no', 'prefer', 'only'] as const;

  let cacheSettings: CacheSettingsLocal = { cache_pool: null, mover_cron: '0 3 * * *', mover_enabled: false, min_free_percent: 20, mover_last_run_at: null, mover_age_days: 0, mover_excludes: null, mover_bwlimit: 0 };
  let cachePools: CachePoolLocal[] = [];
  let cacheShares: CacheShareLocal[] = [];
  let cacheRuns: CacheMoverRunLocal[] = [];
  let cacheLoading = false;
  let cacheBusy = false;
  let cacheError = '';
  let showCacheShareModal = false;

  // ── ZFS read cache / separate log (L2ARC / SLOG) ──
  // Distinct from the cache *tier* above: these are ZFS vdevs attached to an
  // existing pool, not a second pool used as a write buffer.
  interface ZfsCacheDevice { device: string; kind: 'l2arc' | 'slog'; state: string; read_errors: number; write_errors: number; checksum_errors: number }
  interface ZfsPoolCache { pool: string; state: string; devices: ZfsCacheDevice[] }
  interface ZfsCandidate { name: string; size: number; model: string; rotational: boolean }
  let zfsCacheAvailable = false;
  let zfsPools: ZfsPoolCache[] = [];
  let zfsCandidates: ZfsCandidate[] = [];
  let zfsBusy = false;
  let zfsError = '';
  let zfsNotice = '';
  let zfsForm = { pool: '', kind: 'l2arc' as 'l2arc' | 'slog', device: '' };
  let moverJobId: string | null = null;
  let moverRunning = false;
  let moverProgress = 0;
  let moverProgressMsg = '';
  let newShareName = '';
  let newShareMode: CacheShareLocal['cache_mode'] = 'yes';
  let newShareTarget = '';
  const dlg = createConfirmState();

  // --- Snapshot schedules (GFS) --------------------------------------
  async function loadSnapshotSchedules() {
    try {
      const res = await api.getSnapshotSchedules();
      snapshotSchedules = res.success ? (res.data?.schedules ?? []) : [];
    } catch {
      snapshotSchedules = [];
    } finally {
      snapSchedulesLoaded = true;
    }
  }

  async function loadShareOptions() {
    try {
      const res = await api.getShares();
      shareOptions = res.success && Array.isArray(res.data) ? res.data : [];
    } catch {
      shareOptions = [];
    }
  }

  function openSnapCreate() {
    snapForm = { id: null, pool: virtualDisks[0]?.name ?? '', share_target: '', cron: '0 */4 * * *', prefix: 'hv-auto',
                 recursive: true, gfs_hourly: 24, gfs_daily: 7, gfs_weekly: 4,
                 gfs_monthly: 12, gfs_yearly: 1, enabled: true };
    snapFormError = '';
    snapScheduleModal = true;
    void loadShareOptions();
  }

  function openSnapEdit(row: SnapshotScheduleRow) {
    snapForm = { id: row.id, pool: row.pool,
                 share_target: row.share && row.share_type ? `${row.share_type}/${row.share}` : '',
                 cron: row.cron, prefix: row.prefix,
                 recursive: row.recursive, gfs_hourly: row.gfs_hourly, gfs_daily: row.gfs_daily,
                 gfs_weekly: row.gfs_weekly, gfs_monthly: row.gfs_monthly,
                 gfs_yearly: row.gfs_yearly, enabled: row.enabled };
    snapFormError = '';
    snapScheduleModal = true;
    void loadShareOptions();
  }

  async function saveSnapSchedule() {
    if (!snapForm.pool.trim()) { snapFormError = $t('tasks.error_name'); return; }
    snapBusyId = 'form';
    snapFormError = '';
    const shareTarget = snapForm.share_target.trim();
    const shareParts = shareTarget ? shareTarget.split('/') : [];
    const body = {
      pool: snapForm.pool.trim(),
      share: shareParts.length === 2 ? shareParts[1] : null,
      share_type: shareParts.length === 2 ? shareParts[0] : null,
      cron: snapForm.cron.trim(), prefix: snapForm.prefix.trim(),
      recursive: snapForm.recursive, gfs_hourly: snapForm.gfs_hourly, gfs_daily: snapForm.gfs_daily,
      gfs_weekly: snapForm.gfs_weekly, gfs_monthly: snapForm.gfs_monthly,
      gfs_yearly: snapForm.gfs_yearly, enabled: snapForm.enabled,
    };
    try {
      const res = snapForm.id
        ? await api.updateSnapshotSchedule(snapForm.id, body)
        : await api.createSnapshotSchedule(body);
      if (!res.success) { snapFormError = res.message || $t('tasks.error_save'); return; }
      snapScheduleModal = false;
      await loadSnapshotSchedules();
    } catch {
      snapFormError = $t('tasks.error_save');
    } finally {
      snapBusyId = '';
    }
  }

  async function runSnapNow(row: SnapshotScheduleRow) {
    snapBusyId = row.id;
    snapActionError = '';
    try {
      const res = await api.runSnapshotScheduleNow(row.id);
      // The run can be refused (409: a tick or another admin already owns
      // this pool) or fail — the response used to be ignored entirely, so
      // the button looked like it worked.
      if (!res.success) { snapActionError = res.message || $t('storage.snapshots.run_failed'); }
      await loadSnapshotSchedules();
    } catch {
      snapActionError = $t('storage.snapshots.run_failed');
    } finally {
      snapBusyId = '';
    }
  }

  async function askSnapDelete(row: SnapshotScheduleRow) {
    if (await dlg.ask($t('storage.snapshots.delete_confirm_msg', { pool: row.pool }))) {
      try {
        const res = await api.deleteSnapshotSchedule(row.id);
        if (!res.success) {
          snapActionError = res.message || res.error || $t('storage.snapshots.delete_failed');
        }
      } finally {
        await loadSnapshotSchedules();
      }
    }
  }

  // ── Immutable snapshots (P2.5) ──
  async function loadSnapshotLocks() {
    snapLocksError = '';
    try {
      const res = await api.get<{ locks: SnapshotLockRow[] }>('/snapshots/locks', { cache: false });
      if (res.success && res.data) snapshotLocks = res.data.locks ?? [];
      else snapLocksError = res.message || $t('storage.snapshots.locks_load_failed');
    } catch {
      snapLocksError = $t('storage.snapshots.locks_load_failed');
    } finally {
      snapshotLocksLoaded = true;
    }
  }

  function openLock(pool: string, snapshot: string) {
    lockForm = { pool, snapshot, days: 30, reason: '' };
    lockError = '';
    lockModal = true;
  }

  async function saveLock() {
    const days = Number(lockForm.days);
    if (!Number.isInteger(days) || days < 1) {
      lockError = $t('storage.snapshots.locks_days_invalid');
      return;
    }
    lockBusy = true;
    lockError = '';
    try {
      const res = await api.post('/snapshots/locks', {
        pool: lockForm.pool,
        snapshot: lockForm.snapshot,
        days,
        reason: lockForm.reason.trim() || null,
      });
      if (!res.success) {
        lockError = res.message || $t('storage.snapshots.locks_failed');
        return;
      }
      lockModal = false;
      await loadSnapshotLocks();
    } catch {
      lockError = $t('storage.snapshots.locks_failed');
    } finally {
      lockBusy = false;
    }
  }

  /**
   * Release one lock. Before its horizon this is break-glass: the dialog
   * requires the exact phrase the server returned, and the release is
   * journaled as break-glass. After the horizon no phrase is needed.
   */
  async function releaseLock(row: SnapshotLockRow) {
    const question = row.expired
      ? $t('storage.snapshots.locks_release_confirm', { snapshot: row.snapshot })
      : $t('storage.snapshots.locks_break_glass_confirm', {
          snapshot: row.snapshot,
          until: new Date(row.locked_until).toLocaleString(),
        });
    const answer = await dlg.ask(question, {
      requireText: row.expired ? undefined : row.break_glass_phrase,
    });
    if (!answer) return;
    lockBusyId = row.id;
    snapLocksError = '';
    try {
      const res = await api.delete(`/snapshots/locks/${row.id}`, {
        confirmation: row.expired ? null : row.break_glass_phrase,
      });
      if (!res.success) {
        // Keep the reason on screen: `loadSnapshotLocks()` clears this field,
        // so a failed release must not fall through to a reload (it used to,
        // and the refusal vanished without a word).
        snapLocksError = res.message || $t('storage.snapshots.locks_release_failed');
      } else {
        await loadSnapshotLocks();
      }
    } catch {
      snapLocksError = $t('storage.snapshots.locks_release_failed');
    } finally {
      lockBusyId = 0;
    }
  }

  function isBtrfsPoolView(): boolean {
    return !snapViewShare && virtualDisks.some((v) => v.name === snapViewPool && v.pool_type === 'Btrfs');
  }

  async function prepareBtrfsLayout(v: VirtualDisk) {
    const status = await api.getBtrfsLayout(v.name);
    if (!status.success || !status.data) {
      dlg.notify(status.message || status.error || $t('storage.snapshots.btrfs_layout_failed'));
      return;
    }
    const info = status.data as { migration_required?: boolean };
    if (!info.migration_required) {
      dlg.notify($t('storage.snapshots.btrfs_layout_current', { name: v.name }));
      return;
    }
    if (!(await dlg.ask($t('storage.snapshots.btrfs_layout_confirm', { name: v.name }), { requireText: v.name }))) return;
    const res = await api.migrateBtrfsLayout(v.name);
    if (!res.success) {
      dlg.notify(res.message || res.error || $t('storage.snapshots.btrfs_layout_failed'));
      return;
    }
    await loadVirtualDisks();
  }

  async function rollbackBtrfsSnapshot(snap: PoolSnapshotRow) {
    if (!isBtrfsPoolView()) return;
    if (!(await dlg.ask($t('storage.snapshots.btrfs_rollback_confirm', { pool: snapViewPool, snapshot: snap.name }), { requireText: snap.name }))) return;
    btrfsBusy = snap.name;
    snapActionError = '';
    const res = await api.rollbackBtrfsSnapshot(snapViewPool, snap.name);
    btrfsBusy = '';
    if (!res.success) {
      snapActionError = res.message || res.error || $t('storage.snapshots.btrfs_rollback_failed');
      return;
    }
    snapViewRows = [];
    snapViewPool = '';
    await loadVirtualDisks();
  }

  async function viewPoolSnapshots(pool: string) {
    snapViewPool = pool;
    snapViewShare = null;
    snapViewLoading = true;
    void loadSnapshotLocks();
    try {
      const res = await api.getPoolSnapshots(pool);
      snapViewRows = res.success ? (res.data?.snapshots ?? []) : [];
    } catch {
      snapViewRows = [];
    } finally {
      snapViewLoading = false;
    }
  }

  async function loadShareSnapshotRows(name: string, shareType: string) {
    snapViewLoading = true;
    try {
      const res = await api.listShareSnapshots(name, shareType);
      snapViewRows = res.success
        ? (res.data?.snapshots ?? []).map((snap) => ({ ...snap, auto: false }))
        : [];
    } catch {
      snapViewRows = [];
    } finally {
      snapViewLoading = false;
    }
  }

  async function viewShareSnapshots(row: SnapshotScheduleRow) {
    if (!row.share || !row.share_type) return;
    snapViewPool = `${row.pool} · ${row.share}`;
    snapViewShare = { name: row.share, share_type: row.share_type };
    await loadShareSnapshotRows(row.share, row.share_type);
  }

  async function viewScheduleSnapshots(row: SnapshotScheduleRow) {
    if (row.share && row.share_type) await viewShareSnapshots(row);
    else await viewPoolSnapshots(row.pool);
  }

  function openRestore(snap: PoolSnapshotRow) {
    restoreTarget = snap;
    restorePath = '';
    restoreConfirm = false;
    restoreError = '';
  }

  async function confirmRestore() {
    if (!restoreTarget || !snapViewShare || !restorePath.trim() || !restoreConfirm) return;
    restoreBusy = true;
    restoreError = '';
    try {
      const res = await api.restoreShareSnapshot(
        snapViewShare.name,
        snapViewShare.share_type,
        restoreTarget.name,
        restorePath.trim(),
      );
      if (!res.success) {
        restoreError = res.message || $t('storage.snapshots.restore_failed');
        return;
      }
      restoreTarget = null;
      await loadShareSnapshotRows(snapViewShare.name, snapViewShare.share_type);
    } catch {
      restoreError = $t('storage.snapshots.restore_failed');
    } finally {
      restoreBusy = false;
    }
  }

  onMount(async () => {
    await Promise.all([
      loadDisks(),
      loadVirtualDisks(),
      loadPartitions(),
      loadRemovable(),
      loadEncryptedVolumes(),
      loadCache(),
      loadImportablePools(),
      loadSnapshotSchedules(),
    ]);
    await loadRaidSpeed();
    loading = false;
    setTimeout(() => heroVisible = true, 100);

    removableRefreshInterval = setInterval(() => {
      if (activeTab === 'removable') loadRemovable();
      if (activeTab === 'snapshots') loadSnapshotSchedules();
    }, 10000);

    if (typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', onVisibilityChange);
    }
    // Replaces the header refresh button: revalidate everything on focus.
    stopAutoRevalidate = onAppVisible(refreshAll);
  });

  let stopAutoRevalidate: (() => void) | null = null;
  onDestroy(() => {
    if (smartPoller !== null) clearInterval(smartPoller);
    if (removableRefreshInterval) clearInterval(removableRefreshInterval);
    encryptStopStream?.();
    encryptStopStream = null;
    if (typeof document !== 'undefined') {
      document.removeEventListener('visibilitychange', onVisibilityChange);
    }
    stopAutoRevalidate?.();
  });

  async function loadDisks() {
    const resp = await api.getStorageDisks();
    if (resp.success && resp.data) disks = resp.data;
  }

  async function loadPartitions() {
    const resp = await api.getStoragePartitions();
    if (resp.success && resp.data) partitions = resp.data;
  }

  // ── Virtual disks (every RAID set: mdadm + ZFS + Btrfs) ──
  async function loadVirtualDisks() {
    const resp = await api.listVirtualDisks();
    if (resp.success && Array.isArray(resp.data)) virtualDisks = resp.data;
  }

  // Live scrub / consistency-check status, keyed by disk name. Populated on
  // demand ("Check status") and shown inline on each card so the user can see
  // whether a scrub is running without leaving the page.
  interface ScrubStatus { status: string; in_progress: boolean; }
  let scrubStatus: Record<string, ScrubStatus> = {};
  let scrubStatusBusy = '';

  async function refreshScrubStatus(v: VirtualDisk) {
    scrubStatusBusy = v.name;
    const r = await api.getVirtualDiskScrubStatus(v.name);
    scrubStatusBusy = '';
    if (r.success && r.data) {
      scrubStatus = { ...scrubStatus, [v.name]: { status: r.data.status, in_progress: !!r.data.in_progress } };
    } else {
      dlg.notify(r.message || r.error || $t('storage.vd_scrub_status_failed'));
    }
  }

  // ── Foreign (importable) pools ──
  interface ImportablePool {
    name: string;
    pool_type: 'Zfs' | 'Btrfs' | 'Mdadm' | 'Unknown';
    id: string | null;
    devices: string[];
    state: string;
    status: string | null;
  }
  let importablePools: ImportablePool[] = [];
  let importableLoading = false;
  let importBusy = '';
  let showImportModal = false;
  let importTarget: ImportablePool | null = null;
  let importNewName = '';

  async function loadImportablePools() {
    importableLoading = true;
    const r = await api.getImportablePools();
    importableLoading = false;
    if (r.success && Array.isArray(r.data)) importablePools = r.data;
  }

  async function loadBtrfsPolicies() {
    const r = await api.btrfsPolicies();
    if (r.success && Array.isArray(r.data)) {
      btrfsPolicies = r.data;
      btrfsPolicyError = '';
    } else {
      btrfsPolicyError = r.message || r.error || $t('storage.btrfs.load_failed');
    }
  }

  async function saveBtrfsPolicyForm() {
    if (!btrfsPolicyPath.trim()) {
      btrfsPolicyError = $t('storage.btrfs.path_required');
      return;
    }
    btrfsPolicyBusy = true;
    const r = await api.saveBtrfsPolicy(
      btrfsPolicyPath.trim(),
      btrfsPolicyLevel,
      btrfsPolicyDefrag,
    );
    btrfsPolicyBusy = false;
    if (r.success) {
      btrfsPolicyPath = '';
      btrfsPolicyError = '';
      await loadBtrfsPolicies();
    } else {
      btrfsPolicyError = r.message || r.error || $t('storage.btrfs.save_failed');
    }
  }

  async function applyBtrfsPolicy(path: string) {
    btrfsPolicyBusy = true;
    const r = await api.applyBtrfsPolicy(path);
    btrfsPolicyBusy = false;
    if (r.success) {
      dlg.notify($t('storage.btrfs.applied', { path }));
      await loadBtrfsPolicies();
    } else {
      btrfsPolicyError = r.message || r.error || $t('storage.btrfs.apply_failed');
    }
  }

  async function removeBtrfsPolicy(path: string) {
    if (!(await dlg.ask($t('storage.btrfs.delete_confirm', { path })))) return;
    const r = await api.deleteBtrfsPolicy(path);
    if (r.success) {
      await loadBtrfsPolicies();
    } else {
      btrfsPolicyError = r.message || r.error || $t('storage.btrfs.delete_failed');
    }
  }

  async function loadQuiescenceHooks() {
    const r = await api.snapshotHooks();
    if (r.success && Array.isArray(r.data)) {
      quiescenceHooks = r.data;
      hookError = '';
    } else {
      hookError = r.message || r.error || $t('storage.quiescence.load_failed');
    }
  }

  function splitArgv(value: string): string[] {
    return value.trim().split(/\s+/).filter(Boolean);
  }

  async function createQuiescenceHook() {
    if (!hookName.trim() || !hookPre.trim()) {
      hookError = $t('storage.quiescence.required');
      return;
    }
    hookBusy = true;
    const r = await api.createSnapshotHook(hookName.trim(), splitArgv(hookPre), splitArgv(hookPost));
    hookBusy = false;
    if (r.success) {
      hookName = '';
      hookPre = '';
      hookPost = '';
      hookError = '';
      await loadQuiescenceHooks();
    } else {
      hookError = r.message || r.error || $t('storage.quiescence.save_failed');
    }
  }

  async function toggleQuiescenceHook(hook: QuiescenceHook) {
    const r = await api.updateSnapshotHook(hook.id, hook.name, hook.pre, hook.post, !hook.enabled);
    if (r.success) {
      await loadQuiescenceHooks();
    } else {
      hookError = r.message || r.error || $t('storage.quiescence.save_failed');
    }
  }

  async function deleteQuiescenceHook(hook: QuiescenceHook) {
    if (!(await dlg.ask($t('storage.quiescence.delete_confirm', { name: hook.name })))) return;
    const r = await api.deleteSnapshotHook(hook.id);
    if (r.success) {
      await loadQuiescenceHooks();
    } else {
      hookError = r.message || r.error || $t('storage.quiescence.delete_failed');
    }
  }

  function openImportModal(pool: ImportablePool) {
    importTarget = pool;
    importNewName = '';
    showImportModal = true;
  }

  async function confirmImport() {
    if (!importTarget) return;
    importBusy = importTarget.name;
    const r = await api.importPool(importTarget.name, importTarget.pool_type.toLowerCase(), importNewName.trim() || undefined);
    importBusy = '';
    showImportModal = false;
    if (r.success) {
      await Promise.all([loadImportablePools(), loadVirtualDisks(), loadDisks()]);
    } else {
      dlg.notify(r.message || r.error || $t('storage.import_failed'));
    }
  }

  function vdKindLabel(k: string): string {
    if (k === 'Mdadm') return 'RAID (mdadm)';
    if (k === 'Zfs') return 'ZFS';
    if (k === 'Btrfs') return 'Btrfs';
    return $t('storage.unknown');
  }

  /** A disk's role, in the reader's language (the API sends `Data`, `RAID`…). */
  function diskRoleLabel(role: string | null | undefined): string {
    const key = diskRoleKey(role);
    return key ? $t(key) : (role || $t('storage.not_assigned'));
  }

  /** S.M.A.R.T. verdict, in the reader's language. */
  function smartStatusLabel(status: string | null | undefined): string {
    const key = smartStatusKey(status);
    return key ? $t(key) : (status || $t('storage.unknown'));
  }

  /**
   * A virtual disk's health, in the reader's language. The raw kernel/tool word
   * stays available as the tooltip, which is where an expert looks for it.
   */
  function healthLabel(health: string | null | undefined): string {
    return $t(poolHealthKey(health));
  }

  /** A consistency check's state; descriptive tool output is shown as-is. */
  function scrubLabel(status: string | null | undefined): string {
    const key = scrubStateKey(status);
    if (key) return $t(key);
    // ZFS/Btrfs answer with their own `scan:`/`Status:` line (technical detail,
    // shown verbatim), but the "Not available"/"No scrub in progress" branches
    // are sentences and go through the catalogue.
    return localizeServerMessage(status) || '';
  }

  /**
   * A snapshot schedule's last outcome (`success`/`failed`/…) — the raw token
   * was printed in a French screen as "failed".
   */
  function snapStatusLabel(status: string | null | undefined): string {
    if (!status) return '—';
    const key = `storage.snapshots.status_${status}`;
    const label = $t(key);
    return label === key ? status : label;
  }

  function vdHealthy(v: VirtualDisk): boolean {
    return poolHealthKey(v.health) === 'storage.vd_health_healthy';
  }

  async function scrubVirtualDisk(v: VirtualDisk) {
    if (!(await dlg.ask(translate('storage.vd_scrub_confirm', { name: v.name })))) return;
    virtualBusy = v.name;
    const r = await api.scrubVirtualDisk(v.name);
    virtualBusy = '';
    if (r.success) { await loadVirtualDisks(); }
    else dlg.notify(r.message || r.error || translate('storage.vd_action_failed'));
  }

  async function rebuildVirtualDisk(v: VirtualDisk) {
    if (!(await dlg.ask(translate('storage.vd_rebuild_confirm', { name: v.name })))) return;
    virtualBusy = v.name;
    const r = await api.rebuildRaid(v.name);
    virtualBusy = '';
    if (r.success) { await loadVirtualDisks(); }
    else dlg.notify(r.message || r.error || translate('storage.vd_action_failed'));
  }

  // ── Grow an mdadm array onto an extra disk ──
  let growTarget: VirtualDisk | null = null;
  let growDevices: AvailableDevice[] = [];
  let growDevice = '';
  let growBusy = false;

  async function openGrow(v: VirtualDisk) {
    const r = await api.getRaidAvailableDevices();
    const free = r.success && Array.isArray(r.data) ? (r.data as AvailableDevice[]).filter((d) => !d.inUse) : [];
    if (free.length === 0) {
      dlg.notify(translate('storage.vd_grow_no_free'));
      return;
    }
    growDevices = free;
    growDevice = free[0].name;
    growTarget = v;
  }

  async function confirmGrow() {
    if (!growTarget || !growDevice) return;
    growBusy = true;
    const r = await api.growVirtualDisk(growTarget.name, growDevice);
    growBusy = false;
    growTarget = null;
    if (r.success) { await loadVirtualDisks(); }
    else dlg.notify(r.message || r.error || translate('storage.vd_action_failed'));
  }

  // ── Change an mdadm array's RAID level in place ──
  let levelTarget: VirtualDisk | null = null;
  let levelPlan: RaidLevelPlan | null = null;
  let levelValue = '';
  let levelBackupConfirmed = false;
  let levelLoading = false;
  let levelBusy = false;

  function raidLevelLabel(level: string): string {
    return level.startsWith('raid') ? `RAID ${level.slice(4).toUpperCase()}` : level.toUpperCase();
  }

  function levelAllowedOptions(): RaidLevelOption[] {
    return (levelPlan?.options ?? []).filter((o) => o.allowed);
  }

  function levelRefusedOptions(): RaidLevelOption[] {
    return (levelPlan?.options ?? []).filter((o) => !o.allowed && o.reason);
  }

  async function openLevelChange(v: VirtualDisk) {
    levelTarget = v;
    levelPlan = null;
    levelValue = '';
    levelBackupConfirmed = false;
    levelLoading = true;
    const r = await api.getVirtualDiskLevelOptions(v.name);
    levelLoading = false;
    if (r.success && r.data) {
      levelPlan = r.data as RaidLevelPlan;
      const first = levelAllowedOptions()[0];
      if (first) levelValue = first.level;
    } else {
      levelTarget = null;
      dlg.notify(r.message || r.error || translate('storage.vd_level_load_failed'));
    }
  }

  async function confirmLevelChange() {
    if (!levelTarget || !levelValue || !levelBackupConfirmed) return;
    levelBusy = true;
    const r = await api.migrateVirtualDiskLevel(levelTarget.name, levelValue, true);
    levelBusy = false;
    levelTarget = null;
    if (r.success) { await loadVirtualDisks(); }
    else dlg.notify(r.message || r.error || translate('storage.vd_action_failed'));
  }

  async function destroyVirtualDisk(v: VirtualDisk) {
    // Irreversible: every file on the disk is lost and the member superblocks
    // are erased, so the confirmation names the disk and requires its name to
    // be typed before the button enables (ROADMAP 7.3). Like DSM, it also asks
    // for the administrator's own password; the server re-verifies it before
    // touching the disk.
    if (!(await dlg.ask(translate('storage.vd_destroy_confirm', { name: v.name }), {
      requireText: v.name,
      requirePassword: true,
    }))) return;
    virtualBusy = v.name;
    const r = await api.destroyVirtualDisk(v.name, v.name, dlg.password);
    virtualBusy = '';
    // Reload on failure too: a teardown that unmounted the array and then
    // aborted leaves the server showing it as unmounted, and the card used to
    // keep the stale "· /mnt/raid/x" line from before the attempt.
    if (r.success) { await Promise.all([loadVirtualDisks(), loadDisks()]); }
    else {
      await loadVirtualDisks();
      dlg.notify(r.message || r.error || translate('storage.vd_action_failed'));
    }
  }

  // ── Cache tier ──
  async function loadCache() {
    cacheLoading = true;
    cacheError = '';
    try {
      const [settingsResp, poolsResp, sharesResp, runsResp] = await Promise.all([
        api.getCacheSettings(),
        api.getCachePools(),
        api.getCacheShares(),
        api.getCacheMoverRuns(),
      ]);
      if (settingsResp.success && settingsResp.data) cacheSettings = settingsResp.data;
      if (poolsResp.success && poolsResp.data) cachePools = poolsResp.data;
      if (sharesResp.success && sharesResp.data) cacheShares = sharesResp.data;
      if (runsResp.success && runsResp.data) cacheRuns = runsResp.data;
    } catch (e) {
      cacheError = $t('cache.load_failed');
    } finally {
      cacheLoading = false;
    }
    await loadZfsCache();
  }

  async function loadZfsCache() {
    zfsError = '';
    const resp = await api.getZfsCache();
    if (resp.success && resp.data) {
      zfsCacheAvailable = !!resp.data.available;
      zfsPools = resp.data.pools ?? [];
      zfsCandidates = resp.data.candidates ?? [];
      if (!zfsPools.some((p) => p.pool === zfsForm.pool)) {
        zfsForm.pool = zfsPools[0]?.pool ?? '';
      }
    } else {
      zfsError = resp.message || resp.error || $t('cache.zfs_load_failed');
    }
  }

  /**
   * A spinning disk is refused by the server: say so before submitting.
   * A plain function, not `$derived` — this component is still in legacy
   * reactivity mode (`$:` above), and mixing the two modes is an error.
   */
  function zfsDeviceRefusal(): string {
    const candidate = zfsCandidates.find((c) => c.name === zfsForm.device);
    if (!candidate) return $t('cache.zfs_pick_device');
    if (candidate.rotational) return $t('cache.zfs_need_flash');
    return '';
  }

  async function attachZfsCache() {
    if (!zfsForm.pool || !zfsForm.device) return;
    zfsBusy = true;
    zfsError = '';
    zfsNotice = '';
    const resp = await api.attachZfsCache({
      pool: zfsForm.pool,
      kind: zfsForm.kind,
      device: zfsForm.device,
    });
    if (resp.success) {
      zfsNotice = $t('cache.zfs_attached', { device: zfsForm.device, pool: zfsForm.pool });
      zfsForm.device = '';
      await loadZfsCache();
    } else {
      zfsError = resp.message || resp.error || $t('cache.zfs_action_failed');
    }
    zfsBusy = false;
  }

  async function detachZfsCache(pool: string, device: string) {
    zfsBusy = true;
    zfsError = '';
    zfsNotice = '';
    const resp = await api.detachZfsCache({ pool, device });
    if (resp.success) {
      zfsNotice = $t('cache.zfs_detached', { device, pool });
      await loadZfsCache();
    } else {
      zfsError = resp.message || resp.error || $t('cache.zfs_action_failed');
    }
    zfsBusy = false;
  }

  async function saveCacheSettings() {
    cacheBusy = true;
    try {
      const resp = await api.updateCacheSettings({
        cache_pool: cacheSettings.cache_pool,
        mover_cron: cacheSettings.mover_cron,
        mover_enabled: cacheSettings.mover_enabled,
        min_free_percent: cacheSettings.min_free_percent,
        mover_age_days: cacheSettings.mover_age_days,
        mover_excludes: cacheSettings.mover_excludes,
        mover_bwlimit: cacheSettings.mover_bwlimit,
      });
      if (resp.success) {
        await loadCache();
      } else {
        cacheError = resp.message || $t('cache.config_save_failed');
      }
    } catch {
      cacheError = $t('cache.config_save_failed');
    } finally {
      cacheBusy = false;
    }
  }

  async function runMover() {
    cacheBusy = true;
    cacheError = '';
    try {
      const resp = await api.runCacheMover();
      if (resp.success && resp.data?.job_id) {
        const jobId = resp.data.job_id;
        moverJobId = jobId;
        moverRunning = true;
        moverProgress = 0;
        moverProgressMsg = $t('cache.mover_started');
        const stop = api.subscribeToProgress(
          jobId,
          (event) => {
            moverProgress = Math.round(event.progress || 0);
            moverProgressMsg = event.message || '';
          },
          async () => {
            moverRunning = false;
            moverJobId = null;
            moverProgress = 100;
            stop();
            await loadCache();
          },
          () => {
            moverRunning = false;
            moverJobId = null;
            stop();
          }
        );
      } else {
        cacheError = resp.message || $t('cache.mover_failed');
      }
    } catch {
      cacheError = $t('cache.mover_failed');
    } finally {
      cacheBusy = false;
    }
  }

  function openCacheShareModal() {
    newShareName = '';
    newShareMode = 'yes';
    newShareTarget = cachePools.length > 0 ? cachePools[0].name : '';
    showCacheShareModal = true;
  }

  async function createCacheShare() {
    if (!newShareName.trim() || !newShareTarget) return;
    cacheBusy = true;
    try {
      const resp = await api.createCacheShare({
        name: newShareName.trim(),
        cache_mode: newShareMode,
        target_pool: newShareTarget,
      });
      if (resp.success) {
        showCacheShareModal = false;
        await loadCache();
      } else {
        cacheError = resp.message || $t('cache.share_create_failed');
      }
    } catch {
      cacheError = $t('cache.share_create_failed');
    } finally {
      cacheBusy = false;
    }
  }

  async function updateShareMode(share: CacheShareLocal, mode: string) {
    cacheBusy = true;
    try {
      const resp = await api.updateCacheShare(share.name, { cache_mode: mode });
      if (resp.success) {
        await loadCache();
      } else {
        cacheError = resp.message || $t('cache.share_update_failed');
      }
    } catch {
      cacheError = $t('cache.share_update_failed');
    } finally {
      cacheBusy = false;
    }
  }

  async function deleteCacheShare(share: CacheShareLocal) {
    if (!(await dlg.ask($t('cache.delete_confirm').replace('%name%', share.name)))) return;
    cacheBusy = true;
    try {
      const resp = await api.deleteCacheShare(share.name);
      if (resp.success) {
        await loadCache();
      } else {
        cacheError = resp.message || $t('cache.share_delete_failed');
      }
    } catch {
      cacheError = $t('cache.share_delete_failed');
    } finally {
      cacheBusy = false;
    }
  }

  async function loadRemovable() {
    const resp = await api.getStorageRemovable();
    if (resp.success && resp.data) removable = resp.data;
  }

  async function loadEncryptedVolumes() {
    const resp = await api.getEncryptedVolumes();
    if (resp.success && resp.data) encryptedVolumes = resp.data;
  }

  async function loadEncryptionAvailableDevices() {
    const resp = await api.getEncryptionAvailableDevices();
    if (resp.success && resp.data) encryptionAvailableDevices = resp.data.filter((d: AvailableDevice) => !d.inUse);
  }

  async function refreshAll() {
    loading = true;
    await Promise.all([loadDisks(), loadVirtualDisks(), loadPartitions(), loadRemovable(), loadEncryptedVolumes(), loadCache(), loadImportablePools()]);
    loading = false;
  }

  function openEncryptModal() {
    encryptDevice = '';
    encryptFilesystem = 'ext4';
    encryptLabel = '';
    encryptPassphrase = '';
    encryptPassphraseConfirm = '';
    encryptJobId = null;
    encryptProgress = 0;
    encryptProgressMsg = '';
    showEncryptModal = true;
    loadEncryptionAvailableDevices();
  }

  async function confirmEncryptVolume() {
    if (encryptJobId) return; // a job is already running for this modal
    if (!encryptDevice || !encryptLabel.trim()) {
      dlg.notify(translate('encryption.error_missing_fields'));
      return;
    }
    if (encryptPassphrase.length < MIN_ENCRYPTION_PASSPHRASE) {
      dlg.notify(translate('encryption.error_passphrase_length'));
      return;
    }
    if (encryptPassphrase !== encryptPassphraseConfirm) {
      dlg.notify(translate('encryption.error_passphrase_mismatch'));
      return;
    }
    encryptionBusy = true;
    const resp = await api.createEncryptedVolume({
      device: encryptDevice,
      filesystem: encryptFilesystem,
      label: encryptLabel.trim(),
      passphrase: encryptPassphrase,
    });
    encryptionBusy = false;
    if (!resp.success || !resp.data?.job_id) {
      dlg.notify(resp.message || resp.error || translate('encryption.error_create_failed'));
      return;
    }
    // The request only starts the job: follow the milestones, then reload.
    const jobId = resp.data.job_id as string;
    encryptJobId = jobId;
    encryptProgress = 0;
    encryptProgressMsg = translate('encryption.progress_started');
    encryptStopStream = api.subscribeToProgress(
      jobId,
      (event) => {
        encryptProgress = Math.round(event.progress || 0);
        encryptProgressMsg = event.message || encryptProgressMsg;
      },
      async () => {
        encryptProgress = 100;
        encryptStopStream?.();
        encryptStopStream = null;
        encryptJobId = null;
        showEncryptModal = false;
        await Promise.all([loadDisks(), loadPartitions(), loadEncryptedVolumes()]);
      },
      () => {
        // A failed job answers on the same stream: report it and reload, the
        // device may have been rolled back to the available pool.
        encryptStopStream?.();
        encryptStopStream = null;
        encryptJobId = null;
        dlg.notify(encryptProgressMsg || translate('encryption.error_create_failed'));
        Promise.all([loadDisks(), loadPartitions(), loadEncryptedVolumes()]);
      }
    );
  }

  function openRotateModal(volume: EncryptedVolume) {
    rotateVolume = volume;
    rotateOld = '';
    rotateNew = '';
    rotateNewConfirm = '';
  }

  async function confirmRotatePassphrase() {
    if (!rotateVolume) return;
    if (!rotateOld) {
      dlg.notify(translate('encryption.error_current_passphrase_required'));
      return;
    }
    if (rotateNew.length < MIN_ENCRYPTION_PASSPHRASE) {
      dlg.notify(translate('encryption.error_passphrase_length'));
      return;
    }
    if (rotateNew !== rotateNewConfirm) {
      dlg.notify(translate('encryption.error_passphrase_mismatch'));
      return;
    }
    rotateBusy = true;
    const resp = await api.changeEncryptedVolumePassphrase(rotateVolume.id, rotateOld, rotateNew);
    rotateBusy = false;
    if (resp.success) {
      dlg.notify(translate('encryption.passphrase_changed'));
      rotateVolume = null;
      rotateOld = '';
      rotateNew = '';
      rotateNewConfirm = '';
    } else {
      dlg.notify(resp.message || resp.error || translate('encryption.error_passphrase_change_failed'));
    }
  }

  async function unlockVolume(volume: EncryptedVolume) {
    const passphrase = unlockPassphrase[volume.id];
    if (!passphrase) return;
    encryptionBusy = true;
    const resp = await api.unlockEncryptedVolume(volume.id, passphrase);
    encryptionBusy = false;
    if (resp.success) {
      unlockPassphrase[volume.id] = '';
      await Promise.all([loadDisks(), loadPartitions(), loadEncryptedVolumes()]);
    } else {
      dlg.notify(resp.message || resp.error || translate('encryption.error_unlock_failed'));
    }
  }

  async function lockVolume(volume: EncryptedVolume) {
    encryptionBusy = true;
    const resp = await api.lockEncryptedVolume(volume.id);
    encryptionBusy = false;
    if (resp.success) await Promise.all([loadDisks(), loadPartitions(), loadEncryptedVolumes()]);
    else dlg.notify(resp.message || resp.error || translate('encryption.error_lock_failed'));
  }

  async function deleteVolume(volume: EncryptedVolume) {
    if (!(await dlg.ask(translate('encryption.delete_confirm', { label: volume.label })))) return;
    encryptionBusy = true;
    const resp = await api.deleteEncryptedVolume(volume.id);
    encryptionBusy = false;
    if (resp.success) {
      // The key slots are gone; a cleanup warning (signature still on the
      // disk, fstab block left behind) is still worth showing.
      const warnings: string[] = resp.data?.warnings ?? [];
      if (warnings.length > 0) dlg.notify(warnings.join(' '));
      await Promise.all([loadDisks(), loadPartitions(), loadEncryptedVolumes()]);
    } else {
      dlg.notify(resp.message || resp.error || translate('encryption.error_delete_failed'));
    }
  }

  function onVisibilityChange() {
    if (document.visibilityState === 'visible') {
      loadRemovable();
    }
  }

  $: totalDisks = disks.length;
  $: healthyDisks = disks.filter(d => d.smart_status === 'Healthy').length;
  $: failedDisks = disks.filter(d => d.smart_status === 'Failed').length;
  $: mountedPartitions = partitions.filter(p => p.mount_point && p.mount_point !== '').length;

  $: totalCapacity = disks.reduce((sum, d) => sum + d.size, 0);

  function formatBytes(bytes: number): string {
    if (!bytes) return '0 B';
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    let i = 0;
    let val = bytes;
    while (val >= 1024 && i < units.length - 1) { val /= 1024; i++; }
    return `${val.toFixed(1)} ${units[i]}`;
  }

  // ── SMART test functions ──
  let smartPollerActive = false;

  async function loadSmartCapabilities() {
    if (!selectedDisk) return;
    smartBusy = true;
    try {
      const resp = await api.getDiskSmartCapabilities(selectedDisk.name);
      if (resp.success && resp.data) {
        smartCapabilities = resp.data.capabilities;
        smartTestStatus = resp.data.test_status;
        if (smartTestStatus?.in_progress) {
          startSmartPolling();
        }
      }
    } catch {
      // silent
    } finally {
      smartBusy = false;
    }
  }

  async function handleSmartTestStart() {
    if (!selectedDisk || smartBusy) return;
    smartBusy = true;
    smartTestError = '';
    try {
      const resp = await api.startDiskSmartTest(selectedDisk.name, smartTestType);
      if (resp.success) {
        // Start polling for status
        smartTestStatus = { in_progress: true, progress_pct: 99, remaining_minutes: resp.data?.estimated_remaining_minutes || 0, last_result: null };
        startSmartPolling();
      } else {
        // Inline, next to the button: a notice behind the disk window left
        // the person staring at an unchanged card.
        smartTestError = resp.message || resp.error || translate('common.action_failed');
      }
    } catch (e) {
      smartTestError = e instanceof Error ? e.message : translate('common.action_failed');
    } finally {
      smartBusy = false;
    }
  }

  function startSmartPolling() {
    smartPollerActive = true;
    smartPoller = setInterval(async () => {
      if (!selectedDisk || !smartPollerActive) return;
      try {
        const resp = await api.getDiskSmartTestStatus(selectedDisk.name);
        if (resp.success && resp.data) {
          const st = resp.data.test_status;
          smartTestStatus = st;
          if (!st.in_progress && smartPollerActive) {
            stopSmartPolling();
          }
        }
      } catch {
        // if network error, keep polling
      }
    }, 3000);
  }

  function stopSmartPolling() {
    smartPollerActive = false;
    if (smartPoller !== null) {
      clearInterval(smartPoller);
      smartPoller = null;
    }
  }

  // ── Circular diagram: compute partition usage for a disk ──
  function diskPartitions(disk: PhysicalDisk): PartitionInfo[] {
    return partitions.filter(p => p.device.startsWith(`/dev/${disk.name}`));
  }

  function diskPartitionUsageSlices(disk: PhysicalDisk): { label: string; value: number; color: string; percent: number }[] {
    const slices: { label: string; value: number; color: string; percent: number }[] = [];
    const parts = diskPartitions(disk);
    const totalSize = disk.size;

    if (totalSize === 0) return slices;

    let accounted = 0;
    // Ring strokes + legend swatches sit on white: every stop must clear
    // 3:1 as a graphical object (WCAG 1.4.11) — #14b8a6 (2.49:1) →
    // #0F766E (5.47:1), #f97316 (2.80:1) → #C2410C (5.18:1).
    const colors = ['var(--hv-primary)', 'var(--hv-success)', 'var(--hv-warning)', 'var(--hv-app-groups-c)', 'var(--hv-app-widgets-c)', 'var(--hv-app-chat-c)', 'var(--hv-app-backup-c)', 'var(--hv-app-dashboard-c)'];

    parts.forEach((p, i) => {
      const mountLabel = p.mount_point || p.device;
      const percent = (p.size / totalSize) * 100;
      slices.push({
        label: mountLabel,
        value: p.size,
        color: colors[i % colors.length],
        percent,
      });
      accounted += p.size;
    });

    // Remaining unpartitioned space
    const unaccounted = totalSize - accounted;
    if (unaccounted > 0) {
      slices.push({
        label: $t('storage.unpartitioned'),
        value: unaccounted,
        color: 'var(--hv-border)',
        percent: (unaccounted / totalSize) * 100,
      });
    }

    return slices;
  }

  function connLabel(type: string): string {
    return type?.toUpperCase() || '-';
  }

  function openDiskDetail(disk: PhysicalDisk) {
    stopSmartPolling();
    selectedDisk = disk;
    showDiskModal = true;
    smartCapabilities = null;
    smartTestStatus = null;
    smartTestError = '';
    showDiskUsage = false;
    loadSmartCapabilities();
  }

  function usageColor(percent: number): string {
    if (percent >= 90) return 'var(--hv-error)';
    if (percent >= 75) return 'var(--hv-warning, var(--hv-warning))';
    return 'var(--hv-success, var(--hv-success))';
  }

  function capacityStr(bytes: number): string {
    const { value, unit } = byteParts(bytes);
    return `${value} ${unit}`;
  }

  /** Capacity split for the card's big-number/small-unit typography. */
  function capacityMain(bytes: number): string {
    return byteParts(bytes).value;
  }

  function capacityUnit(bytes: number): string {
    return byteParts(bytes).unit;
  }


// Shared shapes (appliance tokens only — the per-app CSS vocabulary is gone).
  const usageTrack = 'h-2 rounded-full bg-[var(--hv-shell-border-soft)] overflow-hidden';
  const inpSel = 'w-full box-border h-11 px-3 border border-[var(--hv-shell-border-strong)] rounded-lg bg-[var(--hv-shell-border-soft)] text-[var(--hv-shell-text-strong)] text-sm outline-none transition-colors focus:border-[var(--hv-primary)]';
  const encInput = cn(inpSel, 'mb-3');
</script>
<PageLayout
  title={$t('storage.title')}
  data-testid="storage-page"
  tabs={[
    { id: 'disks', label: $t('storage.tab_disks'), icon: IconServer, count: totalDisks },
    { id: 'virtual', label: $t('storage.tab_virtual_disks'), icon: IconStack, count: virtualDisks.length || undefined },
    { id: 'partitions', label: $t('storage.tab_partitions'), icon: IconActivity, count: partitions.length },
    { id: 'removable', label: $t('storage.tab_removable'), icon: IconUsb, count: removable.length },
    { id: 'encryption', label: $t('encryption.tab'), icon: IconLock, count: encryptedVolumes.length },
    { id: 'cache', label: $t('cache.tab'), icon: IconBolt, count: cacheShares.length || undefined },
    { id: 'snapshots', label: $t('storage.tabs.snapshots'), icon: IconCamera, count: snapshotSchedules.length || undefined },
    { id: 'compression', label: $t('storage.btrfs.tab'), icon: IconDatabase, count: btrfsPolicies.length || undefined }
  ]}
  bind:activeTab
  onTabChange={(id) => { if (id === 'snapshots') { loadSnapshotSchedules(); loadSnapshotLocks(); loadQuiescenceHooks(); } if (id === 'compression') loadBtrfsPolicies(); }}
  footerMode="status"
>
  {#snippet icon()}
    <IconServer strokeWidth={1.8} />
  {/snippet}

  <!-- The guided-redundancy dialog used to be offered ONLY from the
       virtual-disks empty state, so as soon as the machine had one array the
       suggestions became unreachable — exactly when a user adds a disk and
       wants to know what it could become. The toolbar entry appears on the
       same tab once there is something to compare against; the empty state
       keeps its own call to action so a fresh machine still has one click. -->
  {#snippet toolbarRight()}
    {#if $isAdmin && activeTab === 'virtual' && virtualDisks.length > 0}
      <Button
        variant="secondary"
        data-testid="storage-guided-redundancy"
        onclick={() => (showGuidedRedundancy = true)}
      >
        <IconTool size={16} /> {$t('storage.guided_redundancy')}
      </Button>
    {/if}
  {/snippet}

  {#if loading}
    <div data-testid="storage-loading" class="flex flex-col gap-3" role="status">
      <span class="sr-only">{$t('storage.analyzing_devices')}</span>
      <div class="grid grid-cols-2 @min-[880px]:grid-cols-4 gap-3" aria-hidden="true">
        {#each Array(4) as _, i}
          <div class="flex flex-col gap-2 rounded-2xl border border-border bg-card px-5 py-4 shadow-[var(--hv-shell-shadow-card)]">
            <span class="hv-skeleton-text block" style="width: {55 + ((i * 31) % 25)}%"></span>
            <span class="hv-skeleton-text block" style="width: {35 + ((i * 17) % 30)}%; height: 1.5em"></span>
          </div>
        {/each}
      </div>
      <div class="flex flex-col gap-3 rounded-2xl border border-border bg-card px-5 py-4 shadow-[var(--hv-shell-shadow-card)]" aria-hidden="true">
        {#each Array(4) as _, i}
          <span class="hv-skeleton-text block" style="width: {45 + ((i * 31 + 17) % 36)}%"></span>
        {/each}
      </div>
    </div>
  {:else}
    <div data-testid="storage-stats" class="grid grid-cols-2 @min-[880px]:grid-cols-4 gap-3 mb-5">
      <StatCard data-testid="storage-stat-card" label={$t('storage.total_capacity')}>
        {#snippet value()}{capacityMain(totalCapacity)}<span class="text-sm text-[var(--hv-shell-text)]">{capacityUnit(totalCapacity)}</span>{/snippet}
      </StatCard>
      <StatCard data-testid="storage-stat-card" label={$t('storage.installed_disks')} value={`${totalDisks}`} />
      <StatCard data-testid="storage-stat-card" label={$t('storage.healthy_total')}>
        {#snippet value()}<span class={failedDisks > 0 ? 'text-[var(--hv-warning)]' : ''}>{healthyDisks}<span class="text-sm text-[var(--hv-shell-text)]">/{totalDisks}</span></span>{/snippet}
      </StatCard>
      <StatCard data-testid="storage-stat-card" label={$t('storage.mounted_partitions')} value={`${mountedPartitions}`} />
    </div>

    <div data-testid="storage-tab-panel" class="flex flex-col gap-4">
      {#if activeTab === 'disks'}
        {#if disks.length === 0}
          <EmptyState data-testid="storage-empty" title={$t('storage.no_disks_detected')} description={$t('storage.no_disks_hint')}>
            {#snippet iconSnippet()}<IconServer size={32} strokeWidth={1.8} />{/snippet}
          </EmptyState>
        {:else}
          <div data-testid="storage-disk-grid" class="grid gap-4 [grid-template-columns:repeat(auto-fill,minmax(260px,1fr))]">
            {#each disks as disk}
              <button data-testid="storage-disk-card" class="flex flex-col gap-4 px-4 py-4 rounded-lg bg-card border border-border shadow-[var(--hv-shell-shadow-card)] text-left cursor-pointer transition-colors hover:border-[var(--hv-shell-border-strong)]" onclick={() => openDiskDetail(disk)}>
                <div class="flex items-center gap-3">
                  <span class={cn('w-2.5 h-2.5 rounded-full flex-none', disk.smart_status === 'Healthy' ? 'bg-[var(--hv-success)]' : disk.smart_status === 'Failed' ? 'bg-[var(--hv-error)]' : 'bg-[var(--hv-warning)]')}></span>
                  <div class="flex-1 min-w-0">
                    <div class="text-sm font-bold text-[var(--hv-shell-text-strong)] font-[family-name:var(--hv-font-mono)]">{disk.device}</div>
                    <div class="text-xs text-[var(--hv-shell-text)] truncate">{disk.model || disk.serial || $t('health.unknown')}</div>
                  </div>
                  <span class="text-micro font-bold uppercase tracking-wide px-2 py-1 rounded-md bg-[var(--hv-shell-border-soft)] text-[var(--hv-shell-text-2)]">{connLabel(disk.connection_type)}</span>
                </div>
                <div class="flex flex-col gap-2">
                  <div class="flex items-center justify-between text-xs">
                    <span class="text-[var(--hv-shell-text-2)]">{$t('storage.capacity')}</span>
                    <span class="font-semibold text-[var(--hv-shell-text-strong)]">{capacityStr(disk.size)}</span>
                  </div>
                  {#if disk.temperature != null}
                    <div class="flex items-center justify-between text-xs">
                      <span class="text-[var(--hv-shell-text-2)]">{$t('storage.temperature')}</span>
                      <span class="inline-flex items-center gap-1 font-semibold text-[var(--hv-shell-text-strong)]"><IconThermometer size={12} />{disk.temperature.toFixed(0)}&deg;C</span>
                    </div>
                  {/if}
                  <div class="flex items-center justify-between text-xs">
                    <span class="text-[var(--hv-shell-text-2)]">{$t('storage.smart')}</span>
                    <span class={cn('font-semibold', disk.smart_status === 'Healthy' ? 'text-[var(--hv-success)]' : disk.smart_status === 'Failed' ? 'text-[var(--hv-error)]' : 'text-[var(--hv-warning)]')}>{smartStatusLabel(disk.smart_status)}</span>
                  </div>
                  <div class="flex items-center justify-between text-xs">
                    <span class="text-[var(--hv-shell-text-2)]">{$t('storage.partitions')}</span>
                    <span class="font-semibold text-[var(--hv-shell-text-strong)]">{disk.partition_count}</span>
                  </div>
                </div>
              </button>
            {/each}
          </div>
        {/if}

      {:else if activeTab === 'virtual'}
        {#if importablePools.length > 0}
          <div class="mb-4 px-5 py-4 rounded-2xl bg-[var(--hv-warning-bg)] border border-[var(--hv-warning)]" data-testid="storage-importable-pools">
            <div class="flex items-center gap-2 mb-2">
              <IconAlertTriangle size={18} />
              <h3 class="text-c-card-title font-bold text-[var(--hv-shell-text-strong)]">{$t('storage.import_pools_title')}</h3>
            </div>
            <p class="text-xs text-[var(--hv-shell-text-2)] mb-3">{$t('storage.import_pools_hint')}</p>
            <div class="flex flex-col gap-2">
              {#each importablePools as p (p.pool_type + ':' + p.name)}
                <div class="flex items-center gap-3 flex-wrap" data-testid="storage-importable-pool">
                  <span class="text-c-base font-bold font-[family-name:var(--hv-font-mono)] text-[var(--hv-shell-text-strong)]">{p.name}</span>
                  <span class="text-micro font-bold uppercase px-2 py-0.5 rounded-full bg-[var(--hv-shell-fill)] text-[var(--hv-shell-text-2)]">{vdKindLabel(p.pool_type)}</span>
                  <span class="text-xs text-[var(--hv-shell-text-2)]">{p.devices.length} {$t('storage.unit_disks')}{#if p.state && p.state !== 'unknown'} · {p.state}{/if}</span>
                  <span class="flex-1"></span>
                  {#if $isAdmin}
                    <Button variant="primary" disabled={importBusy === p.name} onclick={() => openImportModal(p)}><IconPlus size={16} /> {$t('storage.import_pool')}</Button>
                  {/if}
                </div>
              {/each}
            </div>
          </div>
        {/if}

        {#if $isAdmin}
          <div
            data-testid="storage-raid-speed"
            class="mb-4 px-5 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)]"
          >
            <h3 class="m-0 text-c-card-title font-bold text-[var(--hv-shell-text-strong)]">{$t('storage.raid_speed_title')}</h3>
            <p class="m-0 mt-1 text-xs text-[var(--hv-shell-text-2)]">{$t('storage.raid_speed_hint')}</p>
            <div class="mt-3 flex items-end gap-3 flex-wrap">
              <label class="flex flex-col gap-1 text-xs text-[var(--hv-shell-text-2)]">
                <span>{$t('storage.raid_speed_profile')}</span>
                <select class={inpSel} bind:value={raidSpeedProfile} data-testid="storage-raid-speed-select">
                  <option value="low">{$t('storage.raid_speed_low')}</option>
                  <option value="balanced">{$t('storage.raid_speed_balanced')}</option>
                  <option value="fast">{$t('storage.raid_speed_fast')}</option>
                </select>
              </label>
              <Button variant="primary" disabled={raidSpeedBusy} onclick={saveRaidSpeed}>
                {$t('common.save')}
              </Button>
            </div>
            {#if raidSpeedNotice}
              <p class="m-0 mt-2 text-xs text-[var(--hv-shell-text-2)]" data-testid="storage-raid-speed-notice">{raidSpeedNotice}</p>
            {/if}
          </div>
        {/if}

        {#if virtualDisks.length === 0}
          <EmptyState data-testid="storage-empty" title={$t('storage.no_virtual_disks')} description={$t('storage.no_virtual_disks_hint')}>
            {#snippet iconSnippet()}<IconStack size={32} strokeWidth={1.8} />{/snippet}
            {#snippet action()}
              {#if $isAdmin}
                <Button variant="primary" onclick={() => showGuidedRedundancy = true}>
                  <IconTool size={16} /> {$t('storage.guided_redundancy')}
                </Button>
              {/if}
            {/snippet}
          </EmptyState>
        {:else}
          <div class="flex flex-col gap-3">
            {#each virtualDisks as v (v.name)}
              <div data-testid="storage-vd-card" class="px-5 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)]">
                <div class="flex items-center gap-3 flex-wrap">
                  <span class={cn('grid place-items-center w-10 h-10 rounded-lg flex-none', vdHealthy(v) ? 'bg-[var(--hv-primary-light)] text-[var(--hv-primary-700)]' : 'bg-[var(--hv-warning-bg)] text-[var(--hv-warning)]')}><IconStack size={20} /></span>
                  <div class="flex-1 min-w-0">
                    <div class="flex items-center gap-2 flex-wrap">
                      <span class="text-c-card-title font-bold text-[var(--hv-shell-text-strong)] font-[family-name:var(--hv-font-mono)]">{v.name}</span>
                      <span class="text-micro font-bold uppercase px-2 py-0.5 rounded-full bg-[var(--hv-primary-light)] text-[var(--hv-primary-700)]">{vdKindLabel(v.pool_type)}</span>
                      {#if v.raid_profile}<span class="text-micro font-bold uppercase px-2 py-0.5 rounded-full bg-[var(--hv-shell-border-soft)] text-[var(--hv-shell-text-2)]">{v.raid_profile}</span>{/if}
                    </div>
                    <span class="text-xs text-[var(--hv-shell-text)]">
                      {v.device_count} {$t('storage.unit_disks')}
                      {#if v.mount_point} · {v.mount_point}{/if}
                    </span>
                  </div>
                  <span class={cn('inline-flex items-center gap-1.5 text-c-xs font-semibold', vdHealthy(v) ? 'text-[var(--hv-success)]' : 'text-[var(--hv-warning)]')} title={v.health || ''}>
                    {#if vdHealthy(v)}<IconShieldCheckered size={13} />{:else}<IconAlertTriangle size={13} />{/if}
                    {healthLabel(v.health)}
                  </span>
                </div>
                <div class="mt-3">
                  <div class={usageTrack}>
                    <div class="h-full rounded-full" style="width: {v.size_bytes > 0 ? Math.min(100, Math.max(2, (v.used_bytes / v.size_bytes) * 100)) : 0}%; background: {vdHealthy(v) ? 'var(--hv-primary)' : 'var(--hv-warning)'};"></div>
                  </div>
                  <span class="mt-1.5 block text-xs text-[var(--hv-shell-text-2)]">{capacityMain(v.used_bytes)} {capacityUnit(v.used_bytes)} / {capacityMain(v.size_bytes)} {capacityUnit(v.size_bytes)}</span>
                </div>
                <div class="flex gap-2.5 mt-3">
                  {#if v.pool_type === 'Mdadm'}
                    <Button variant="ghost" disabled={virtualBusy === v.name} onclick={() => rebuildVirtualDisk(v)}><IconTool size={16} /> {$t('storage.vd_rebuild')}</Button>
                    <Button variant="ghost" disabled={virtualBusy === v.name} onclick={() => openGrow(v)}><IconPlus size={16} /> {$t('storage.vd_grow')}</Button>
                    <Button variant="ghost" disabled={virtualBusy === v.name} onclick={() => openLevelChange(v)}><IconArrowsExchange size={16} /> {$t('storage.vd_level_change')}</Button>
                  {:else}
                    <Button variant="ghost" disabled={virtualBusy === v.name} onclick={() => scrubVirtualDisk(v)}><IconShieldCheckered size={16} /> {$t('storage.vd_scrub')}</Button>
                    {#if v.pool_type === 'Btrfs'}
                      <Button variant="ghost" disabled={virtualBusy === v.name} onclick={() => prepareBtrfsLayout(v)}><IconArrowBackUp size={16} /> {$t('storage.snapshots.btrfs_layout')}</Button>
                    {/if}
                  {/if}
                  <Button variant="ghost" disabled={scrubStatusBusy === v.name} onclick={() => refreshScrubStatus(v)}><IconActivity size={16} /> {$t('storage.vd_scrub_status')}</Button>
                  <Button variant="danger" disabled={virtualBusy === v.name} onclick={() => destroyVirtualDisk(v)}><IconTrash size={16} /> {$t('storage.vd_destroy')}</Button>
                </div>
                {#if scrubStatus[v.name]}
                  <div class="mt-2 flex items-center gap-2 text-xs" data-testid="storage-vd-scrub-status">
                    {#if scrubStatus[v.name].in_progress}<IconActivity size={13} class="text-[var(--hv-primary)]" />{:else}<IconShieldCheckered size={13} class="text-[var(--hv-success)]" />{/if}
                    <span class="text-[var(--hv-shell-text-2)]">{scrubLabel(scrubStatus[v.name].status)}</span>
                  </div>
                {/if}
              </div>
            {/each}
          </div>
          <p class="text-xs text-center text-[var(--hv-shell-text)]">{$t('storage.vd_create_note')}</p>
        {/if}

      {:else if activeTab === 'partitions'}
        {#if partitions.length === 0}
          <EmptyState data-testid="storage-empty" title={$t('storage.no_partitions')} description={$t('storage.no_partitions_hint')}>
            {#snippet iconSnippet()}<IconActivity size={32} strokeWidth={1.8} />{/snippet}
          </EmptyState>
        {:else}
          <div class="flex flex-col gap-2.5">
            {#each partitions as p}
              <div class="px-4 py-3 rounded-lg bg-[var(--hv-shell-card)] border border-[var(--hv-shell-border)]">
                <div class="flex items-center gap-2.5 flex-wrap">
                  <span class="text-sm font-bold text-[var(--hv-shell-text-strong)] font-[family-name:var(--hv-font-mono)]">{p.device}</span>
                  {#if p.filesystem}<span class="text-micro font-bold uppercase px-2 py-0.5 rounded-full bg-[var(--hv-shell-border-soft)] text-[var(--hv-shell-text-2)]">{p.filesystem}</span>{/if}
                  <span class={cn('text-xs', p.mount_point ? 'text-[var(--hv-shell-text-2)]' : 'text-[var(--hv-shell-text-3)]')}>{p.mount_point || $t('storage.not_mounted')}</span>
                </div>
                <div class="mt-2.5">
                  <div class={usageTrack}>
                    <div class="h-full rounded-full" style="width: {Math.max(2, p.percent)}%; background: {usageColor(p.percent)};"></div>
                  </div>
                  <span class="mt-1.5 block text-xs text-[var(--hv-shell-text-2)]"><strong class="text-[var(--hv-shell-text-strong)]">{p.percent}%</strong> · {formatBytes(p.available)} {$t('common.free')} / {formatBytes(p.size)}</span>
                </div>
              </div>
            {/each}
          </div>
        {/if}

      {:else if activeTab === 'removable'}
        {#if removable.length === 0}
          <EmptyState data-testid="storage-empty" title={$t('storage.no_removable')} description={$t('storage.no_removable_hint')}>
            {#snippet iconSnippet()}<IconUsb size={32} strokeWidth={1.8} />{/snippet}
          </EmptyState>
        {:else}
          <div class="grid gap-3 [grid-template-columns:repeat(auto-fill,minmax(220px,1fr))]">
            {#each removable as r}
              <div data-testid="storage-rem-card" class="px-4 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)]">
                <div class="flex items-center gap-2.5">
                  <span class={cn('w-2.5 h-2.5 rounded-full flex-none', r.mounted ? 'bg-[var(--hv-success)]' : 'bg-[var(--hv-shell-text-3)]')}></span>
                  <span class="flex-1 text-sm font-bold text-[var(--hv-shell-text-strong)] font-[family-name:var(--hv-font-mono)]">{r.device}</span>
                  <span class={cn('text-micro font-bold px-2 py-0.5 rounded-full', r.mounted ? 'bg-[var(--hv-success-bg)] text-[var(--hv-success)]' : 'bg-[var(--hv-shell-border-soft)] text-[var(--hv-shell-text-2)]')}>{r.mounted ? $t('storage.mounted') : $t('storage.not_mounted')}</span>
                </div>
                <div class="mt-2 text-xs text-[var(--hv-shell-text)] truncate">{r.model || r.name || $t('health.unknown')}</div>
                <div class="mt-1 flex gap-2 text-xs text-[var(--hv-shell-text-2)]">
                  <span>{capacityStr(r.size)}</span>
                  {#if r.filesystem}<span>{r.filesystem}</span>{/if}
                </div>
                {#if r.mount_point}<div class="mt-2 text-xs text-[var(--hv-shell-text-2)] font-[family-name:var(--hv-font-mono)]">{r.mount_point}</div>{/if}
              </div>
            {/each}
          </div>
        {/if}

      {:else if activeTab === 'encryption'}
        <div class="flex items-center gap-3 justify-between">
          <p class="m-0 text-xs text-[var(--hv-shell-text)]">{$t('encryption.desc')}</p>
          <Button variant="primary" onclick={openEncryptModal} disabled={encryptionBusy} data-testid="storage-btn-primary">
            <IconLock size={16} /> {$t('encryption.encrypt_device')}
          </Button>
        </div>
        {#if encryptedVolumes.length === 0}
          <EmptyState data-testid="storage-empty" title={$t('encryption.no_volumes')} description={$t('encryption.no_volumes_hint')}>
            {#snippet iconSnippet()}<IconShieldCheckered size={32} strokeWidth={1.8} />{/snippet}
          </EmptyState>
        {:else}
          <div class="grid gap-3 [grid-template-columns:repeat(auto-fill,minmax(220px,1fr))]">
            {#each encryptedVolumes as v (v.id)}
              <div data-testid="storage-enc-card" class="px-4 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)]">
                <div class="flex items-center gap-2.5">
                  <span class={cn('w-2.5 h-2.5 rounded-full flex-none', v.unlocked ? 'bg-[var(--hv-success)]' : 'bg-[var(--hv-shell-text-3)]')}></span>
                  <span class="flex-1 text-sm font-bold text-[var(--hv-shell-text-strong)]">{v.label}</span>
                  <span class={cn('text-micro font-bold px-2 py-0.5 rounded-full', v.unlocked ? 'bg-[var(--hv-success-bg)] text-[var(--hv-success)]' : 'bg-[var(--hv-shell-border-soft)] text-[var(--hv-shell-text-2)]')}>{v.unlocked ? $t('encryption.unlocked') : $t('encryption.locked')}</span>
                </div>
                <div class="mt-2 text-xs text-[var(--hv-shell-text)]">{v.device_path} &middot; {v.filesystem}</div>
                <div class="mt-1 text-xs text-[var(--hv-shell-text-2)]">{v.mount_point}</div>
                {#if v.unlocked}
                  <div class="flex gap-2.5 mt-3">
                    <Button variant="ghost" onclick={() => lockVolume(v)} disabled={encryptionBusy}><IconLock size={14} /> {$t('encryption.lock')}</Button>
                    <Button variant="ghost" onclick={() => openRotateModal(v)} disabled={encryptionBusy} data-testid="storage-enc-rotate-btn"><IconKey size={14} /> {$t('encryption.change_passphrase')}</Button>
                    <Button variant="danger" onclick={() => deleteVolume(v)} disabled={encryptionBusy}>{$t('common.delete')}</Button>
                  </div>
                {:else}
                  <div class="flex gap-2 mt-3">
                    <input type="password" class={cn(inpSel, 'flex-1')} placeholder={$t('encryption.passphrase')} aria-label={$t('encryption.passphrase')} bind:value={unlockPassphrase[v.id]} />
                    <Button variant="primary" onclick={() => unlockVolume(v)} disabled={encryptionBusy || !unlockPassphrase[v.id]}><IconLockOpen size={14} /> {$t('encryption.unlock')}</Button>
                  </div>
                  <div class="flex gap-2.5 mt-2">
                    <Button variant="ghost" onclick={() => openRotateModal(v)} disabled={encryptionBusy} data-testid="storage-enc-rotate-btn"><IconKey size={14} /> {$t('encryption.change_passphrase')}</Button>
                    <Button variant="danger" onclick={() => deleteVolume(v)} disabled={encryptionBusy}>{$t('common.delete')}</Button>
                  </div>
                {/if}
              </div>
            {/each}
          </div>
        {/if}

      {:else if activeTab === 'cache'}
        <div data-testid="storage-cache" class="flex flex-col gap-4 max-w-[720px]">
          {#if cacheError}
            <Alert variant="error">{cacheError}</Alert>
          {/if}

          <div data-testid="storage-cache-card" class="px-5 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)]">
            <div class="flex items-center gap-2 mb-3"><IconBolt size={18} class="text-[var(--hv-primary)]" /><h3 class="m-0 text-c-card-title font-semibold text-[var(--hv-shell-text-strong)]">{$t('cache.config_title')}</h3></div>
            <div class="flex flex-col gap-3">
              <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]">
                <span>{$t('cache.cache_pool_label')}</span>
                <select class={inpSel} bind:value={cacheSettings.cache_pool}>
                  <option value={null}>{$t('cache.cache_pool_none')}</option>
                  {#each cachePools as p}
                    <option value={p.name}>{p.name}{p.mount_point ? ` (${p.mount_point})` : ''}</option>
                  {/each}
                </select>
              </label>
              <Toggle bind:checked={cacheSettings.mover_enabled} label={$t('cache.mover_enabled')} />
              <div class="grid grid-cols-2 gap-3">
                <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>{$t('cache.mover_schedule_label')}</span><input class={inpSel} type="text" bind:value={cacheSettings.mover_cron} placeholder="0 3 * * *" /></label>
                <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>{$t('cache.min_free_label')}</span><input class={inpSel} type="number" min="1" max="95" bind:value={cacheSettings.min_free_percent} /></label>
                <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>{$t('cache.mover_age_label')}</span><input class={inpSel} type="number" min="0" max="3650" bind:value={cacheSettings.mover_age_days} /></label>
                <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>{$t('cache.mover_bwlimit_label')}</span><input class={inpSel} type="number" min="0" max="10000000" bind:value={cacheSettings.mover_bwlimit} /></label>
              </div>
              <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>{$t('cache.mover_excludes_label')}</span><input class={inpSel} type="text" bind:value={cacheSettings.mover_excludes} placeholder="*.partial, .fuse_hidden*" /></label>
            </div>
            <div class="mt-3">
              <Button variant="primary" onclick={saveCacheSettings} disabled={cacheBusy}>{$t('cache.save_config')}</Button>
            </div>
          </div>

          <!-- ZFS-native accelerators. Distinct from the cache *tier* above:
               these are vdevs attached to an existing pool, they hold no data
               of their own, and the server refuses a spinning disk. -->
          <div data-testid="storage-zfs-cache-card" class="px-5 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)]">
            <div class="flex items-center gap-2 mb-2"><IconBolt size={18} class="text-[var(--hv-primary)]" /><h3 class="m-0 text-c-card-title font-semibold text-[var(--hv-shell-text-strong)]">{$t('cache.zfs_title')}</h3></div>
            <p class="m-0 text-xs text-[var(--hv-shell-text)]">{$t('cache.zfs_hint')}</p>

            {#if zfsError}
              <div class="mt-3"><Alert variant="error">{zfsError}</Alert></div>
            {/if}
            {#if zfsNotice}
              <p role="status" data-testid="storage-zfs-cache-notice" class="m-0 mt-3 px-3 py-2 rounded-lg bg-[var(--hv-success-bg)] text-[var(--hv-success)] text-xs font-semibold">{zfsNotice}</p>
            {/if}

            {#if !zfsCacheAvailable}
              <p class="m-0 mt-3 text-xs text-[var(--hv-shell-text-2)]" data-testid="storage-zfs-cache-unavailable">{$t('cache.zfs_unavailable')}</p>
            {:else if zfsPools.length === 0}
              <p class="m-0 mt-3 text-xs text-[var(--hv-shell-text-2)]" data-testid="storage-zfs-cache-none">{$t('cache.zfs_no_pool')}</p>
            {:else}
              <div class="mt-3 flex flex-col gap-2" data-testid="storage-zfs-cache-pools">
                {#each zfsPools as entry (entry.pool)}
                  <div class="px-3 py-2.5 rounded-lg bg-[var(--hv-shell-border-soft)] border border-[var(--hv-shell-border)]" data-testid="storage-zfs-cache-pool">
                    <div class="flex items-center gap-2">
                      <span class="text-sm font-bold text-[var(--hv-shell-text-strong)]">{entry.pool}</span>
                      <span class="text-c-xs font-semibold text-[var(--hv-shell-text-2)]">{entry.state}</span>
                    </div>
                    {#if entry.devices.length === 0}
                      <span class="block mt-1 text-c-xs text-[var(--hv-shell-text-2)]">{$t('cache.zfs_no_devices')}</span>
                    {:else}
                      <ul class="m-0 mt-1.5 p-0 list-none flex flex-col gap-1">
                        {#each entry.devices as device (device.device)}
                          <li class="flex items-center gap-2 text-c-xs">
                            <span class="px-1.5 py-0.5 rounded bg-[var(--hv-primary-light)] text-[var(--hv-primary-700)] font-bold uppercase">{device.kind === 'slog' ? $t('cache.zfs_kind_slog_short') : $t('cache.zfs_kind_l2arc_short')}</span>
                            <span class="font-[family-name:var(--hv-font-mono)] text-[var(--hv-shell-text-strong)] truncate">{device.device}</span>
                            <span class={cn('font-semibold', device.state === 'ONLINE' ? 'text-[var(--hv-success)]' : 'text-[var(--hv-error)]')}>{device.state}</span>
                            {#if device.read_errors + device.write_errors + device.checksum_errors > 0}
                              <span class="text-[var(--hv-warning)]">{$t('cache.zfs_errors', { count: String(device.read_errors + device.write_errors + device.checksum_errors) })}</span>
                            {/if}
                            <button
                              type="button"
                              class="hv-ic is-danger ml-auto"
                              onclick={() => detachZfsCache(entry.pool, device.device)}
                              disabled={zfsBusy}
                              aria-label={$t('cache.zfs_detach_named', { device: device.device })}
                              data-testid="storage-zfs-cache-detach"
                            ><IconTrash size={13} /></button>
                          </li>
                        {/each}
                      </ul>
                    {/if}
                  </div>
                {/each}
              </div>

              <div class="mt-3 flex flex-wrap items-end gap-2">
                <label class="flex flex-col gap-1 flex-1 min-w-[150px] text-c-label text-[var(--hv-shell-text-2)]">
                  <span>{$t('cache.zfs_pool')}</span>
                  <select class={inpSel} bind:value={zfsForm.pool} data-testid="storage-zfs-cache-pool-select">
                    {#each zfsPools as entry (entry.pool)}<option value={entry.pool}>{entry.pool}</option>{/each}
                  </select>
                </label>
                <label class="flex flex-col gap-1 w-[190px] text-c-label text-[var(--hv-shell-text-2)]">
                  <span>{$t('cache.zfs_kind')}</span>
                  <select class={inpSel} bind:value={zfsForm.kind} data-testid="storage-zfs-cache-kind">
                    <option value="l2arc">{$t('cache.zfs_kind_l2arc')}</option>
                    <option value="slog">{$t('cache.zfs_kind_slog')}</option>
                  </select>
                </label>
                <label class="flex flex-col gap-1 flex-1 min-w-[180px] text-c-label text-[var(--hv-shell-text-2)]">
                  <span>{$t('cache.zfs_device')}</span>
                  <select class={inpSel} bind:value={zfsForm.device} data-testid="storage-zfs-cache-device">
                    <option value="">{$t('cache.zfs_pick_device')}</option>
                    {#each zfsCandidates as candidate (candidate.name)}
                      <option value={candidate.name} disabled={candidate.rotational}>
                        {candidate.name} · {capacityStr(candidate.size)}{candidate.rotational ? ` · ${$t('cache.zfs_spinning')}` : ''}
                      </option>
                    {/each}
                  </select>
                </label>
                <Button
                  variant="primary"
                  onclick={attachZfsCache}
                  disabled={zfsBusy || !zfsForm.pool || !zfsForm.device || !!zfsDeviceRefusal()}
                  data-testid="storage-zfs-cache-attach"
                >{$t('cache.zfs_attach')}</Button>
              </div>
              {#if zfsForm.device && zfsDeviceRefusal()}
                <p class="m-0 mt-1.5 text-c-xs text-[var(--hv-error)]" role="alert">{$t('cache.zfs_need_flash')}</p>
              {/if}
            {/if}
          </div>

          <div data-testid="storage-cache-card" class="px-5 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)]">
            <div class="flex items-center gap-2 mb-2"><IconPlayerPlay size={18} class="text-[var(--hv-primary)]" /><h3 class="m-0 text-c-card-title font-semibold text-[var(--hv-shell-text-strong)]">{$t('cache.mover_title')}</h3></div>
            <p class="m-0 text-xs text-[var(--hv-shell-text)]">{$t('cache.mover_hint')}</p>
            <div class="mt-3">
              <Button variant="primary" onclick={runMover} disabled={cacheBusy || moverRunning}><IconPlayerPlay size={14} /> {$t('cache.run_mover')}</Button>
            </div>
            {#if moverRunning || moverProgress >= 100}
              <div class="mt-3">
                <div class={usageTrack}><div class="h-full rounded-full bg-[var(--hv-primary)]" style="width: {moverProgress}%;"></div></div>
                <span class="mt-1.5 block text-xs text-[var(--hv-shell-text-2)]"><strong class="text-[var(--hv-shell-text-strong)]">{moverProgress}%</strong> · {moverProgressMsg}</span>
              </div>
            {/if}
            {#if cacheRuns.length > 0}
              <div data-testid="storage-cache-runs" class="flex flex-col gap-2 mt-3">
                {#each cacheRuns.slice(0, 10) as run}
                  <div class="px-3 py-2 rounded-lg bg-[var(--hv-shell-border-soft)] border border-[var(--hv-shell-border)] text-xs">
                    <div class="flex items-center gap-2.5">
                      <span class={cn('px-2 py-0.5 rounded-full font-bold uppercase', run.status === 'completed' ? 'bg-[var(--hv-success-bg)] text-[var(--hv-success)]' : run.status === 'partial' ? 'bg-[var(--hv-warning-bg)] text-[var(--hv-warning)]' : run.status === 'failed' ? 'bg-[var(--hv-error-bg)] text-[var(--hv-error)]' : 'bg-[var(--hv-primary-light)] text-[var(--hv-primary-700)]')}>{$t(`cache.run_status_${run.status}`)}</span>
                      <span class="text-[var(--hv-shell-text-2)]">{new Date(run.started_at).toLocaleString()}</span>
                      <span class="ml-auto text-[var(--hv-shell-text-2)]">{run.files_moved} {$t('cache.files')} · {capacityStr(run.bytes_moved)}</span>
                    </div>
                    {#if run.shares.length > 0}
                      <ul class="m-0 mt-2 p-0 list-none flex flex-col gap-1" aria-label={$t('cache.run_shares')}>
                        {#each run.shares as share (share.share_name)}
                          <li class="flex items-start gap-2">
                            <span class={cn('mt-0.5 w-1.5 h-1.5 flex-none rounded-full', share.status === 'moved' ? 'bg-[var(--hv-success)]' : share.status === 'failed' ? 'bg-[var(--hv-error)]' : 'bg-[var(--hv-shell-text-2)]')} aria-hidden="true"></span>
                            <span class="font-semibold text-[var(--hv-shell-text-strong)]">{share.share_name}</span>
                            <span class="text-[var(--hv-shell-text-2)]">{$t(`cache.share_status_${share.status}`)}</span>
                            {#if share.message}
                              <span class="text-[var(--hv-error)]">{share.message}</span>
                            {/if}
                          </li>
                        {/each}
                      </ul>
                    {/if}
                  </div>
                {/each}
              </div>
            {/if}
          </div>

          <div data-testid="storage-cache-card" class="px-5 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)]">
            <div class="flex items-center gap-2 mb-3">
              <IconDatabase size={18} class="text-[var(--hv-primary)]" /><h3 class="m-0 flex-1 text-c-card-title font-semibold text-[var(--hv-shell-text-strong)]">{$t('cache.shares_title')}</h3>
              <Button variant="primary" onclick={openCacheShareModal}><IconPlus size={14} /> {$t('cache.add_share')}</Button>
            </div>
            {#if cacheShares.length === 0}
              <EmptyState data-testid="storage-empty" title={$t('cache.no_shares')} description={$t('cache.no_shares_hint')}>
                {#snippet iconSnippet()}<IconBolt size={32} strokeWidth={1.8} />{/snippet}
              </EmptyState>
            {:else}
              <div class="flex flex-col gap-2">
                {#each cacheShares as share (share.id)}
                  <div class="flex items-center gap-3 px-3 py-2.5 rounded-xl bg-[var(--hv-shell-border-soft)] border border-[var(--hv-shell-border)]">
                    <div class="flex-1 min-w-0">
                      <div class="text-sm font-semibold text-[var(--hv-shell-text-strong)]">{share.name}</div>
                      <div class="text-xs text-[var(--hv-shell-text-2)]">→ {share.target_pool}</div>
                    </div>
                    <select
                      class={cn(inpSel, 'w-auto flex-none')}
                      value={share.cache_mode}
                      onchange={(e) => updateShareMode(share, e.currentTarget.value)}
                      disabled={cacheBusy}
                      aria-label={$t('cache.mode')}
                    >
                      {#each CACHE_MODES as m}
                        <option value={m}>{$t(`cache.mode_${m}`)}</option>
                      {/each}
                    </select>
                    <button class="grid place-items-center w-11 h-11 flex-none rounded-lg border border-[var(--hv-shell-border-strong)] bg-[var(--hv-shell-border-soft)] text-[var(--hv-shell-text-strong)] cursor-pointer hover:bg-[var(--hv-error-bg)] hover:text-[var(--hv-error)]" onclick={() => deleteCacheShare(share)} disabled={cacheBusy} aria-label={$t('common.delete')}>
                      <IconTrash size={16} />
                    </button>
                  </div>
                {/each}
              </div>
            {/if}
          </div>
        </div>
      {:else if activeTab === 'snapshots'}
        <div data-testid="storage-snapshots" class="flex flex-col gap-4 max-w-[900px]">
          <div class="flex items-center justify-between gap-3">
            <p class="m-0 text-c-label text-[var(--hv-shell-text)]">{$t('storage.snapshots.heading')}</p>
            <Button variant="primary" data-testid="snapshots-new-btn" onclick={openSnapCreate}>
              <IconPlus size={16} strokeWidth={1.8} /> {$t('storage.snapshots.new')}
            </Button>
          </div>

          {#if snapActionError}
            <div data-testid="snapshots-action-error">
              <Alert variant="error">{snapActionError}</Alert>
            </div>
          {/if}

          {#if !snapSchedulesLoaded}
            <EmptyState title={$t('storage.analyzing_devices')} />
          {:else if snapshotSchedules.length === 0}
            <EmptyState data-testid="snapshots-empty" title={$t('storage.snapshots.empty_title')} description={$t('storage.snapshots.empty_desc')} />
          {:else}
            <div class="flex flex-col gap-3">
              {#each snapshotSchedules as row (row.id)}
                <div data-testid="snapshots-schedule" class="px-5 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)]">
                  <div class="flex items-start justify-between gap-3">
                    <div class="flex flex-col gap-1">
                      <span class="text-c-card-title font-semibold text-[var(--hv-shell-text-strong)]">{row.pool}{#if row.share}<span class="ml-2 text-caption font-bold uppercase text-[var(--hv-primary)]">{$t('storage.snapshots.share_target', { share: row.share })}</span>{/if}</span>
                      <span class="text-xs text-[var(--hv-shell-text-2)]"><code>{row.cron}</code> · {$t('storage.snapshots.prefix')}: {row.prefix}{row.recursive ? ' · ' + $t('storage.snapshots.recursive') : ''}</span>
                      <span class="text-xs text-[var(--hv-shell-text-2)]">
                        {$t('storage.snapshots.gfs_help', { h: String(row.gfs_hourly), d: String(row.gfs_daily), w: String(row.gfs_weekly), m: String(row.gfs_monthly), y: String(row.gfs_yearly) })}
                      </span>
                      {#if row.last_status === 'failed'}
                        <span class="text-xs text-[var(--hv-danger)]" data-testid="snapshots-schedule-error">{localizeServerMessage(row.last_error)}</span>
                      {/if}
                    </div>
                    <div class="flex items-center gap-1">
                      <button type="button" class="grid place-items-center w-9 h-9 flex-none rounded-lg border-none bg-transparent text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)] hover:text-[var(--hv-shell-text-strong)] hv-ic" data-testid="snapshots-run-{row.id}" aria-label={$t('storage.snapshots.run_now')} disabled={snapBusyId === row.id} onclick={() => runSnapNow(row)}>
                        <IconPlayerPlay size={18} strokeWidth={1.8} />
                      </button>
                      <button type="button" class="grid place-items-center w-9 h-9 flex-none rounded-lg border-none bg-transparent text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)] hover:text-[var(--hv-shell-text-strong)] hv-ic" data-testid="snapshots-view-{row.id}" aria-label={$t('storage.snapshots.snapshots_title')} onclick={() => viewScheduleSnapshots(row)}>
                        <IconCamera size={18} strokeWidth={1.8} />
                      </button>
                      <button type="button" class="grid place-items-center w-9 h-9 flex-none rounded-lg border-none bg-transparent text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)] hover:text-[var(--hv-shell-text-strong)] hv-ic" data-testid="snapshots-edit-{row.id}" aria-label={$t('tasks.edit', { name: row.pool })} onclick={() => openSnapEdit(row)}>
                        <IconTool size={18} strokeWidth={1.8} />
                      </button>
                      <button type="button" class="grid place-items-center w-9 h-9 flex-none rounded-lg border-none bg-transparent text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)] hover:text-[var(--hv-shell-text-strong)] hv-ic" data-testid="snapshots-delete-{row.id}" aria-label={$t('tasks.delete', { name: row.pool })} onclick={() => askSnapDelete(row)}>
                        <IconTrash size={18} strokeWidth={1.8} />
                      </button>
                    </div>
                  </div>
                  <div class="flex items-center gap-3 mt-2 text-xs text-[var(--hv-shell-text-2)]">
                    <span class="inline-flex items-center gap-1"><IconClock size={14} /> {snapStatusLabel(row.last_status)} {row.last_run_at ? new Date(row.last_run_at).toLocaleString() : ''}</span>
                    {#if row.next_run_at}<span>→ {new Date(row.next_run_at).toLocaleString()}</span>{/if}
                    <span class={row.enabled ? 'text-[var(--hv-success)]' : 'text-[var(--hv-shell-text-2)]'}>{row.enabled ? $t('storage.snapshots.enabled') : $t('tasks.enabled_off')}</span>
                  </div>
                </div>
              {/each}
            </div>
          {/if}

          {#if snapViewPool}
            <div data-testid="snapshots-pool-list" class="px-5 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)]">
              <div class="flex items-center justify-between gap-2 mb-2">
                <h3 class="m-0 text-c-card-title font-semibold text-[var(--hv-shell-text-strong)]">{$t('storage.snapshots.snapshots_title')} — {snapViewPool}</h3>
                <button type="button" class="grid place-items-center w-9 h-9 flex-none rounded-lg border-none bg-transparent text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)] hover:text-[var(--hv-shell-text-strong)] hv-ic" aria-label={$t('common.cancel')} onclick={() => { snapViewPool = ''; snapViewShare = null; snapViewRows = []; }}>✕</button>
              </div>
              {#if snapViewLoading}
                <p class="m-0 text-xs text-[var(--hv-shell-text-2)]">{$t('storage.analyzing_devices')}</p>
              {:else if snapViewRows.length === 0}
                <p class="m-0 text-xs text-[var(--hv-shell-text-2)]">{$t('storage.snapshots.snapshots_empty')}</p>
              {:else}
                <ul class="m-0 p-0 list-none flex flex-col gap-1 max-h-64 overflow-auto">
                  {#each snapViewRows as snap (snap.name)}
                    <li class="flex items-center justify-between gap-2 text-xs">
                      <span class="font-mono truncate">{snap.name}</span>
                      <span class="flex items-center gap-2">
                        {#if snap.auto}<span class="text-[var(--hv-primary)] text-t-caption uppercase">{$t('storage.snapshots.snapshots_auto')}</span>{/if}
                        {#if $isAdmin && snapViewShare}
                          <button
                            type="button"
                            class="grid place-items-center w-7 h-7 flex-none rounded-md border-none bg-transparent text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)] hover:text-[var(--hv-shell-text-strong)] hv-ic"
                            data-testid="snapshots-restore-{snap.name}"
                            title={snap.browse_path ?? ''}
                            aria-label={$t('storage.snapshots.restore_open', { snapshot: snap.name })}
                            onclick={() => openRestore(snap)}
                          >
                            <IconArrowBackUp size={15} strokeWidth={1.8} />
                          </button>
                        {/if}
                        {#if $isAdmin && !snapViewShare}
                          <button
                            type="button"
                            class="grid place-items-center w-7 h-7 flex-none rounded-md border-none bg-transparent text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)] hover:text-[var(--hv-shell-text-strong)] hv-ic"
                            data-testid="snapshots-lock-{snap.name}"
                            aria-label={$t('storage.snapshots.locks_lock_snapshot', { snapshot: snap.name })}
                            onclick={() => openLock(snapViewPool, snap.name)}
                          >
                            <IconLock size={15} strokeWidth={1.8} />
                          </button>
                        {/if}
                        {#if $isAdmin && isBtrfsPoolView()}
                          <button
                            type="button"
                            class="grid place-items-center w-7 h-7 flex-none rounded-md border-none bg-transparent text-[var(--hv-shell-text-2)] cursor-pointer hover:bg-[var(--hv-subtle-hover)] hover:text-[var(--hv-shell-text-strong)] hv-ic"
                            data-testid="snapshots-btrfs-rollback-{snap.name}"
                            disabled={btrfsBusy === snap.name}
                            aria-label={$t('storage.snapshots.btrfs_rollback', { snapshot: snap.name })}
                            onclick={() => rollbackBtrfsSnapshot(snap)}
                          >
                            <IconArrowBackUp size={15} strokeWidth={1.8} />
                          </button>
                        {/if}
                      </span>
                    </li>
                  {/each}
                </ul>
              {/if}
            </div>
          {/if}

          <!-- Quiescence hooks (P2-13): a configured database/VM pre/post
               command turns a crash-consistent snapshot into an
               application-consistent one; a failing hook only downgrades. -->
          <div data-testid="snapshots-quiescence" class="px-5 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)] flex flex-col gap-3">
            <div>
              <h3 class="m-0 text-c-card-title font-semibold text-[var(--hv-shell-text-strong)]">{$t('storage.quiescence.title')}</h3>
              <p class="m-0 mt-1 text-xs text-[var(--hv-shell-text-2)] leading-relaxed">{$t('storage.quiescence.desc')}</p>
            </div>
            {#if hookError}
              <Alert variant="error">{hookError}</Alert>
            {/if}
            <div class="flex flex-wrap items-end gap-2">
              <label class="flex flex-col gap-1 text-xs text-[var(--hv-shell-text-2)]">
                {$t('storage.quiescence.name')}
                <input class="px-3 py-2 rounded-lg border border-[var(--hv-shell-border)] bg-[var(--hv-shell-bg)] text-c-base text-[var(--hv-shell-text-strong)]" bind:value={hookName} placeholder="postgres" data-testid="quiescence-hook-name" />
              </label>
              <label class="flex flex-col gap-1 text-xs text-[var(--hv-shell-text-2)] min-w-[220px]">
                {$t('storage.quiescence.pre')}
                <input class="px-3 py-2 rounded-lg border border-[var(--hv-shell-border)] bg-[var(--hv-shell-bg)] text-c-base text-[var(--hv-shell-text-strong)]" bind:value={hookPre} placeholder="/usr/bin/pg_start_backup" data-testid="quiescence-hook-pre" />
              </label>
              <label class="flex flex-col gap-1 text-xs text-[var(--hv-shell-text-2)] min-w-[220px]">
                {$t('storage.quiescence.post')}
                <input class="px-3 py-2 rounded-lg border border-[var(--hv-shell-border)] bg-[var(--hv-shell-bg)] text-c-base text-[var(--hv-shell-text-strong)]" bind:value={hookPost} placeholder="/usr/bin/pg_stop_backup" data-testid="quiescence-hook-post" />
              </label>
              <Button variant="primary" onclick={createQuiescenceHook} disabled={hookBusy} data-testid="quiescence-hook-add">
                {$t('storage.quiescence.add')}
              </Button>
            </div>
            {#if quiescenceHooks.length === 0}
              <p class="m-0 text-xs text-[var(--hv-shell-text-2)]">{$t('storage.quiescence.empty')}</p>
            {:else}
              <ul class="m-0 p-0 list-none flex flex-col gap-2">
                {#each quiescenceHooks as hook (hook.id)}
                  <li class="flex items-center justify-between gap-2 flex-wrap text-c-base" data-testid="quiescence-hook">
                    <span class="min-w-0">
                      <strong class="text-[var(--hv-shell-text-strong)]">{hook.name}</strong>
                      <span class="ml-2 text-xs text-[var(--hv-shell-text-2)] font-mono truncate">{hook.pre.join(' ')}</span>
                      {#if !hook.enabled}<span class="ml-2 text-xs text-[var(--hv-warning)]">{$t('storage.quiescence.disabled')}</span>{/if}
                    </span>
                    <span class="flex items-center gap-1">
                      <Button variant="ghost" size="sm" onclick={() => toggleQuiescenceHook(hook)} data-testid="quiescence-hook-toggle">
                        {hook.enabled ? $t('storage.quiescence.disable') : $t('storage.quiescence.enable')}
                      </Button>
                      <Button variant="ghost" size="sm" onclick={() => deleteQuiescenceHook(hook)} data-testid="quiescence-hook-delete">
                        <IconTrash size={15} strokeWidth={1.8} /> {$t('storage.quiescence.delete')}
                      </Button>
                    </span>
                  </li>
                {/each}
              </ul>
            {/if}
          </div>

          <!-- Immutable snapshots (P2.5): the locks are enforced by the
               filesystem, not by this screen, so a lock is never a promise
               the appliance cannot keep. -->
          <div data-testid="snapshots-locks" class="px-5 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)] flex flex-col gap-3">
            <div>
              <h3 class="m-0 text-c-card-title font-semibold text-[var(--hv-shell-text-strong)]">{$t('storage.snapshots.locks_title')}</h3>
              <p class="m-0 mt-1 text-xs text-[var(--hv-shell-text-2)] leading-relaxed">{$t('storage.snapshots.locks_desc')}</p>
            </div>
            {#if snapLocksError}
              <div data-testid="snapshots-locks-error">
                <Alert variant="error">{snapLocksError}</Alert>
              </div>
            {/if}
            {#if !snapshotLocksLoaded}
              <p class="m-0 text-xs text-[var(--hv-shell-text-2)]">{$t('storage.analyzing_devices')}</p>
            {:else if snapshotLocks.length === 0}
              <p class="m-0 text-xs text-[var(--hv-shell-text-2)]" data-testid="snapshots-locks-empty">{$t('storage.snapshots.locks_empty')}</p>
            {:else}
              <ul class="m-0 p-0 list-none flex flex-col gap-2">
                {#each snapshotLocks as lock (lock.id)}
                  <li data-testid="snapshots-lock-{lock.id}" class="flex items-start justify-between gap-3 flex-wrap p-3 rounded-xl bg-[var(--hv-shell-border-soft)] border border-[var(--hv-shell-border)]">
                    <div class="flex flex-col gap-1 min-w-0">
                      <code class="font-mono text-xs text-[var(--hv-shell-text-strong)] break-all">{lock.snapshot}</code>
                      <span class="text-xs text-[var(--hv-shell-text-2)]">
                        {lock.expired
                          ? $t('storage.snapshots.locks_lapsed', { until: new Date(lock.locked_until).toLocaleString() })
                          : $t('storage.snapshots.locks_until', { until: new Date(lock.locked_until).toLocaleString() })}
                      </span>
                      {#if lock.reason}
                        <span class="text-xs text-[var(--hv-shell-text-2)]">{lock.reason}</span>
                      {/if}
                      <span class="text-xs text-[var(--hv-shell-text-3)]">{$t('storage.snapshots.locks_by', { user: lock.created_by })}</span>
                    </div>
                    {#if $isAdmin}
                      <Button variant="ghost" data-testid="snapshots-lock-release-{lock.id}" disabled={lockBusyId === lock.id} onclick={() => releaseLock(lock)}>
                        <IconLockOpen size={16} strokeWidth={1.8} /> {$t('storage.snapshots.locks_release')}
                      </Button>
                    {/if}
                  </li>
                {/each}
              </ul>
            {/if}
          </div>
        </div>
      {:else if activeTab === 'compression'}
        <div data-testid="storage-btrfs-policies" class="flex flex-col gap-4 max-w-[900px]">
          <div>
            <p class="m-0 text-c-label text-[var(--hv-shell-text)]">{$t('storage.btrfs.heading')}</p>
            <p class="m-0 mt-1 text-xs text-[var(--hv-shell-text-2)]">{$t('storage.btrfs.desc')}</p>
          </div>

          {#if btrfsPolicyError}
            <Alert variant="error">{btrfsPolicyError}</Alert>
          {/if}

          <div class="px-5 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)] flex flex-wrap items-end gap-3">
            <label class="flex flex-col gap-1 text-xs text-[var(--hv-shell-text-2)]">
              {$t('storage.btrfs.path')}
              <input
                class="px-3 py-2 rounded-lg border border-[var(--hv-shell-border)] bg-[var(--hv-shell-bg)] text-c-base text-[var(--hv-shell-text-strong)] min-w-[260px]"
                bind:value={btrfsPolicyPath}
                placeholder="/mnt/pools/photos"
                data-testid="btrfs-policy-path"
              />
            </label>
            <label class="flex flex-col gap-1 text-xs text-[var(--hv-shell-text-2)]">
              {$t('storage.btrfs.level')}
              <select
                class="px-3 py-2 rounded-lg border border-[var(--hv-shell-border)] bg-[var(--hv-shell-bg)] text-c-base text-[var(--hv-shell-text-strong)]"
                bind:value={btrfsPolicyLevel}
                data-testid="btrfs-policy-level"
              >
                {#each ['zstd:1','zstd:2','zstd:3','zstd:4','zstd:5','zstd:6','zstd:7','zstd:8','zstd:9','zstd:10','zstd:11','zstd:12','zstd:13','zstd:14','zstd:15','none'] as lvl (lvl)}
                  <option value={lvl}>{lvl}</option>
                {/each}
              </select>
            </label>
            <label class="flex items-center gap-2 pb-2 text-xs text-[var(--hv-shell-text-2)]">
              <input type="checkbox" class="w-4 h-4 accent-[var(--hv-primary)]" bind:checked={btrfsPolicyDefrag} />
              {$t('storage.btrfs.defrag')}
            </label>
            <Button variant="primary" onclick={saveBtrfsPolicyForm} disabled={btrfsPolicyBusy} data-testid="btrfs-policy-save">
              {$t('storage.btrfs.save')}
            </Button>
          </div>

          {#if btrfsPolicies.length === 0}
            <EmptyState data-testid="btrfs-policy-empty" title={$t('storage.btrfs.empty')} description={$t('storage.btrfs.empty_desc')} />
          {:else}
            <div class="flex flex-col gap-3">
              {#each btrfsPolicies as policy (policy.path)}
                <div data-testid="btrfs-policy" class="px-5 py-4 rounded-2xl bg-card border border-border shadow-[var(--hv-shell-shadow-card)]">
                  <div class="flex items-start justify-between gap-3 flex-wrap">
                    <div class="flex flex-col gap-1 min-w-0">
                      <span class="font-mono text-c-card-title font-semibold text-[var(--hv-shell-text-strong)] truncate">{policy.path}</span>
                      <span class="text-xs text-[var(--hv-shell-text-2)]">
                        <strong>{policy.level}</strong> ·
                        {policy.defrag ? $t('storage.btrfs.defrag') : $t('storage.btrfs.defrag_off')} ·
                        {$t('storage.btrfs.last_applied')}: {policy.last_applied_at ? new Date(policy.last_applied_at).toLocaleString() : '—'}
                      </span>
                    </div>
                    <div class="flex items-center gap-1">
                      <Button variant="secondary" size="sm" onclick={() => applyBtrfsPolicy(policy.path)} disabled={btrfsPolicyBusy} data-testid="btrfs-policy-apply">
                        <IconPlayerPlay size={15} strokeWidth={1.8} /> {$t('storage.btrfs.apply')}
                      </Button>
                      <Button variant="ghost" size="sm" onclick={() => removeBtrfsPolicy(policy.path)} data-testid="btrfs-policy-delete">
                        <IconTrash size={15} strokeWidth={1.8} /> {$t('storage.btrfs.delete')}
                      </Button>
                    </div>
                  </div>
                </div>
              {/each}
            </div>
          {/if}
        </div>
      {/if}
    </div>
  {/if}

  {#snippet footer()}
    {#if !loading}
      <span data-testid="storage-footer" class="flex items-center gap-2 min-w-0 flex-wrap">
        <span>{totalDisks} {totalDisks > 1 ? $t('storage.unit_disks') : $t('storage.unit_disk')}</span>
        <span class="text-[var(--hv-shell-text-3)]">&middot;</span>
        <span>{virtualDisks.length} {$t('storage.tab_virtual_disks')}</span>
        <span class="text-[var(--hv-shell-text-3)]">&middot;</span>
        <span>{partitions.length} {$t('storage.tab_partitions')}</span>
        <span class="text-[var(--hv-shell-text-3)]">&middot;</span>
        <span>{removable.length} {$t('storage.tab_removable')}</span>
      </span>
    {/if}
  {/snippet}
  <ConfirmDialog
    {dlg}
    onconfirm={() => dlg.settle(true)}
    oncancel={() => dlg.settle(false)}
  />
</PageLayout>

<!-- SNAPSHOT SCHEDULE MODAL -->
<Modal open={snapScheduleModal} title={snapForm.id ? $t('storage.snapshots.edit_title') : $t('storage.snapshots.new_title')} size="md" onclose={() => (snapScheduleModal = false)}>
  <div class="flex flex-col gap-4 p-1">
    {#if snapFormError}
      <p data-testid="snapshots-form-error" role="alert" class="m-0 text-c-label text-[var(--hv-danger)]">{snapFormError}</p>
    {/if}
    <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]">
      <span>{$t('storage.snapshots.target')}</span>
      <select class={inpSel} bind:value={snapForm.share_target} data-testid="snapshots-target">
        <option value="">{$t('storage.snapshots.target_pool')}</option>
        {#each shareOptions as share (share.share_type.toLowerCase() + '/' + share.name)}
          <option value="{share.share_type.toLowerCase()}/{share.name}">
            {$t('storage.snapshots.target_share', { share: share.name, type: share.share_type.toUpperCase(), path: share.path })}
          </option>
        {/each}
      </select>
      <span class="text-xs text-[var(--hv-shell-text-3)]">{$t('storage.snapshots.target_hint')}</span>
    </label>
    <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]">
      <span>{$t('storage.snapshots.col_pool')}</span>
      <input class={inpSel} type="text" bind:value={snapForm.pool} placeholder="tank/data" />
    </label>
    <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]">
      <span>{$t('storage.snapshots.col_cron')}</span>
      <input class={inpSel} type="text" bind:value={snapForm.cron} placeholder="0 3 * * *" />
    </label>
    <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]">
      <span>{$t('storage.snapshots.prefix')}</span>
      <input class={inpSel} type="text" bind:value={snapForm.prefix} placeholder="hv-auto" />
    </label>
    <Toggle bind:checked={snapForm.recursive} label={$t('storage.snapshots.recursive')} />
    <div class="grid grid-cols-2 gap-3" data-testid="snapshots-gfs-fields">
      <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>H</span><input class={inpSel} type="number" min="0" max="1024" bind:value={snapForm.gfs_hourly} /></label>
      <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>D</span><input class={inpSel} type="number" min="0" max="1024" bind:value={snapForm.gfs_daily} /></label>
      <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>W</span><input class={inpSel} type="number" min="0" max="1024" bind:value={snapForm.gfs_weekly} /></label>
      <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>M</span><input class={inpSel} type="number" min="0" max="1024" bind:value={snapForm.gfs_monthly} /></label>
      <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>Y</span><input class={inpSel} type="number" min="0" max="1024" bind:value={snapForm.gfs_yearly} /></label>
    </div>
    <p class="m-0 text-xs text-[var(--hv-shell-text-2)]">{$t('storage.snapshots.gfs_help', { h: String(snapForm.gfs_hourly), d: String(snapForm.gfs_daily), w: String(snapForm.gfs_weekly), m: String(snapForm.gfs_monthly), y: String(snapForm.gfs_yearly) })}</p>
    <Toggle bind:checked={snapForm.enabled} label={$t('storage.snapshots.enabled')} />
  </div>
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => (snapScheduleModal = false)}>{$t('common.cancel')}</Button>
      <Button variant="primary" data-testid="snapshots-save-btn" onclick={saveSnapSchedule} disabled={snapBusyId === 'form'}>{$t('common.save')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- PER-SHARE SNAPSHOT RESTORE (P1-12) -->
<Modal open={!!restoreTarget} title={$t('storage.snapshots.restore_title')} size="md" onclose={() => (restoreTarget = null)}>
  {#if restoreTarget}
    <div class="flex flex-col gap-4 p-1" data-testid="snapshots-restore-modal">
      {#if restoreError}
        <div role="alert" data-testid="snapshots-restore-error"><Alert variant="error">{restoreError}</Alert></div>
      {/if}
      <p class="m-0 text-c-label text-[var(--hv-shell-text)] leading-relaxed">
        {$t('storage.snapshots.restore_hint', { snapshot: restoreTarget.name })}
      </p>
      <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]">
        <span>{$t('storage.snapshots.restore_path')}</span>
        <input
          class={inpSel}
          type="text"
          bind:value={restorePath}
          placeholder="photos/2024/image.jpg"
          data-testid="snapshots-restore-path"
        />
        <span class="text-xs text-[var(--hv-shell-text-3)]">{$t('storage.snapshots.restore_path_hint')}</span>
      </label>
      <label class="flex min-h-11 items-center gap-2 text-c-label text-[var(--hv-shell-text-strong)] cursor-pointer">
        <input type="checkbox" class="w-5 h-5 accent-[var(--hv-primary)]" bind:checked={restoreConfirm} data-testid="snapshots-restore-confirm" />
        <span>{$t('storage.snapshots.restore_confirm')}</span>
      </label>
    </div>
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => (restoreTarget = null)}>{$t('common.cancel')}</Button>
      <Button
        variant="primary"
        data-testid="snapshots-restore-submit"
        disabled={restoreBusy || !restorePath.trim() || !restoreConfirm}
        onclick={confirmRestore}
      >{$t('storage.snapshots.restore_submit')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- SNAPSHOT LOCK MODAL (P2.5) -->
<Modal open={lockModal} title={$t('storage.snapshots.locks_new_title')} size="md" onclose={() => (lockModal = false)}>
  {#snippet icon()}
    <IconLock size={20} strokeWidth={1.8} />
  {/snippet}
  <div class="flex flex-col gap-4 p-1">
    {#if lockError}
      <div data-testid="snapshots-lock-error" role="alert">
        <Alert variant="error">{lockError}</Alert>
      </div>
    {/if}
    <p class="m-0 text-c-label text-[var(--hv-shell-text)] leading-relaxed">{$t('storage.snapshots.locks_new_desc')}</p>
    <div class="flex flex-col gap-1.5">
      <span class="text-c-label font-semibold text-[var(--hv-shell-text-strong)]">{$t('storage.snapshots.locks_snapshot')}</span>
      <code class="text-xs font-mono text-[var(--hv-shell-text)] break-all" data-testid="snapshots-lock-snapshot">{lockForm.snapshot}</code>
    </div>
    <label class="flex flex-col gap-1.5">
      <span class="text-c-label font-semibold text-[var(--hv-shell-text-strong)]">{$t('storage.snapshots.locks_days')}</span>
      <input
        class={inpSel}
        type="number"
        min="1"
        max="3650"
        bind:value={lockForm.days}
        data-testid="snapshots-lock-days"
      />
      <span class="text-xs text-[var(--hv-shell-text-2)]">{$t('storage.snapshots.locks_days_hint')}</span>
    </label>
    <label class="flex flex-col gap-1.5">
      <span class="text-c-label font-semibold text-[var(--hv-shell-text-strong)]">{$t('storage.snapshots.locks_reason')}</span>
      <input
        class={inpSel}
        type="text"
        maxlength="200"
        bind:value={lockForm.reason}
        placeholder={$t('storage.snapshots.locks_reason_placeholder')}
        data-testid="snapshots-lock-reason"
      />
    </label>
  </div>
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => (lockModal = false)}>{$t('common.cancel')}</Button>
      <Button variant="primary" data-testid="snapshots-lock-save" onclick={saveLock} disabled={lockBusy}>{$t('storage.snapshots.locks_save')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- CACHE SHARE MODAL -->
<Modal open={showCacheShareModal} title={$t('cache.add_share')} size="md" onclose={() => showCacheShareModal = false}>
  <div class="flex flex-col gap-3">
    <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>{$t('cache.share_name')}</span><input class={inpSel} type="text" bind:value={newShareName} placeholder="photos" /></label>
    <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>{$t('cache.mode')}</span><select class={inpSel} bind:value={newShareMode}>{#each CACHE_MODES as m}<option value={m}>{$t(`cache.mode_${m}`)}</option>{/each}</select></label>
    <label class="flex flex-col gap-1.5 text-c-label text-[var(--hv-shell-text-2)]"><span>{$t('cache.target_pool')}</span><select class={inpSel} bind:value={newShareTarget}>{#each cachePools as p}{#if p.name !== cacheSettings.cache_pool}<option value={p.name}>{p.name}</option>{/if}{/each}</select></label>
    {#if !cacheSettings.cache_pool}
      <Alert variant="error">{$t('cache.no_cache_pool')}</Alert>
    {/if}
  </div>
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => showCacheShareModal = false}>{$t('common.cancel')}</Button>
      <Button variant="primary" onclick={createCacheShare} disabled={cacheBusy || !newShareName.trim() || !newShareTarget || !cacheSettings.cache_pool}>{$t('common.create')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- DISK DETAIL MODAL -->
<Modal open={showDiskModal && !!selectedDisk} title={selectedDisk?.device || $t('storage.disk_details')} size="md" onclose={() => showDiskModal = false}>
  {#if selectedDisk}
    <div>
      <div class="flex items-center gap-3 mb-4">
        <span class="grid place-items-center w-8 h-8 rounded-badge bg-[var(--hv-primary-light)] text-[var(--hv-primary-700)] flex-none"><IconServer size={20} /></span>
        <div class="min-w-0">
          <div class="text-sm font-semibold text-[var(--hv-shell-text-strong)] truncate">{selectedDisk.model || $t('health.unknown')}</div>
          <div class="text-xs text-[var(--hv-shell-text-2)] font-[family-name:var(--hv-font-mono)]">{selectedDisk.serial}</div>
        </div>
      </div>

      <div class="grid grid-cols-2 gap-3">
        <div class="flex flex-col gap-0.5"><span class="text-micro font-bold uppercase tracking-wide text-[var(--hv-shell-text-3)]">{$t('storage.device')}</span><span class="text-sm font-medium text-[var(--hv-shell-text-strong)] font-[family-name:var(--hv-font-mono)]">{selectedDisk.device}</span></div>
        <div class="flex flex-col gap-0.5"><span class="text-micro font-bold uppercase tracking-wide text-[var(--hv-shell-text-3)]">{$t('common.size')}</span><span class="text-sm font-medium text-[var(--hv-shell-text-strong)]">{formatBytes(selectedDisk.size)}</span></div>
        <div class="flex flex-col gap-0.5"><span class="text-micro font-bold uppercase tracking-wide text-[var(--hv-shell-text-3)]">{$t('storage.connection')}</span><span class="text-sm font-medium text-[var(--hv-shell-text-strong)]">{connLabel(selectedDisk.connection_type)}</span></div>
        <div class="flex flex-col gap-0.5"><span class="text-micro font-bold uppercase tracking-wide text-[var(--hv-shell-text-3)]">{$t('storage.role')}</span><span class="text-sm font-medium text-[var(--hv-shell-text-strong)]">{diskRoleLabel(selectedDisk.role)}</span></div>
        <div class="flex flex-col gap-0.5"><span class="text-micro font-bold uppercase tracking-wide text-[var(--hv-shell-text-3)]">{$t('storage.smart')}</span><span class={cn('text-sm font-semibold', selectedDisk.smart_status === 'Healthy' ? 'text-[var(--hv-success)]' : selectedDisk.smart_status === 'Failed' ? 'text-[var(--hv-error)]' : 'text-[var(--hv-warning)]')}>{smartStatusLabel(selectedDisk.smart_status)}</span></div>
        <div class="flex flex-col gap-0.5"><span class="text-micro font-bold uppercase tracking-wide text-[var(--hv-shell-text-3)]">{$t('storage.temperature')}</span><span class="text-sm font-medium text-[var(--hv-shell-text-strong)]">{#if selectedDisk.temperature != null}{selectedDisk.temperature.toFixed(0)}&deg;C{:else}&mdash;{/if}</span></div>
        <div class="flex flex-col gap-0.5"><span class="text-micro font-bold uppercase tracking-wide text-[var(--hv-shell-text-3)]">{$t('storage.partitions')}</span><span class="text-sm font-medium text-[var(--hv-shell-text-strong)]">{selectedDisk.partition_count}</span></div>
        <div class="flex flex-col gap-0.5"><span class="text-micro font-bold uppercase tracking-wide text-[var(--hv-shell-text-3)]">{$t('storage.errors')}</span><span class={cn('text-sm font-medium', selectedDisk.errors > 0 ? 'text-[var(--hv-error)]' : 'text-[var(--hv-shell-text-strong)]')}>{selectedDisk.errors}</span></div>
      </div>

      <div class="mt-5 pt-4 border-t border-[var(--hv-shell-border-soft)]">
        <span class="text-micro font-bold uppercase tracking-wide text-[var(--hv-shell-text-3)]">{$t('storage.smart_test_section')}</span>
        <div class="mt-2">
          {#if smartCapabilities === null}
            <div class="py-3"><Spinner size="sm" /></div>
          {:else if !smartCapabilities.available}
            <div class="flex items-center gap-1.5 text-xs text-[var(--hv-shell-text)]"><IconAlertTriangle size={14} /> <span>{$t('storage.smart_test_not_available')}</span></div>
          {:else if !$isAdmin}
            <div class="flex items-center gap-1.5 text-xs text-[var(--hv-shell-text-2)]"><IconShieldCheckered size={14} /> <span>{$t('storage.smart_test_admin_only')}</span></div>
          {:else if smartTestStatus?.in_progress}
            <div>
              <div class={usageTrack}><div class="h-full rounded-full bg-[var(--hv-primary)]" style="width:{100 - (smartTestStatus?.progress_pct ?? 0)}%"></div></div>
              <span class="mt-1.5 block text-xs text-[var(--hv-shell-text-2)]">{$t('storage.smart_test_running', { pct: String(100 - (smartTestStatus?.progress_pct ?? 0)), min: String(smartTestStatus?.remaining_minutes || '?') })}</span>
            </div>
          {:else}
            <div class="flex gap-2.5">
              <select class={cn(inpSel, 'w-auto flex-none')} bind:value={smartTestType}>
                <option value="short">{$t('storage.smart_test_short')}</option>
                <option value="long">{$t('storage.smart_test_long')}</option>
                {#if smartCapabilities.supports_conveyance_test}
                  <option value="conveyance">{$t('storage.smart_test_conveyance')}</option>
                {/if}
              </select>
              <Button variant="secondary" size="sm" onclick={handleSmartTestStart} disabled={smartBusy}>{smartBusy ? $t('storage.smart_test_starting') : $t('storage.smart_test_start')}</Button>
            </div>
          {/if}
          {#if smartTestStatus?.last_result && !smartTestStatus?.in_progress}
            <div class="flex items-center gap-1.5 mt-2 text-xs text-[var(--hv-shell-text-2)]"><IconClock size={12} /> <span>{$t('storage.smart_test_result', { result: smartTestStatus.last_result })}</span></div>
          {/if}
          {#if smartTestError}
            <div class="mt-2" role="alert" data-testid="storage-smart-error">
              <Alert variant="error">{smartTestError}</Alert>
            </div>
          {/if}
        </div>
      </div>

      {#if showDiskUsage}
        <div class="mt-5 pt-4 border-t border-[var(--hv-shell-border-soft)]">
          <span class="text-micro font-bold uppercase tracking-wide text-[var(--hv-shell-text-3)]">{$t('storage.disk_usage')}</span>
          <div class="flex gap-4 items-center mt-2">
            <svg viewBox="0 0 100 100" class="w-[140px] h-[140px]">
              {#each diskUsageSlices as slice, i}
                <circle cx="50" cy="50" r="42" fill="none" stroke-width="12" stroke-dasharray="{slice.percent * 2.639} {100 * 2.639 - slice.percent * 2.639}" transform="rotate(-90, 50, 50)" style="stroke: {slice.color}; transition: stroke-dasharray 0.3s" />
              {/each}
              <text x="50" y="46" text-anchor="middle" font-size="12" font-weight="bold" fill="var(--hv-text-primary)">{formatBytes(selectedDisk.size)}</text>
              <text x="50" y="60" text-anchor="middle" font-size="7" fill="var(--hv-text-tertiary)">{$t('common.size')}</text>
            </svg>
            <div class="flex flex-col gap-1.5 flex-1">
              {#each diskUsageSlices as slice}
                <div class="flex items-center gap-2 text-xs">
                  <span class="w-2.5 h-2.5 rounded-[2px] flex-none" style="background:{slice.color}"></span>
                  <span class="text-[var(--hv-shell-text-2)]">{slice.label}</span>
                  <span class="ml-auto text-[var(--hv-shell-text-2)]">{formatBytes(slice.value)}</span>
                  <span class="w-10 text-right font-semibold text-[var(--hv-shell-text-strong)]">{slice.percent.toFixed(1)}%</span>
                </div>
              {/each}
            </div>
          </div>
        </div>
      {/if}
    </div>
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => showDiskUsage = !showDiskUsage}>{$t('storage.disk_usage')}</Button>
      <Button variant="ghost" onclick={() => showDiskModal = false}>{$t('common.close')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- ENCRYPT DEVICE MODAL -->
<Modal open={showEncryptModal} title={$t('encryption.encrypt_device')} size="md" onclose={() => showEncryptModal = false}>
  <div>
    <p class="m-0 mb-3 px-3 py-2.5 rounded-lg bg-[var(--hv-warning-light)] border border-[var(--hv-warning)]/40 text-xs text-[var(--hv-warning-text)]">{$t('encryption.warning_unrecoverable')}</p>
    {#if encryptJobId}
      <!-- The request only starts a job: formatting a real disk takes minutes. -->
      <div data-testid="storage-enc-progress" class="mb-2" role="status" aria-live="polite">
        <div class="h-2 rounded-full bg-[var(--hv-shell-border-soft)] overflow-hidden">
          <div class="h-full rounded-full bg-[var(--hv-primary)] transition-[width] duration-300" style="width: {encryptProgress}%;"></div>
        </div>
        <span class="mt-1.5 block text-xs text-[var(--hv-shell-text-2)]"><strong class="text-[var(--hv-shell-text-strong)]">{encryptProgress}%</strong> · {encryptProgressMsg}</span>
      </div>
      <p class="m-0 text-xs text-[var(--hv-shell-text-2)]">{$t('encryption.progress_hint')}</p>
    {:else}
      <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mb-1" for="encDevice">{$t('encryption.device')}</label>
      <select id="encDevice" class={encInput} bind:value={encryptDevice} disabled={encryptionAvailableDevices.length === 0}><option value="">{$t('encryption.select_device')}</option>{#each encryptionAvailableDevices as d}<option value={d.name}>{d.name} &mdash; {d.model} ({formatBytes(d.size)})</option>{/each}</select>
      {#if encryptionAvailableDevices.length === 0}
        <p class="mt-1 mb-2 text-xs text-[var(--hv-shell-text-2)]" role="status" data-testid="storage-enc-no-device">{$t('encryption.no_free_device')}</p>
      {/if}
      <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mb-1" for="encFs">{$t('encryption.filesystem')}</label>
      <select id="encFs" class={encInput} bind:value={encryptFilesystem}><option value="ext4">ext4</option><option value="xfs">xfs</option><option value="btrfs">btrfs</option></select>
      <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mb-1" for="encLabel">{$t('encryption.label')}</label>
      <input id="encLabel" class={encInput} type="text" bind:value={encryptLabel} placeholder={$t('encryption.label_placeholder')} />
      <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mb-1" for="encPass">{$t('encryption.passphrase')}</label>
      <input id="encPass" class={encInput} type="password" bind:value={encryptPassphrase} aria-describedby="encPassHint" />
      <p id="encPassHint" class="mt-1 mb-2 text-xs text-[var(--hv-shell-text-2)]">{$t('encryption.passphrase_hint')}</p>
      <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mb-1" for="encPassConfirm">{$t('encryption.passphrase_confirm')}</label>
      <input id="encPassConfirm" class={encInput} type="password" bind:value={encryptPassphraseConfirm} />
    {/if}
  </div>
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => showEncryptModal = false} disabled={!!encryptJobId}>{$t('common.cancel')}</Button>
      <Button variant="primary" onclick={confirmEncryptVolume} disabled={encryptionBusy || !!encryptJobId || encryptionAvailableDevices.length === 0}>{$t('encryption.encrypt_device')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- CHANGE PASSPHRASE MODAL -->
<Modal open={!!rotateVolume} title={$t('encryption.change_passphrase')} size="md" onclose={() => (rotateVolume = null)}>
  {#if rotateVolume}
    <div data-testid="storage-enc-rotate-modal">
      <p class="m-0 mb-3 text-sm text-[var(--hv-shell-text-2)]">{$t('encryption.change_passphrase_hint', { label: rotateVolume.label })}</p>
      <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mb-1" for="encRotateOld">{$t('encryption.current_passphrase')}</label>
      <input id="encRotateOld" class={encInput} type="password" bind:value={rotateOld} />
      <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mb-1" for="encRotateNew">{$t('encryption.new_passphrase')}</label>
      <input id="encRotateNew" class={encInput} type="password" bind:value={rotateNew} aria-describedby="encRotateHint" />
      <p id="encRotateHint" class="mt-1 mb-2 text-xs text-[var(--hv-shell-text-2)]">{$t('encryption.passphrase_hint')}</p>
      <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mb-1" for="encRotateConfirm">{$t('encryption.passphrase_confirm')}</label>
      <input id="encRotateConfirm" class={encInput} type="password" bind:value={rotateNewConfirm} />
    </div>
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => (rotateVolume = null)} disabled={rotateBusy}>{$t('common.cancel')}</Button>
      <Button variant="primary" onclick={confirmRotatePassphrase} disabled={rotateBusy} data-testid="storage-enc-rotate-save">{$t('encryption.change_passphrase')}</Button>
    </div>
  {/snippet}
</Modal>

<Modal open={showImportModal && !!importTarget} title={$t('storage.import_pool')} size="md" onclose={() => showImportModal = false}>
  {#if importTarget}
    <div data-testid="storage-import-modal">
      <p class="m-0 mb-3 text-sm text-[var(--hv-shell-text-2)]">{$t('storage.import_pool_hint', { name: importTarget.name })}</p>
      <p class="m-0 mb-3 flex items-center gap-2 text-c-label font-semibold text-[var(--hv-shell-text-strong)]">
        <span>{importTarget.name}</span>
        <span class="text-micro font-bold uppercase px-2 py-0.5 rounded-full bg-[var(--hv-shell-fill)] text-[var(--hv-shell-text-2)]">{vdKindLabel(importTarget.pool_type)}</span>
      </p>
      {#if importTarget.pool_type === 'Zfs'}
        <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mb-1" for="importNewName">{$t('storage.import_pool_new_name')}</label>
        <input id="importNewName" class={encInput} type="text" bind:value={importNewName} placeholder={importTarget.name} />
      {/if}
    </div>
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => showImportModal = false}>{$t('common.cancel')}</Button>
      <Button variant="primary" onclick={confirmImport} disabled={!!importBusy}>{$t('storage.import_pool')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- Grow an mdadm array onto an extra whole disk (mdadm --add + --grow). -->
<Modal open={!!growTarget} title={$t('storage.vd_grow_title')} size="md" onclose={() => (growTarget = null)}>
  {#if growTarget}
    <div data-testid="storage-grow-modal">
      <p class="m-0 mb-3 text-sm text-[var(--hv-shell-text-2)]">{$t('storage.vd_grow_hint', { name: growTarget.name })}</p>
      <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mb-1" for="growDevice">{$t('storage.vd_grow_device')}</label>
      <select id="growDevice" class={encInput} bind:value={growDevice}>
        {#each growDevices as d (d.name)}
          <option value={d.name}>{d.name} — {d.model} ({formatBytes(d.size)})</option>
        {/each}
      </select>
      <p class="mt-3 m-0 flex items-start gap-2 text-c-xs text-[var(--hv-warning-text)]">
        <IconAlertTriangle size={16} class="flex-none mt-px" />
        {$t('storage.vd_grow_warning')}
      </p>
    </div>
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => (growTarget = null)}>{$t('common.cancel')}</Button>
      <Button variant="primary" onclick={confirmGrow} disabled={growBusy || !growDevice}>{$t('storage.vd_grow')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- Change an mdadm array's RAID level in place (mdadm --grow --level). -->
<Modal open={!!levelTarget} title={$t('storage.vd_level_title')} size="md" onclose={() => (levelTarget = null)}>
  {#if levelTarget}
    <div data-testid="storage-level-modal">
      <p class="m-0 mb-3 text-sm text-[var(--hv-shell-text-2)]">
        {$t('storage.vd_level_hint', { name: levelTarget.name, current: raidLevelLabel(levelPlan?.current_level || levelTarget.raid_profile || '') })}
      </p>
      {#if levelLoading}
        <div class="flex items-center gap-2 text-sm text-[var(--hv-shell-text-2)]"><Spinner size="sm" /> {$t('common.loading')}</div>
      {:else if levelPlan}
        {#if levelPlan.reshape_in_progress}
          <p class="m-0 mb-3 flex items-start gap-2 text-c-xs text-[var(--hv-warning-text)]" data-testid="storage-level-reshape-running">
            <IconAlertTriangle size={16} class="flex-none mt-px" />
            {$t('storage.vd_level_reshape_running')}
          </p>
        {/if}
        <label class="block text-c-label font-semibold text-[var(--hv-shell-text-strong)] mb-1" for="levelTarget">{$t('storage.vd_level_target')}</label>
        <select id="levelTarget" class={encInput} bind:value={levelValue} disabled={levelAllowedOptions().length === 0 || levelPlan.reshape_in_progress}>
          {#each levelAllowedOptions() as option (option.level)}
            <option value={option.level}>{raidLevelLabel(option.level)}</option>
          {/each}
        </select>
        {#if levelAllowedOptions().length === 0}
          <p class="mt-2 m-0 text-sm text-[var(--hv-shell-text-2)]" data-testid="storage-level-none">
            {$t('storage.vd_level_none', { current: raidLevelLabel(levelPlan.current_level) })}
          </p>
        {/if}
        {#if levelRefusedOptions().length > 0}
          <details class="mt-3" data-testid="storage-level-reasons">
            <summary class="cursor-pointer text-c-label font-semibold text-[var(--hv-shell-text-strong)]">{$t('storage.vd_level_unsupported')}</summary>
            <ul class="mt-2 mb-0 pl-5 text-xs text-[var(--hv-shell-text-2)]">
              {#each levelRefusedOptions() as option (option.level)}
                <li class="mb-1"><strong>{raidLevelLabel(option.level)}</strong> — {localizeServerMessage(option.reason)}</li>
              {/each}
            </ul>
          </details>
        {/if}
        <p class="mt-3 m-0 flex items-start gap-2 text-c-xs text-[var(--hv-warning-text)]">
          <IconAlertTriangle size={16} class="flex-none mt-px" />
          {$t('storage.vd_level_warning')}
        </p>
        {#if levelValue === 'raid5' && levelPlan.member_count === 2}
          <p class="mt-2 m-0 flex items-start gap-2 text-c-xs text-[var(--hv-warning-text)]" data-testid="storage-level-two-disk-raid5">
            <IconAlertTriangle size={16} class="flex-none mt-px" />
            {$t('storage.vd_level_raid5_two_disks')}
          </p>
        {/if}
        <label class="mt-3 flex min-h-11 items-center gap-2 text-c-label text-[var(--hv-shell-text-strong)] cursor-pointer">
          <input
            data-testid="storage-level-backup"
            type="checkbox"
            class="w-5 h-5 accent-[var(--hv-primary)]"
            bind:checked={levelBackupConfirmed}
          />
          <span>{$t('storage.vd_level_backup')}</span>
        </label>
      {/if}
    </div>
  {/if}
  {#snippet footer()}
    <div class="flex gap-2.5 justify-end">
      <Button variant="ghost" onclick={() => (levelTarget = null)}>{$t('common.cancel')}</Button>
      <Button
        data-testid="storage-level-confirm"
        variant="primary"
        onclick={confirmLevelChange}
        disabled={levelBusy || levelLoading || !levelValue || !levelBackupConfirmed || !!levelPlan?.reshape_in_progress}
      >{$t('storage.vd_level_confirm')}</Button>
    </div>
  {/snippet}
</Modal>

<!-- Phase 4: Guided Redundancy Dialog -->
<GuidedRedundancyDialog
  open={showGuidedRedundancy}
  onclose={() => (showGuidedRedundancy = false)}
  onApplied={() => {
    void loadDisks();
    void loadVirtualDisks();
  }}
/>