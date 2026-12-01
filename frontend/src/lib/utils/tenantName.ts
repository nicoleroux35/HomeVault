/* =============================================================================
 * File          : tenantName.ts
 * Author        : Nicolas Le Roux
 * Created       : 25/11/2026
 * Last modified : 25/11/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Client-side check of a backup-destination tenant name.
 *
 *   The name becomes a directory under the receive root and a rest-server
 *   user, so `backup_target::validate_tenant_name` refuses anything that is not
 *   lowercase share-like text. Before this mirror the dialog sent the name
 *   anyway and the API's English refusal ("a tenant name may only contain
 *   letters, digits, '-' and '_'") landed in a French, German or Spanish
 *   screen. Same rules, same order as the server: the dialog now explains the
 *   problem in the reader's language and never sends a name the server will
 *   refuse.
 *
 * Dependencies:
 *   - $lib/stores/i18n
 *
 * Usage:
 *   `const problem = tenantNameError(name); if (problem) { createError = problem; return; }`
 * ============================================================================= */

import { translate } from '$lib/stores/i18n';

/** Mirrors `MAX_TENANT_NAME` in `src/backup_target.rs`. */
export const MAX_TENANT_NAME = 64;

/** The translated reason the name cannot be used, or `null` when it can. */
export function tenantNameError(name: string): string | null {
  const trimmed = name.trim();
  if (!trimmed) return translate('destinations.name_required');
  if ([...trimmed].length > MAX_TENANT_NAME) {
    return translate('destinations.name_too_long', { max: String(MAX_TENANT_NAME) });
  }
  if (trimmed !== trimmed.toLowerCase()) {
    return translate('destinations.name_lowercase');
  }
  if (!/^[a-z0-9_-]+$/.test(trimmed)) {
    return translate('destinations.name_invalid');
  }
  if (trimmed.startsWith('-')) return translate('destinations.name_leading_dash');
  return null;
}