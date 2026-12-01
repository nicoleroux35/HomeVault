/**
 * progressMessages — the island's sentences must follow the interface language.
 *
 * The backend streams these as English text (there is no request-scoped
 * locale), so the catalogue is the only place a French, German or Spanish
 * reader gets them translated. Unknown text — restic's own reason — must pass
 * through untouched.
 *
 * The i18n store is seeded by hand (like serverMessages.test.ts): `translate()`
 * returns the key itself when the runtime map has not been fetched, so these
 * tests assert the mapped sentence rather than "something changed".
 */
import { beforeEach, describe, expect, it } from 'vitest';
import { translationsStore } from '$lib/stores/i18n';
import { localizeProgressMessage } from '$lib/utils/progressMessages';

const FR: Record<string, string> = {
  'restic.progress_starting': 'Démarrage de la sauvegarde…',
  'restic.progress_starting_scheduled': 'Démarrage de la sauvegarde planifiée…',
  'restic.progress_files': 'Sauvegarde de %done%/%total% fichiers',
  'restic.progress_scanning': 'Analyse des fichiers…',
  'restic.progress_backup_done': 'Sauvegarde terminée avec succès',
  'restic.progress_scheduled_done': 'Sauvegarde planifiée terminée avec succès',
  'restic.progress_backup_cancelled': 'Sauvegarde annulée',
  'restic.progress_restore_done': 'Restauration terminée avec succès',
  'restic.progress_restore_cancelled': 'Restauration annulée',
  'restic.progress_restoring': 'Restauration du snapshot %id%…',
  'restic.progress_restored': 'Restauré : %path%',
  'restic.progress_check_ok': 'Le dépôt est sain',
  'restic.progress_check_failed': 'Le contrôle du dépôt a trouvé des problèmes',
  'restic.progress_check_cancelled': 'Contrôle annulé',
  'restic.progress_restic_missing': 'La commande restic est introuvable',
  'restic.progress_command_failed': 'La commande restic a échoué : %detail%',
};

const DE: Record<string, string> = {
  'restic.progress_backup_cancelled': 'Sicherung abgebrochen',
  'restic.progress_check_ok': 'Das Repository ist fehlerfrei',
};

describe('localizeProgressMessage', () => {
  beforeEach(() => {
    translationsStore.set(FR);
  });

  it('translates the sentences a manual backup emits', () => {
    expect(localizeProgressMessage('Starting restic backup...')).toBe(
      'Démarrage de la sauvegarde…',
    );
    expect(localizeProgressMessage('Backing up 3/10 files')).toBe(
      'Sauvegarde de 3/10 fichiers',
    );
    expect(localizeProgressMessage('Backing up…')).toBe('Analyse des fichiers…');
    expect(localizeProgressMessage('Restic backup completed successfully')).toBe(
      'Sauvegarde terminée avec succès',
    );
  });

  it('translates the sentences a restore and a check emit', () => {
    expect(
      localizeProgressMessage(
        'restoring snapshot 036e14d6 of [/tmp/data] at 2026-11-25 08:08:33',
      ),
    ).toBe('Restauration du snapshot 036e14d6…');
    expect(
      localizeProgressMessage('restored /tmp/restore/hello.txt with size 15 B'),
    ).toBe('Restauré : /tmp/restore/hello.txt');
    expect(localizeProgressMessage('Restore completed successfully')).toBe(
      'Restauration terminée avec succès',
    );
    expect(localizeProgressMessage('Repository is healthy')).toBe(
      'Le dépôt est sain',
    );
    expect(localizeProgressMessage('Repository check found issues')).toBe(
      'Le contrôle du dépôt a trouvé des problèmes',
    );
  });

  it('follows the active language', () => {
    translationsStore.set(DE);
    expect(localizeProgressMessage('Backup cancelled')).toBe(
      'Sicherung abgebrochen',
    );
    expect(localizeProgressMessage('Repository is healthy')).toBe(
      'Das Repository ist fehlerfrei',
    );
    // A key missing from the active map degrades to the key, never to English.
    expect(localizeProgressMessage('Restic backup completed successfully')).toBe(
      'restic.progress_backup_done',
    );
  });

  it('keeps a technical reason visible instead of dropping it', () => {
    expect(
      localizeProgressMessage('restic exited with status 1: unable to open config'),
    ).toBe('restic exited with status 1: unable to open config');
    expect(localizeProgressMessage('')).toBe('');
  });
});