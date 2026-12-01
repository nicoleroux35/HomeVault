/* =============================================================================
 * File          : serverMessages.ts
 * Author        : Nicolas Le Roux
 * Created       : 20/11/2026
 *
 * Description:
 *   Translate the user-facing sentences the backend returns.
 *
 *   The API has no request-scoped locale: every handler answers in English
 *   (`src/handlers/*.rs`), and the UI used to print that text verbatim in a
 *   French, German or Spanish interface. `api.ts` runs every failed (and
 *   successful, for its toast text) envelope through this function, so one
 *   catalogue covers all ~200 `res.message || translate(…)` call sites.
 *
 *   Unknown text is returned unchanged, so a new backend rule stays visible
 *   instead of disappearing; dynamic details after a known prefix are
 *   translated recursively.
 *
 * Dependencies:
 *   - $lib/stores/i18n
 *
 * Usage:
 *   `localizeServerMessage(res.message || res.error)`; already applied by
 *   `parseResponse()` in services/api.ts.
 * ============================================================================= */

import { translate } from '$lib/stores/i18n';
import { healthCheckLabel } from '$lib/utils/healthChecks';

/** A known refusal: the key and the values the sentence interpolates.
 *
 * `detail` is the historical shape — one trailing capture exposed as
 * `%detail%`. `vars` maps every capture group to its placeholder by name, and
 * each captured value is itself passed through `localizeServerMessage`, which
 * is what lets `The %what% is required` translate the `what` it was given. */
interface Rule {
  pattern: RegExp;
  key: string;
  detail?: boolean;
  vars?: string[];
}

/** Longest/most specific first: the first match wins. */
const RULES: Rule[] = [
  // Permission / host capability (the messages `describe_failure` emits).
  {
    pattern: /the HomeVault service account is not allowed to run this privileged command/i,
    key: 'server.sudo_denied',
  },
  { pattern: /the server does not have permission to do that/i, key: 'server.permission_denied' },
  { pattern: /^Permission denied$/i, key: 'server.permission_denied' },

  // A framework refusal (`middleware::api_errors`). The API answers it for any
  // body the extractor could not deserialize — an out-of-range number, a
  // missing field — and the sentence names the shape, not the field, so it has
  // to stay generic and still be readable in the interface language.
  {
    pattern: /the request body is missing a required field or has the wrong type/i,
    key: 'server.body_invalid',
  },
  { pattern: /^the request is not valid\.?$/i, key: 'server.body_invalid' },

  // USB Copy profile validation (the API has no request-scoped locale).
  { pattern: /^destination must be an absolute path$/i, key: 'settings.usb_copy_destination_absolute' },
  { pattern: /^destination cannot be in (.+)$/i, key: 'settings.usb_copy_destination_forbidden', vars: ['path'] },
  { pattern: /^source path cannot contain '\.\.'$/i, key: 'settings.usb_copy_source_traversal' },
  { pattern: /^source path does not exist: (.+)$/i, key: 'settings.usb_copy_source_missing', vars: ['path'] },

  // --- Storage & RAID (2026-11-22) -------------------------------------
  // `disk.rs` / `pools.rs` / `handlers::storage` answer in English, and every
  // one of these reached a French, German or Spanish screen verbatim: the
  // RAID wizard's "In use" rows, the Storage destroy confirmation, the grow
  // and level-change dialogs, and the consistency-check status.
  //
  // Why a disk cannot enter a new virtual disk (`DiskService::in_use_reason`).
  // The sentences are also rendered on their own, so each has its own rule and
  // the wrapper below recurses into them.
  { pattern: /^it hosts the system \(root filesystem\)$/i, key: 'storage.reason_system_disk' },
  {
    pattern: /^it has (\d+) child devices? \(partitions, LUKS, LVM…\)$/i,
    key: 'storage.reason_children',
    vars: ['count'],
  },
  { pattern: /^it carries an mdadm RAID superblock$/i, key: 'storage.reason_mdadm' },
  { pattern: /^it is a member of a ZFS pool$/i, key: 'storage.reason_zfs' },
  { pattern: /^it is a member of a Btrfs filesystem$/i, key: 'storage.reason_btrfs' },
  { pattern: /^it is mounted at '(.+)'$/i, key: 'storage.reason_mounted', vars: ['mount'] },
  {
    pattern: /^it carries a '(.+)' filesystem signature$/i,
    key: 'storage.reason_filesystem',
    vars: ['fstype'],
  },
  { pattern: /^it is not reported as free$/i, key: 'storage.reason_not_free' },
  // The refusal around it: "Device /dev/sda is not available — <reason>".
  { pattern: /^Device (\S+) is not available — ([\s\S]+)$/i, key: 'storage.device_unavailable', vars: ['device', 'reason'] },
  { pattern: /^Device (\S+) does not exist$/i, key: 'storage.device_missing', vars: ['device'] },
  // Creation / destruction / grow / level change wrappers.
  { pattern: /^Failed to create virtual disk:\s*([\s\S]+)$/i, key: 'storage.create_failed', detail: true },
  { pattern: /^Failed to destroy virtual disk:\s*([\s\S]+)$/i, key: 'storage.destroy_failed', detail: true },
  { pattern: /^Failed to grow virtual disk:\s*([\s\S]+)$/i, key: 'storage.grow_failed', detail: true },
  {
    pattern: /^Failed to change the RAID level:\s*([\s\S]+)$/i,
    key: 'storage.level_failed',
    detail: true,
  },
  {
    pattern: /^Virtual disk '(.+)' is not an? mdadm array — only mdadm arrays can change RAID level$/i,
    key: 'storage.level_needs_mdadm',
    vars: ['name'],
  },
  {
    pattern: /^Virtual disk '(.+)' is not a growable mdadm array$/i,
    key: 'storage.grow_needs_mdadm',
    vars: ['name'],
  },
  { pattern: /^Virtual disk '(.+)' not found$/i, key: 'storage.vd_not_found', vars: ['name'] },
  // `grow_raid` prefixes its own gate with "Invalid device: " on top of the
  // sentence that already names the device and the reason — forwarding keeps
  // one colon, not three.
  { pattern: /^Invalid device:\s*([\s\S]+)$/i, key: 'server.invalid_device', detail: true },
  { pattern: /^Password confirmation failed — the disk was not touched$/i, key: 'storage.destroy_bad_password' },
  { pattern: /^The typed disk name does not match the selected disk$/i, key: 'storage.destroy_name_mismatch' },
  { pattern: /^A virtual disk named '(.+)' already exists$/i, key: 'storage.name_taken', vars: ['name'] },
  { pattern: /^All disks in a virtual disk must be the same type \(SSD or HDD\)$/i, key: 'storage.mixed_disk_types' },
  { pattern: /^Failed to inspect the selected disks:\s*([\s\S]+)$/i, key: 'storage.inspect_failed', detail: true },
  { pattern: /^Failed to import pool:\s*([\s\S]+)$/i, key: 'storage.import_failed_detail', detail: true },
  // Level-change gates (`DiskService::raid_level_change_refusal`, whose
  // sentences are also rendered from `/level-options` as data).
  {
    pattern: /^Back up the array before changing its RAID level, then confirm the backup exists$/i,
    key: 'storage.level_backup_required',
  },
  {
    pattern: /^A reshape is already running on this array — wait for it to finish before changing the level$/i,
    key: 'storage.level_reshape_running',
  },
  { pattern: /^The array is already (RAID \d+)$/i, key: 'storage.level_already', vars: ['level'] },
  {
    pattern: /^mdadm only converts a 2-disk RAID 1 to RAID 5 in place; this array has (\d+) member disks — create a RAID 5 virtual disk with at least 3 disks instead$/i,
    key: 'storage.level_raid1_to_raid5_needs_two',
    vars: ['count'],
  },
  {
    pattern: /^(RAID [\dZ]+) needs at least (\d+) member disks; this array has (\d+) — add a disk first \(Add disk\)$/i,
    key: 'storage.level_needs_members',
    vars: ['level', 'min', 'count'],
  },
  {
    pattern: /^RAID 10 needs an even number of member disks; this array has (\d+)$/i,
    key: 'storage.level_raid10_even',
    vars: ['count'],
  },
  {
    pattern: /^mdadm has no direct (RAID \d+) → (RAID \d+) conversion — convert to RAID 5 first, then RAID 5 → RAID 6$/i,
    key: 'storage.level_two_steps',
    vars: ['from', 'to'],
  },
  {
    pattern: /^mdadm cannot convert (RAID \d+) to (RAID \d+) — the data layouts differ; create a mirror and copy the data instead$/i,
    key: 'storage.level_layouts_differ',
    vars: ['from', 'to'],
  },
  {
    pattern: /^mdadm only converts RAID 0 to RAID 10 \(near-2\); other RAID 10 changes are not supported$/i,
    key: 'storage.level_raid10_only_from_zero',
  },
  {
    pattern: /^mdadm does not support a direct (RAID [\dZ]+) → (RAID [\dZ]+) conversion$/i,
    key: 'storage.level_unsupported_direct',
    vars: ['from', 'to'],
  },
  {
    pattern: /^Unknown RAID level '([^']+)': supported targets are (.+)$/i,
    key: 'storage.level_unknown',
    vars: ['level', 'targets'],
  },
  {
    pattern: /^The array's current level '([^']+)' cannot be changed through HomeVault$/i,
    key: 'storage.level_not_changeable',
    vars: ['level'],
  },
  // Other sizes the level-change/grow paths refuse.
  { pattern: /^This array is degraded and missing a device\. Select a replacement disk to rebuild it\.$/i, key: 'storage.rebuild_needs_replacement' },
  {
    pattern: /^(RAID \d+|raid\d+) arrays cannot be grown by adding a disk \(only raid1\/5\/6 are supported\)$/i,
    key: 'storage.grow_level_unsupported',
    vars: ['level'],
  },
  // Consistency-check status of a pool, as `PoolService::get_scrub_status`
  // words it when there is no mdadm `sync_action` to read.
  { pattern: /^Not available$/i, key: 'storage.not_available' },
  { pattern: /^No scrub in progress$/i, key: 'storage.scrub_idle' },
  { pattern: /^Unsupported$/i, key: 'storage.not_available' },
  // A snapshot schedule pointed at a pool that is not (yet) imported: the card
  // printed the engine's sentence verbatim.
  { pattern: /^Pool not found: (.+)$/i, key: 'storage.snapshots.pool_not_found', vars: ['pool'] },
  // "Run now" on a schedule whose pool is not there: the alert read
  // "Schedule run failed: Pool not found: …" in every language.
  { pattern: /^Schedule run failed:\s*([\s\S]+)$/i, key: 'storage.snapshots.run_failed_reason', detail: true },
  // Btrfs compression policies (`btrfs_maintenance::validate_policy_path` /
  // `validate_compression_level`) — the Compression tab showed these raw.
  { pattern: /^the policy path must be an existing directory$/i, key: 'storage.btrfs.path_missing' },
  { pattern: /^the path must be absolute$/i, key: 'storage.btrfs.path_absolute' },
  { pattern: /^the path must not contain '\.\.'$/i, key: 'storage.btrfs.path_traversal' },
  { pattern: /^a path is required$/i, key: 'storage.btrfs.path_required' },
  {
    pattern: /^refusing to apply compression inside \.snapshots: it would break snapshot sharing$/i,
    key: 'storage.btrfs.path_snapshots',
  },
  {
    pattern: /^compression must be 'zstd:<1-15>' or 'none'$/i,
    key: 'storage.btrfs.level_invalid',
  },
  { pattern: /^the zstd level must be between 1 and 15$/i, key: 'storage.btrfs.level_range' },
  // --- Explorer (2026-11-22) --------------------------------------------
  // `handlers::explorer` and `browser::BrowserError` answer in English, and the
  // file list rendered them verbatim inside a French, German or Spanish
  // screen: the list's error banner read
  // `Failed to list directory: Path not found: /tmp/…`, and every failed
  // rename/trash/restore/preview toast did the same. The concrete
  // `BrowserError` variants are mapped too, then reached by the recursion.
  { pattern: /^Failed to list directory:\s*([\s\S]+)$/i, key: 'explorer.list_failed', detail: true },
  // Explorer mutation errors are wrapped by the handler before this mapper
  // sees them, for example `Failed to create directory: IO error: Permission
  // denied (os error 13)`. Map the OS-level reason first; the Explorer action
  // dialog must stay open and explain the refusal in the interface language.
  // This rule must stay ahead of the per-action rules below, otherwise the
  // generic `rename` pattern swallows the OS reason and the refusal stays
  // in English.
  { pattern: /^(?:Failed to create directory|Failed to rename item|Failed to delete item):.*(?:Permission denied|os error 13)/i, key: 'server.permission_denied' },
  { pattern: /^Failed to rename item:\s*([\s\S]+)$/i, key: 'explorer.rename_failed_detail', detail: true },
  { pattern: /^Failed to move item to trash:\s*([\s\S]+)$/i, key: 'explorer.trash_failed', detail: true },
  { pattern: /^Failed to restore item:\s*([\s\S]+)$/i, key: 'explorer.restore_failed_detail', detail: true },
  { pattern: /^Failed to purge item:\s*([\s\S]+)$/i, key: 'explorer.purge_failed_detail', detail: true },
  { pattern: /^Failed to preview file:\s*([\s\S]+)$/i, key: 'explorer.preview_failed', detail: true },
  { pattern: /^Failed to save file:\s*([\s\S]+)$/i, key: 'explorer.write_failed', detail: true },
  { pattern: /^Failed to (get|change) permissions:\s*([\s\S]+)$/i, key: 'explorer.permissions_failed', detail: true },
  { pattern: /^Path not found: (.+)$/i, key: 'explorer.path_not_found', vars: ['path'] },
  { pattern: /^Failed to create directory:\s*([\s\S]+)$/i, key: 'explorer.mkdir_failed_detail', detail: true },
  { pattern: /^Permission denied: (.+)$/i, key: 'explorer.permission_denied_path', vars: ['path'] },
  { pattern: /^IO error: ([\s\S]+)$/i, key: 'explorer.io_error', vars: ['detail'] },
  { pattern: /^Integrity check failed: ([\s\S]+)$/i, key: 'explorer.integrity_failed', vars: ['detail'] },

  // Disk cache tier (`handlers::cache`). The Cache tab showed these raw when a
  // setting was refused.
  {
    pattern: /^Mover schedule must be a 5-field cron expression \(min hour day-of-month month day-of-week\)$/i,
    key: 'cache.cron_invalid',
  },
  {
    pattern: /^min_free_percent must be between (\d+) and (\d+)$/i,
    key: 'cache.min_free_range',
    vars: ['min', 'max'],
  },
  { pattern: /^mover_age_days must be between 0 and (\d+)$/i, key: 'cache.age_range', vars: ['max'] },
  {
    pattern: /^mover_bwlimit must be between 0 and ([\d,]+) KB\/s$/i,
    key: 'cache.bwlimit_range',
    vars: ['max'],
  },
  {
    pattern: /^Cache share name must be 1-64 characters \(letters, digits, - or _\)$/i,
    key: 'cache.share_name_invalid',
  },
  { pattern: /^cache_mode must be one of: (.+)$/i, key: 'cache.mode_invalid', vars: ['modes'] },
  { pattern: /^Pool '(.+)' does not exist$/i, key: 'cache.pool_missing', vars: ['pool'] },
  { pattern: /^Cache share '(.+)' already exists$/i, key: 'cache.share_exists', vars: ['name'] },

  // Home-folder refusals (`user_homes::apply_home_folder`), surfaced by the
  // create/update handlers. The detail is an English sentence naming a path or
  // a size, so it is replaced by a whole localised rule, never printed.
  { pattern: /home directory cannot be placed under the system directory/i, key: 'server.home_forbidden_root' },
  { pattern: /home directory size .* exceeds the free space/i, key: 'server.home_size_too_big' },
  { pattern: /disk\/partition '.*' not found or not mounted/i, key: 'server.home_disk_missing' },
  { pattern: /has no linux account on this host/i, key: 'server.home_no_linux_account' },
  { pattern: /the user was not created: the home folder could not be set up/i, key: 'server.home_setup_failed' },
  // Account expiry (`PUT /users/{u}/expiry`): a past date is refused with this
  // sentence, which the Users pane used to print verbatim in a French UI.
  { pattern: /^Expiry must be in the future/i, key: 'users.expiry_future' },
  // `GET /users/{u}/groups`: a read that cannot be answered (no host identity,
  // a wedged NSS backend) must never surface as an English sentence inside the
  // access card. Its 200-with-`[]` case is handled server-side.
  { pattern: /^Failed to get user groups/i, key: 'users.access_group_load_failed' },
  // Incus can only grow a running VM's RAM while it is stopped; the server
  // refuses it with this sentence (2026-11-21) instead of Incus' raw HTTP one.
  { pattern: /^Stop the machine before increasing its memory\.?$/i, key: 'vm.memory_increase_needs_stop' },
  // Scheduled-task validation (`scheduled_tasks_scheduler::TaskAction` and the
  // handler). The screen printed these English sentences verbatim until
  // 2026-11-21; the dynamic ones keep their value (`%detail%`), never the
  // English wording around it.
  // The notification webhook URL (`handlers::settings::validate_webhook_url`).
  // Settings' Save now surfaces the server's refusal, so these five sentences
  // are what the admin reads in the notification centre.
  { pattern: /^Webhook URL is too long/i, key: 'settings.webhook_url_too_long' },
  { pattern: /^Webhook URL must not contain spaces/i, key: 'settings.webhook_url_spaces' },
  { pattern: /^Invalid webhook URL '[^']*':\s*(.+)$/is, key: 'settings.webhook_url_invalid', detail: true },
  { pattern: /^Webhook URL must use http or https/i, key: 'settings.webhook_url_scheme' },
  { pattern: /^Webhook URL must name a host/i, key: 'settings.webhook_url_no_host' },
  { pattern: /^Webhook URL must not embed credentials/i, key: 'settings.webhook_url_credentials' },
  // Backup destination lifecycle refusals. The API keeps the technical detail
  // where it helps, but the sentence around it must follow the UI language.
  { pattern: /^A (?:backup )?tenant named ['“]([^'”]+)['”] already exists$/i, key: 'destinations.name_taken', vars: ['name'] },
  // Tenant-name validation (`backup_target::validate_tenant_name`). The dialog
  // now refuses these before the request, but the API stays the authority:
  // any other caller still gets the sentence in the reader's language.
  { pattern: /^a tenant name is required$/i, key: 'destinations.name_required' },
  { pattern: /^a tenant name must be (\d+) characters or fewer$/i, key: 'destinations.name_too_long', vars: ['max'] },
  { pattern: /^a tenant name must be lowercase$/i, key: 'destinations.name_lowercase' },
  { pattern: /^a tenant name may only contain letters, digits, '-' and '_' \(no path characters\)$/i, key: 'destinations.name_invalid' },
  { pattern: /^a tenant name cannot start with '-'$/i, key: 'destinations.name_leading_dash' },
  // Turning the receive role on / adding a computer rewrites a root-owned
  // config and restarts the unit: an unprivileged server reports EACCES, which
  // used to reach a French screen as a raw English sentence.
  { pattern: /^The settings could not be saved: cannot create the config dir: Permission denied \(os error 13\)$/i, key: 'destinations.save_no_permission' },
  { pattern: /^Failed to save the settings: cannot create the config dir: Permission denied \(os error 13\)$/i, key: 'destinations.save_no_permission' },
  { pattern: /^Failed to save the settings:\s*([\s\S]*)$/i, key: 'server.save_settings_failed', detail: true },
  { pattern: /^The tenant could not be activated: cannot create the config dir: Permission denied \(os error 13\)$/i, key: 'destinations.activate_no_permission' },
  { pattern: /^The tenant could not be activated:\s*([\s\S]*)$/i, key: 'destinations.activate_failed', detail: true },
  { pattern: /^The token could not be activated:\s*([\s\S]*)$/i, key: 'destinations.rotate_failed', detail: true },
  { pattern: /^Received backup data already exists for '([^']+)';.*$/i, key: 'destinations.data_exists', vars: ['name'] },
  { pattern: /^That tenant no longer exists$/i, key: 'destinations.tenant_missing' },
  { pattern: /^The repository check failed:\s*([\s\S]*)$/i, key: 'destinations.verify_failed_detail', detail: true },
  { pattern: /^The repository data could not be deleted:\s*([\s\S]*)$/i, key: 'destinations.purge_failed', detail: true },
  { pattern: /^restic is not installed on this host$/i, key: 'destinations.missing_restic' },

  // Backup (Restic) — `POST /restic/check` when the repository lock is held by
  // another restic process past the wait. The check never ran, so the answer
  // is "busy, try again", not a broken repository; the sentence used to land
  // verbatim in a French, German or Spanish screen.
  { pattern: /^The repository is busy: another restic operation is running\. Try again in a moment\.$/i, key: 'restic.check_busy' },

  // Directory sign-in / single sign-on *runtime* outages
  // (`directory::DirectoryError`, `oidc::OidcError`). The panel and the login
  // page printed them verbatim in a French UI; the parenthesised part is the
  // transport reason, kept as `%detail%`.
  {
    pattern: /^The directory is unavailable \(([\s\S]*)\) — sign in with a local account\.?$/i,
    key: 'directory.unavailable_login',
    detail: true,
  },
  {
    pattern: /^The directory refused the request:\s*([\s\S]*)$/i,
    key: 'directory.refused',
    detail: true,
  },
  {
    pattern: /^The identity provider is unavailable \(([\s\S]*)\) — sign in with a local account\.?$/i,
    key: 'directory.idp_unavailable_login',
    detail: true,
  },
  { pattern: /^Command must be an absolute path/i, key: 'tasks.validation_command_absolute' },
  { pattern: /^Command must be a single executable path/i, key: 'tasks.validation_command_single' },
  { pattern: /^Too many arguments/i, key: 'tasks.validation_too_many_args' },
  { pattern: /^Task name must be 1-120 characters/i, key: 'tasks.validation_name' },
  { pattern: /^Invalid cron expression/i, key: 'tasks.validation_cron' },
  { pattern: /^Invalid (command|snapshot|smart_test|scrub|restic_check|power|service) payload/i, key: 'tasks.validation_payload' },
  { pattern: /^A notification task needs a message/i, key: 'tasks.validation_notification_message' },
  { pattern: /^The notification message is longer than 500 characters/i, key: 'tasks.validation_notification_too_long' },
  { pattern: /^The notification message contains control characters/i, key: 'tasks.validation_notification_control' },
  { pattern: /^Only a notification task accepts a message/i, key: 'tasks.validation_message_only_notification' },
  { pattern: /^Unknown timezone '([^']+)'/i, key: 'tasks.validation_timezone', detail: true },
  { pattern: /^Unknown task type '([^']+)'/i, key: 'tasks.validation_unknown_type', detail: true },
  { pattern: /^Unknown service '([^']+)'/i, key: 'tasks.validation_unknown_service', detail: true },
  { pattern: /^Unknown power action '([^']+)'/i, key: 'tasks.validation_unknown_power', detail: true },
  { pattern: /^Unknown SMART test type '([^']+)'/i, key: 'tasks.validation_unknown_smart', detail: true },
  { pattern: /^Unknown scrub pool type '([^']+)'/i, key: 'tasks.validation_unknown_scrub_type', detail: true },
  { pattern: /^Invalid pool name '([^']+)'/i, key: 'tasks.validation_pool', detail: true },
  { pattern: /^Invalid device name '([^']+)'/i, key: 'tasks.validation_device', detail: true },
  { pattern: /^Task '([^']+)' is already running/i, key: 'tasks.already_running', detail: true },
  { pattern: /^Failed to (create|update|delete|list) task:/i, key: 'tasks.action_failed' },

  // Directory sign-in, OpenID Connect and SAML settings refusals
  // (`directory::validate`, `oidc::validate`, `saml::validate`). Every sentence
  // the three forms can answer was printed verbatim in a French UI until
  // 2026-11-22; the ones carrying a label (`The %what% attribute`) translate
  // that label too, through the recursion above.
  { pattern: /^Unknown directory type '([^']+)' — use 'ldap' or 'ad'$/i, key: 'directory.err_unknown_type', vars: ['type'] },
  { pattern: /^The server address must be an ldap:\/\/ or ldaps:\/\/ URL with a host, e\.g\..*$/i, key: 'directory.err_server_url' },
  { pattern: /^The search base must be a distinguished name, e\.g\..*$/i, key: 'directory.err_search_base' },
  { pattern: /^The bind account must be a distinguished name, e\.g\..*$/i, key: 'directory.err_bind_dn' },
  { pattern: /^The bind account has no password — enter it again$/i, key: 'directory.err_bind_password_missing' },
  { pattern: /^A bind password was given without a bind account$/i, key: 'directory.err_bind_password_orphan' },
  { pattern: /^StartTLS cannot be combined with an ldaps:\/\/ address — it is already encrypted$/i, key: 'directory.err_starttls_ldaps' },
  { pattern: /^The user filter must be balanced,.*$/i, key: 'directory.err_user_filter' },
  { pattern: /^The group filter must be balanced,.*$/i, key: 'directory.err_group_filter' },
  { pattern: /^The (.+) attribute '([^']*)' is not a valid ldap attribute name$/i, key: 'directory.err_attribute_name', vars: ['what', 'name'] },
  { pattern: /^The lookup cache may be kept for at most (\d+) seconds$/i, key: 'directory.err_cache_ttl', vars: ['max'] },
  { pattern: /^At most (\d+) group mappings are allowed$/i, key: 'directory.err_mappings_max', vars: ['max'] },
  { pattern: /^Every group mapping needs a group name$/i, key: 'directory.err_mapping_group' },
  { pattern: /^The group '([^']*)' contains a control character$/i, key: 'directory.err_mapping_control', vars: ['group'] },
  { pattern: /^The group '([^']*)' is mapped twice$/i, key: 'directory.err_mapping_duplicate', vars: ['group'] },
  { pattern: /^'([^']+)' is not a role — use 'user' or 'admin'$/i, key: 'directory.err_role', vars: ['role'] },
  { pattern: /^The button label must be 1 to (\d+) characters$/i, key: 'oidc.err_label_length', vars: ['max'] },
  { pattern: /^The button label contains a control character$/i, key: 'oidc.err_label_control' },
  { pattern: /^The issuer must be an https:\/\/ address with no query string,.*$/i, key: 'oidc.err_issuer' },
  { pattern: /^The client id is required$/i, key: 'oidc.err_client_id_required' },
  { pattern: /^The client id contains a control character$/i, key: 'oidc.err_client_id_control' },
  { pattern: /^The callback URL must be an https:\/\/ address ending in ([^,]+), exactly as registered at the provider$/i, key: 'oidc.err_redirect', vars: ['path'] },
  { pattern: /^The scopes must be space-separated and include 'openid'.*$/i, key: 'oidc.err_scopes' },
  { pattern: /^The (.+) claim '([^']*)' is not a valid claim name$/i, key: 'oidc.err_claim_name', vars: ['what', 'name'] },
  { pattern: /^Single sign-on is not configured$/i, key: 'oidc.err_not_configured' },
  { pattern: /^Single sign-on was refused:\s*([\s\S]+)$/i, key: 'oidc.err_refused', vars: ['detail'] },
  { pattern: /^Give the login button a label$/i, key: 'saml.err_label_required' },
  { pattern: /^The login button label is limited to (\d+) characters$/i, key: 'saml.err_label_length', vars: ['max'] },
  { pattern: /^The identity provider entity id is required$/i, key: 'saml.err_idp_entity_required' },
  { pattern: /^The identity provider entity id is too long$/i, key: 'saml.err_idp_entity_long' },
  { pattern: /^Paste the identity provider's signing certificate \(pem\), or import the metadata$/i, key: 'saml.err_certificate_required' },
  { pattern: /^The identity provider certificate could not be read —.*$/i, key: 'saml.err_certificate_unreadable' },
  { pattern: /^This appliance's entity id is required$/i, key: 'saml.err_sp_entity_required' },
  { pattern: /^This appliance's entity id is too long$/i, key: 'saml.err_sp_entity_long' },
  { pattern: /^The callback URL must end with (\S+) — the identity provider posts the assertion there$/i, key: 'saml.err_acs_path', vars: ['path'] },
  { pattern: /^The (display-name|e-mail|group) attribute name is required$/i, key: 'saml.err_attr_required', vars: ['field'] },
  { pattern: /^The (display-name|e-mail|group) attribute name is too long$/i, key: 'saml.err_attr_long', vars: ['field'] },
  { pattern: /^The default role must be administrator or user$/i, key: 'saml.err_default_role' },
  { pattern: /^Every group mapping must grant administrator or user$/i, key: 'saml.err_mapping_role' },
  { pattern: /^Paste the address of the identity provider's metadata document$/i, key: 'saml.err_metadata_url_required' },
  { pattern: /^(The identity provider sign-on URL|The callback URL|The metadata URL) is required$/i, key: 'saml.err_url_required', vars: ['what'] },
  { pattern: /^(The identity provider sign-on URL|The callback URL|The metadata URL) is not a valid URL$/i, key: 'saml.err_url_invalid', vars: ['what'] },
  { pattern: /^(The identity provider sign-on URL|The callback URL|The metadata URL) must use https:\/\/ \(http:\/\/ is accepted only for a loopback address\)$/i, key: 'saml.err_url_https_loopback', vars: ['what'] },
  { pattern: /^(The identity provider sign-on URL|The callback URL|The metadata URL) must use https:\/\/$/i, key: 'saml.err_url_https', vars: ['what'] },
  { pattern: /^(The identity provider sign-on URL|The callback URL|The metadata URL) must not carry a query string or a fragment$/i, key: 'saml.err_url_query', vars: ['what'] },
  { pattern: /^Fill in this appliance's entity id and callback URL first$/i, key: 'saml.err_metadata_needs_sp' },
  // The labels those sentences interpolate (`%what%`, `%field%`, `%name%`).
  // They are reached through the recursion, never on their own.
  { pattern: /^login name$/i, key: 'common.label_login_name' },
  { pattern: /^display[- ]name$/i, key: 'common.label_display_name' },
  { pattern: /^e-mail$/i, key: 'common.label_email' },
  { pattern: /^group$/i, key: 'common.label_group' },
  { pattern: /^The identity provider sign-on URL$/i, key: 'common.url_signon' },
  { pattern: /^The callback URL$/i, key: 'common.url_callback' },
  { pattern: /^The metadata URL$/i, key: 'common.url_metadata' },

  // Prefixed refusals whose detail is itself translatable.
  { pattern: /^Failed to create share:\s*(.+)$/is, key: 'server.create_share_failed', detail: true },
  { pattern: /^Failed to create group:\s*(.+)$/is, key: 'server.create_group_failed', detail: true },
  { pattern: /^Failed to (rename|delete|update) group:\s*(.+)$/is, key: 'server.group_action_failed', detail: true },
  { pattern: /^The VPN configuration could not be written:\s*(.+)$/is, key: 'server.vpn_write_failed', detail: true },
  { pattern: /^The SMART test could not start:\s*(.+)$/is, key: 'server.smart_start_failed', detail: true },
  { pattern: /^The replication failed:\s*(.+)$/is, key: 'server.replication_failed', detail: true },
  { pattern: /^The job cannot run:\s*(.+)$/is, key: 'server.job_cannot_run', detail: true },
  { pattern: /^The journal could not be read:\s*(.+)$/is, key: 'server.journal_read_failed', detail: true },

  { pattern: /^The code could not be sent/i, key: 'account.rescue_send_failed' },
  // Account rules (the same sentences `src/setup.rs` returns).
  { pattern: /^Full name cannot be empty$/i, key: 'users.fullname_required' },
  { pattern: /^Full name cannot exceed/i, key: 'users.fullname_long' },
  { pattern: /^Username cannot be empty$/i, key: 'users.username_required2' },
  { pattern: /^Username must be at least 3/i, key: 'users.username_short' },
  { pattern: /^Username cannot exceed/i, key: 'users.username_long' },
  { pattern: /^Username .*is reserved$/i, key: 'users.username_reserved' },
  { pattern: /^Username must start with a letter/i, key: 'users.username_start' },
  { pattern: /^Username can only contain letters/i, key: 'users.username_chars' },
  // The account rules above end in "already exists" / "already taken", and this
  // pattern used to match **any** sentence containing "exists" — so a Wake-on-LAN
  // duplicate and a snapshot-schedule duplicate both surfaced as "That username
  // is already taken." Always anchor such a rule on the subject it names; the two
  // hosts below get their own sentences.
  { pattern: /\b(user|username|account)\b[\s\S]*\b(already exists|already taken)\b/i, key: 'users.username_taken' },
  // A name clash reported by the filesystem (`File exists (os error 17)`) is
  // the same reader-facing fact — "this name is already used" — on Explorer's
  // create/rename paths, and it has no subject noun of its own.
  { pattern: /\bFile exists\b|os error 17\b/i, key: 'users.username_taken' },
  // Wake-on-LAN (`wol.rs`), e.g. "A host named 'nas' already exists".
  // The name may arrive in straight or typographic quotes.
  {
    pattern: /^A host named ['‘“]?([^'’”]+)['’”?]? already exists$/i,
    key: 'settings.wol_name_exists',
    vars: ['label'],
  },
  // Snapshot schedules (`handlers::snapshot_schedules`), e.g.
  // "A schedule for pool 'tank' with prefix 'auto' already exists".
  {
    pattern: /^A schedule for pool '([^']+)' with prefix '([^']*)' already exists$/i,
    key: 'storage.snapshots.schedule_exists',
    vars: ['pool', 'prefix'],
  },
  { pattern: /^Password must be at least 12/i, key: 'users.password_min' },
  { pattern: /^Password cannot exceed/i, key: 'users.password_long' },
  { pattern: /at least one uppercase/i, key: 'users.password_upper' },
  { pattern: /at least one lowercase/i, key: 'users.password_lower' },
  { pattern: /at least one digit/i, key: 'users.password_digit' },
  { pattern: /too common/i, key: 'users.password_too_common' },
  { pattern: /repeat the same character/i, key: 'users.password_repeats' },
  { pattern: /^The current password is incorrect$/i, key: 'account.current_password_wrong' },
  { pattern: /^That password was used recently/i, key: 'account.password_reused' },
  // The profile e-mail is validated server-side (a button-driven save never
  // runs the `type="email"` check).
  { pattern: /^Enter a valid e-mail address/i, key: 'users.email_invalid' },
  // Step-up refusals of `POST /auth/2fa/setup` (`verify` / `disable`) and of
  // the second-factor sign-in step: the backend's `Invalid password` /
  // `Invalid verification code` used to reach a French UI verbatim.
  { pattern: /^Invalid password$/i, key: 'account.current_password_wrong' },
  { pattern: /^Invalid verification code$/i, key: 'account.2fa_code_wrong' },

  // Authentication / session.
  { pattern: /^Invalid username or password$/i, key: 'server.invalid_credentials' },
  { pattern: /too many login attempts/i, key: 'server.too_many_attempts' },
  { pattern: /^Account temporarily locked$/i, key: 'server.account_locked' },
  { pattern: /password change required/i, key: 'server.password_change_required' },
  { pattern: /two-factor authentication required/i, key: 'server.two_factor_required' },
  { pattern: /too many requests from this address/i, key: 'server.rate_limited' },

  // Generic shapes.
  { pattern: /^(.+) is not installed$/i, key: 'server.not_installed', detail: true },
  { pattern: /^(.+) is not available$/i, key: 'server.not_available', detail: true },
  { pattern: /^(File|Item|User|Group|Share|Task|Repository|Job|Machine|Disk) not found$/i, key: 'server.not_found' },
  { pattern: /^Not found$/i, key: 'server.not_found_generic' },
  { pattern: /^Network error$/i, key: 'common.network_error' },
  { pattern: /^Failed to load settings$/i, key: 'settings.load_settings_failed' },

  // Framework refusals normalised by `middleware/api_errors.rs` and the
  // client's status fallback.
  // Docker CLI refusals. The daemon's sentence arrives wrapped in
  // `Failed to remove network: Command failed: Error response from daemon: …
  // \nexit status 1`, so the pattern matches the sentence itself and the
  // wrapper is dropped: a French UI must not print `exit status 1`.
  // Image-reference refusals (`docker.rs::validate_image_reference` and
  // `supply_chain.rs`), surfaced as `Failed to pull image: <sentence>`.
  { pattern: /the image reference must not be empty/i, key: 'server.image_ref_required' },
  { pattern: /the image reference is too long/i, key: 'server.image_ref_too_long' },
  { pattern: /the image reference must not contain spaces/i, key: 'server.image_ref_spaces' },
  { pattern: /the image reference contains an unexpected character/i, key: 'server.image_ref_chars' },
  { pattern: /is not a sha256 digest/i, key: 'server.image_ref_digest' },
  // Registry login refusals (`Registry login failed: Command failed: Error
  // response from daemon: …`): the daemon's English text and the `exit status`
  // tail are dropped, the user reads why the registry could not be used.
  { pattern: /Registry login failed:.*no such host/i, key: 'server.registry_unreachable' },
  { pattern: /Registry login failed:.*(unauthorized|401 Unauthorized)/i, key: 'server.registry_unauthorized' },
  { pattern: /Registry login failed:.*(certificate|x509)/i, key: 'server.registry_tls' },
  { pattern: /Registry login failed:.*(connection refused|timeout)/i, key: 'server.registry_unreachable' },
  { pattern: /is a pre-defined network and cannot be removed/i, key: 'server.network_predefined' },
  { pattern: /has active endpoints/i, key: 'server.network_in_use' },
  // Shares quota capability reasons are data fields rather than envelope
  // errors, so Shares.svelte passes them through this catalogue explicitly.
  {
    pattern: /^the '(.+)' filesystem has no per-directory quota this build can enforce — use ZFS, a Btrfs subvolume, or XFS with prjquota$/i,
    key: 'shares.quota_reason_filesystem',
    vars: ['fs'],
  },
  {
    pattern: /^this share is a plain folder inside a Btrfs subvolume, and a qgroup limit would cap the whole subvolume — every share in it\. Move the share onto its own subvolume to give it a quota$/i,
    key: 'shares.quota_reason_btrfs_plain',
    vars: [],
  },
  {
    pattern: /^the mount does not carry `prjquota`, so XFS cannot cap this folder — remount it with prjquota to use a share quota$/i,
    key: 'shares.quota_reason_xfs_no_prjquota',
    vars: [],
  },
  { pattern: /^Unknown API endpoint\.$/i, key: 'server.unknown_endpoint' },
  { pattern: /^A valid CSRF token is required/i, key: 'server.csrf_required' },
  { pattern: /^The request is not valid\.$/i, key: 'server.invalid_request' },
  { pattern: /^Method not allowed for this endpoint\.$/i, key: 'server.method_not_allowed' },
  { pattern: /^Unsupported content type\.$/i, key: 'server.unsupported_type' },
  { pattern: /^The request is too large\.$/i, key: 'server.too_large' },
  { pattern: /^The server could not complete the request\.$/i, key: 'server.server_error' },
  { pattern: /^Authentication required\.$/i, key: 'server.auth_required' },
  { pattern: /^Please sign in again\.$/i, key: 'server.auth_required' },
  { pattern: /^Invalid folder name/i, key: 'server.invalid_folder_name' },
  { pattern: /^(Share|Group|User|Task|Job|Disk|Repository|File|Item) not found: (.+)$/i, key: 'server.not_found_named' },

  // --- Traffic control (`src/traffic_control.rs::validate`) ---------------
  // The screen is admin-only and its refusals are the only feedback a mistyped
  // rate gets: they used to reach a French UI verbatim ("The limit for 'smb'
  // must be between 0 and 10000000 kbit/s"), seen live on 2026-11-27.
  {
    pattern: /^The limit for '([^']+)' must be between 0 and (\d+) kbit\/s$/i,
    key: 'traffic.err_rate_range',
    vars: ['service', 'max'],
  },
  { pattern: /^('[^']*') is not a valid interface name$/i, key: 'traffic.err_interface_invalid', vars: ['interface'] },
  { pattern: /^The loopback interface cannot be shaped$/i, key: 'traffic.err_loopback' },
  { pattern: /^Too many service limits$/i, key: 'traffic.err_too_many_services' },
  {
    pattern: /^Service '([^']+)' is listed twice$/i,
    key: 'traffic.err_service_twice',
    vars: ['service'],
  },
  { pattern: /^At most (\d+) schedule windows are allowed$/i, key: 'traffic.err_too_many_windows', vars: ['max'] },
  { pattern: /^A schedule window needs at least one day$/i, key: 'traffic.err_window_no_day' },
  { pattern: /^A schedule window day must be 0 \(Monday\) to 6$/i, key: 'traffic.err_window_day' },
  { pattern: /^A schedule window can name at most seven days$/i, key: 'traffic.err_window_days_max' },
  { pattern: /^A schedule time must be between 00:00 and 23:59$/i, key: 'traffic.err_window_time' },
  { pattern: /^A schedule window cannot start and end at the same time$/i, key: 'traffic.err_window_same_time' },
  { pattern: /^No interface is selected$/i, key: 'traffic.err_no_interface' },
  { pattern: /^The policy could not be applied$/i, key: 'traffic.err_apply' },
];

/**
 * Translate one backend sentence. Unknown text is returned unchanged.
 */
export function localizeServerMessage(raw: string | null | undefined): string {
  const text = (raw ?? '').trim();
  if (!text) return '';
  for (const rule of RULES) {
    const match = text.match(rule.pattern);
    if (!match) continue;
    if (rule.vars) {
      const vars: Record<string, string> = {};
      rule.vars.forEach((name, i) => {
        vars[name] = localizeServerMessage(match[i + 1] ?? '');
      });
      return translate(rule.key, vars);
    }
    if (rule.detail) {
      const detail = localizeServerMessage(match[match.length - 1]);
      return translate(rule.key, { detail });
    }
    return translate(rule.key);
  }
  return text;
}

/**
 * One entry of the reachability advisor (`GET /settings/reachability`, see
 * `src/reachability.rs`).
 *
 * The advisor has no request-scoped locale either, but it does not need one:
 * every sentence it can produce names itself with a stable `code`
 * (`tls.cert.expiring`) and carries the values it interpolates (`%days%`,
 * `%port%`, `%host%`…). The card renders `reachability.detail_<code>` /
 * `reachability.fix_<code>` with those values, so a French, German or Spanish
 * admin reads advice, not the English `detail` the API ships. An unknown code
 * (older client, newer server) keeps the server's sentence rather than
 * blanking the advice, which is the same rule as `localizeServerMessage`.
 */
export interface ReachabilityCheck {
  id: string;
  code?: string | null;
  state: 'ok' | 'warn' | 'fail';
  params?: Record<string, string> | null;
  detail: string;
  fix?: string | null;
}

export function localizeReachabilityCheck(check: ReachabilityCheck): {
  detail: string;
  fix: string | null;
} {
  const suffix = (check.code ?? '').replace(/[.-]/g, '_');
  const params = check.params ?? {};
  const detailKey = `reachability.detail_${suffix}`;
  const fixKey = `reachability.fix_${suffix}`;

  const detail = check.code ? translate(detailKey, params) : check.detail;
  let fix = check.fix ?? null;
  if (fix && check.code) {
    const localised = translate(fixKey, params);
    if (localised !== fixKey) fix = localised;
  }
  return {
    detail: detail === detailKey ? check.detail : detail,
    fix,
  };
}

/** Notification bodies written by the background engines (English) mapped to
 *  the four-locale catalogue. Kept separate from RULES because they carry two
 *  named values (a subject and, for failures, a detail). */
const NOTIFICATION_RULES: Array<{ pattern: RegExp; key: string; vars: string[] }> = [
  // Titles, not bodies: the panel rendered these English strings verbatim in a
  // French UI (2026-11-21). `localizeNotificationText` now runs on the title
  // too (stores/notifications.ts) — only these three are mapped so far.
  { pattern: /^HomeVault scheduled task$/, key: 'notifications.scheduled_task_title', vars: [] },
  { pattern: /^Task: (.+)$/, key: 'notifications.task_title', vars: ['name'] },
  { pattern: /^Disk health warning$/, key: 'notifications.disk_health_title', vars: [] },
  { pattern: /^Backup '(.+)' completed$/, key: 'server.backup_completed', vars: ['name'] },
  { pattern: /^Backup '(.+)' failed$/, key: 'server.backup_failed', vars: ['name'] },
  { pattern: /^Backup '(.+)' was cancelled$/, key: 'server.backup_cancelled', vars: ['name'] },
  {
    pattern: /^Scheduled task '(.+)' failed: (.+)$/,
    key: 'server.task_failed',
    vars: ['name', 'detail'],
  },
  {
    pattern: /^Replication job '(.+)' failed: (.+)$/,
    key: 'server.replication_job_failed',
    vars: ['name', 'detail'],
  },
  {
    pattern: /^Destination '(.+)' failed its integrity check: (.+)$/,
    key: 'server.destination_check_failed',
    vars: ['name', 'detail'],
  },
  {
    pattern: /^HomeVault could not snapshot its database: (.+)$/,
    key: 'server.db_snapshot_failed',
    vars: ['detail'],
  },
  // Health alerts (src/health.rs). The engine sends the check's own English
  // sentence as the notification body, so a French, German or Spanish list
  // read "Memory usage high: 76%" until 2026-11-22. Temperatures are matched
  // before the generic "Critical:"/"Warning:" shapes on purpose.
  { pattern: /^Check unavailable: (.+)$/, key: 'health.msg_unavailable', vars: ['detail'] },
  { pattern: /^Authentication store reachable$/i, key: 'health.msg_auth_ok', vars: [] },
  { pattern: /^Storage directory accessible: (.+)$/, key: 'health.msg_storage_ok', vars: ['path'] },
  { pattern: /^Storage directory not found: (.+)$/, key: 'health.msg_storage_missing', vars: ['path'] },
  { pattern: /^Memory usage critical: (\d+)%$/, key: 'health.msg_memory_critical', vars: ['percent'] },
  { pattern: /^Memory usage high: (\d+)%$/, key: 'health.msg_memory_high', vars: ['percent'] },
  { pattern: /^Memory usage normal: (\d+)%$/, key: 'health.msg_memory_normal', vars: ['percent'] },
  { pattern: /^Critical temperatures: (.+)$/, key: 'health.msg_temp_critical', vars: ['list'] },
  { pattern: /^High temperatures: (.+)$/, key: 'health.msg_temp_high', vars: ['list'] },
  { pattern: /^No temperature data available$/i, key: 'health.msg_temp_none', vars: [] },
  { pattern: /^Average: ([\d.]+)C$/, key: 'health.msg_temp_avg', vars: ['value'] },
  { pattern: /^Critical: (.+)$/, key: 'health.msg_disk_critical', vars: ['mounts'] },
  { pattern: /^Warning: (.+)$/, key: 'health.msg_disk_warning', vars: ['mounts'] },
  { pattern: /^All filesystems have sufficient space$/i, key: 'health.msg_disk_ok', vars: [] },
  { pattern: /^mdadm is not reporting array state$/i, key: 'health.msg_mdadm_no_state', vars: [] },
  { pattern: /^Could not query mdadm: (.+)$/, key: 'health.msg_mdadm_failed', vars: ['detail'] },
  { pattern: /^No RAID arrays defined$/i, key: 'health.msg_no_arrays', vars: [] },
  { pattern: /^Failed arrays: (.+)$/, key: 'health.msg_raid_failed', vars: ['list'] },
  { pattern: /^Degraded arrays: (.+)$/, key: 'health.msg_raid_degraded', vars: ['list'] },
  { pattern: /^All (\d+) RAID array\(s\) healthy$/, key: 'health.msg_raid_ok', vars: ['count'] },
  { pattern: /^Unhealthy disks: (.+)$/, key: 'health.msg_smart_unhealthy', vars: ['list'] },
  { pattern: /^No SMART data available$/i, key: 'health.msg_smart_none', vars: [] },
  { pattern: /^All (\d+) disks healthy$/, key: 'health.msg_smart_ok', vars: ['count'] },
  { pattern: /^(\d+) interfaces up, (\d+) down$/, key: 'health.msg_net', vars: ['up', 'down'] },
  { pattern: /^No active network interfaces$/i, key: 'health.msg_net_none', vars: [] },
  { pattern: /^No non-loopback network interfaces$/i, key: 'health.msg_net_loopback', vars: [] },
  { pattern: /^Failed: (.+)$/, key: 'health.msg_services_failed', vars: ['list'] },
  { pattern: /^(\d+) critical services running$/, key: 'health.msg_services_ok', vars: ['count'] },
];

/** Translate a notification title/message produced by a background engine. */
export function localizeNotificationText(raw: string | null | undefined): string {
  const text = (raw ?? '').trim();
  if (!text) return '';

  // Health alerts carry the check *id* rather than a sentence: the engine
  // titles them `Health: disk_space` and says `disk_space: resolved` when the
  // problem clears (src/notification_engine.rs). Both are rendered from the
  // shared label map, so the notification list names the check the way the
  // Health app does.
  const healthTitle = text.match(/^Health: ([\w-]+)$/);
  if (healthTitle) {
    return translate('health.notify_title', { name: healthCheckLabel(healthTitle[1]) });
  }
  const healthResolved = text.match(/^([\w-]+): resolved$/);
  if (healthResolved) {
    return translate('health.notify_resolved', { name: healthCheckLabel(healthResolved[1]) });
  }

  for (const rule of NOTIFICATION_RULES) {
    const match = text.match(rule.pattern);
    if (!match) continue;
    const vars: Record<string, string> = {};
    rule.vars.forEach((name, i) => { vars[name] = match[i + 1]; });
    return translate(rule.key, vars);
  }
  return text;
}
