/* =============================================================================
 * File          : healthChecks.ts
 *
 * Description:
 *   The nine health checks `src/health.rs` always runs, mapped from their
 *   snake_case identifier (`disk_space`) to the translated display name
 *   (`health.check_disk_space`).
 *
 *   Shared by the Health app and by the notification centre: the health engine
 *   titles its alerts `Health: <identifier>` (src/notification_engine.rs), so
 *   the same map is what keeps "Health: disk_space" out of a French, German or
 *   Spanish notification list. Keeping one copy is the point — two maps would
 *   drift the moment a check is added.
 *
 * Dependencies:
 *   - $lib/stores/i18n
 * ============================================================================= */

import { translate } from '$lib/stores/i18n';

/** Every check id → its translation key. */
export const HEALTH_CHECK_LABEL_KEYS: Record<string, string> = {
  authentication: 'health.check_authentication',
  storage: 'health.check_storage',
  memory: 'health.check_memory',
  disk_space: 'health.check_disk_space',
  disk_smart: 'health.check_disk_smart',
  raid_arrays: 'health.check_raid_arrays',
  network: 'health.check_network',
  services: 'health.check_services',
  temperatures: 'health.check_temperatures',
};

/**
 * The translated name of a health check.
 *
 * An unknown id is returned unchanged rather than blanked: a server that grew
 * a tenth check must still say which one it is.
 */
export function healthCheckLabel(name: string): string {
  const key = HEALTH_CHECK_LABEL_KEYS[name];
  return key ? translate(key) : name;
}
