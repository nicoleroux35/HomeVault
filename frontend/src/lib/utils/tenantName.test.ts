/**
 * tenantName — the dialog must refuse a name the server would refuse, in the
 * reader's language.
 *
 * `backup_target::validate_tenant_name` is the authority; this mirror keeps the
 * four refusals and their order, so the reason shown matches what the API would
 * have answered — without an English round-trip.
 */
import { beforeEach, describe, expect, it } from 'vitest';
import { translationsStore } from '$lib/stores/i18n';
import { MAX_TENANT_NAME, tenantNameError } from '$lib/utils/tenantName';

const FR: Record<string, string> = {
  'destinations.name_required': "Donnez d'abord un nom à l'ordinateur.",
  'destinations.name_too_long': 'Un nom ne peut pas dépasser %max% caractères.',
  'destinations.name_lowercase': 'Le nom doit être en minuscules.',
  'destinations.name_invalid':
    "Le nom ne peut contenir que des lettres, des chiffres, « - » et « _ » (pas de / ni de chemin).",
  'destinations.name_leading_dash': 'Le nom ne peut pas commencer par « - ».',
};

describe('tenantNameError', () => {
  beforeEach(() => {
    translationsStore.set(FR);
  });

  it('accepts the names the server accepts', () => {
    expect(tenantNameError('family-nas')).toBeNull();
    expect(tenantNameError('nas_2')).toBeNull();
    expect(tenantNameError('  portable-julie  ')).toBeNull();
    expect(tenantNameError('x'.repeat(MAX_TENANT_NAME))).toBeNull();
  });

  it('explains each refusal in the interface language', () => {
    expect(tenantNameError('')).toBe("Donnez d'abord un nom à l'ordinateur.");
    expect(tenantNameError('   ')).toBe("Donnez d'abord un nom à l'ordinateur.");
    expect(tenantNameError('x'.repeat(MAX_TENANT_NAME + 1))).toBe(
      'Un nom ne peut pas dépasser 64 caractères.',
    );
    expect(tenantNameError('Family')).toBe('Le nom doit être en minuscules.');
    expect(tenantNameError('../evil')).toBe(
      "Le nom ne peut contenir que des lettres, des chiffres, « - » et « _ » (pas de / ni de chemin).",
    );
    expect(tenantNameError('-nas')).toBe('Le nom ne peut pas commencer par « - ».');
  });
});