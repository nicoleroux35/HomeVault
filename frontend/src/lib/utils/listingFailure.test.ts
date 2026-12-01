/* =============================================================================
 * File          : listingFailure.test.ts
 * Author        : Nicolas Le Roux
 * Created       : 22/11/2026
 * Last modified : 22/11/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   Unit tests for the Explorer listing-failure classifier.
 *
 * Dependencies:
 *   - vitest
 *
 * Usage:
 *   npx vitest run src/lib/utils/listingFailure.test.ts
 * ============================================================================= */

import { describe, it, expect } from 'vitest';
import { isGoneFailure } from './listingFailure';

// The marker each locale builds from `explorer.path_not_found`
// ("Path not found: %path%" / "Chemin introuvable : %path%" / …), with the
// placeholder removed — that is what the component passes in.
const MARKERS = {
  en: 'Path not found: ',
  fr: 'Chemin introuvable : ',
  de: 'Pfad nicht gefunden: ',
  es: 'Ruta no encontrada: ',
};

describe('isGoneFailure', () => {
  it('recognises the localised "path not found" sentence in every locale', () => {
    for (const [locale, marker] of Object.entries(MARKERS)) {
      // The shape `api.ts` produces: the wrapper plus the translated detail.
      const raw = `Ce dossier n'a pas pu être ouvert : ${marker}/tmp/hv-fx-e2e-gone`;
      expect(isGoneFailure(raw, marker), `${locale} marker must match`).toBe(true);
    }
  });

  it('recognises the operating-system detail that has no catalogue rule', () => {
    // `explorer.io_error` embeds the OS sentence unchanged, so this is the
    // shape a vanished path takes when the wrapper is the IO one.
    expect(
      isGoneFailure(
        "Le système de fichiers a refusé l'opération : No such file or directory (os error 2)",
        MARKERS.fr,
      ),
    ).toBe(true);
    expect(isGoneFailure('IO error: Not a directory (os error 20)', MARKERS.en)).toBe(true);
  });

  it('stays silent on a transient failure', () => {
    for (const raw of [
      '',
      '   ',
      'Internal error: connection reset by peer',
      'Failed to list directory: IO error: Input/output error (os error 5)',
      "Ce dossier n'a pas pu être ouvert : Ressource temporairement indisponible",
    ]) {
      expect(isGoneFailure(raw, MARKERS.fr), `must not classify ${JSON.stringify(raw)}`).toBe(false);
    }
  });

  it('does not match a marker that is not this locale\u2019s', () => {
    // A German sentence carries the German marker; passing the French one must
    // not accidentally match (the catalogue keeps them distinct).
    expect(isGoneFailure('Pfad nicht gefunden: /tmp/x', MARKERS.fr)).toBe(false);
    expect(isGoneFailure('Pfad nicht gefunden: /tmp/x', MARKERS.de)).toBe(true);
  });

  it('tolerates a missing marker argument', () => {
    expect(isGoneFailure('No such file or directory (os error 2)')).toBe(true);
    expect(isGoneFailure('Path not found: /tmp/x')).toBe(false);
  });
});
