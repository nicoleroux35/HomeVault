/**
 * serverMessages — the catalogue that turns the backend's English sentences
 * into the reader's language.
 *
 * The Docker rules are the ones this file guards hardest: the API answers in
 * English and the daemon's own wording (`Error response from daemon: … exit
 * status 1`) reaches the same `message` field, so an unmapped refusal is
 * printed verbatim in a French, German or Spanish interface.
 *
 * The i18n store is seeded by hand: `translate()` returns the key itself when
 * the runtime map has not been fetched (which is what a browser would show if
 * a key were missing), so these tests assert the *mapped* sentence, not just
 * "something changed".
 */
import { beforeEach, describe, expect, it } from 'vitest';
import { localizeNotificationText, localizeServerMessage } from '$lib/utils/serverMessages';
import { translationsStore } from '$lib/stores/i18n';

const MESSAGES: Record<string, string> = {
  'server.network_predefined': 'Ce réseau est fourni par Docker et ne peut pas être supprimé.',
  'server.network_in_use': 'Ce réseau est encore utilisé par un conteneur.',
  'server.image_ref_spaces': "Un nom d'image ne peut pas contenir d'espaces.",
  'server.image_ref_required': "Indiquez un nom d'image.",
  'server.image_ref_too_long': "Ce nom d'image est trop long.",
  'server.image_ref_chars': "Un nom d'image ne peut contenir que des lettres.",
  'server.image_ref_digest': 'Le condensat doit être @sha256: suivi de 64 caractères hexadécimaux.',
  'server.registry_unreachable': 'Le registre est injoignable — vérifiez son adresse.',
  'server.registry_unauthorized': 'Le registre a refusé ces identifiants.',
  'server.home_forbidden_root': 'Ce dossier se trouve dans un répertoire système.',
  'server.home_size_too_big': "Cette taille dépasse l'espace libre du disque choisi.",
  'server.home_disk_missing': "Ce disque n'est pas monté sur le serveur.",
  'server.home_no_linux_account': "Ce compte n'a pas de compte Linux sur le serveur.",
  'server.home_setup_failed': "Le compte n'a pas été créé : son dossier personnel n'a pas pu être mis en place.",
  'server.not_installed': "%detail% n'est pas installé sur ce serveur.",
  // Traffic control (2026-11-27).
  'traffic.err_rate_range': 'La limite pour %service% doit être comprise entre 0 et %max% kbit/s.',
  'traffic.err_interface_invalid': "%interface% n'est pas un nom d'interface valide.",
  'traffic.err_loopback': "L'interface de bouclage ne peut pas être lissée.",
  'traffic.err_service_twice': 'Le service %service% est listé deux fois.',
  'traffic.err_too_many_windows': 'Au plus %max% plages horaires sont autorisées.',
  'traffic.err_window_same_time': 'Une plage horaire ne peut pas commencer et finir à la même heure.',
  'traffic.err_window_time': 'Une heure de plage doit être comprise entre 00:00 et 23:59.',
  'traffic.err_apply': "La politique n'a pas pu être appliquée.",
  'traffic.err_no_interface': "Aucune interface réseau n'est sélectionnée.",
  'account.current_password_wrong': 'Le mot de passe actuel est incorrect',
  'account.2fa_code_wrong': "Ce code n'est pas valide.",
  'users.expiry_future': "La date d'expiration doit être dans le futur",
  'vm.memory_increase_needs_stop': "Arrêtez la machine avant d'augmenter sa mémoire.",
  'tasks.validation_command_absolute': "La commande doit être un chemin absolu vers un exécutable (sans shell).",
  'tasks.validation_cron': "Planification invalide — utilisez une expression crontab à 5 champs (ex. 0 3 * * *).",
  'storage.reason_children': 'il a %count% périphérique(s) enfant(s) (partitions, LUKS, LVM…)',
  'storage.reason_mounted': 'il est monté sur « %mount% »',
  'storage.reason_system_disk': 'il héberge le système (système de fichiers racine)',
  'shares.quota_reason_filesystem': 'Le système de fichiers %fs% ne permet pas de quota par dossier dans cette version. Utilisez ZFS, un sous-volume Btrfs dédié ou XFS avec prjquota.',
  'shares.quota_reason_btrfs_plain': 'Ce partage est un dossier ordinaire dans un sous-volume Btrfs ; une limite qgroup plafonnerait tout le sous-volume et donc tous les partages qu\'il contient. Déplacez le partage sur son propre sous-volume.',
  'shares.quota_reason_xfs_no_prjquota': 'Le montage n\'active pas `prjquota` ; XFS ne peut donc pas plafonner ce dossier. Remontez-le avec prjquota pour utiliser un quota de partage.',
  'storage.device_unavailable': '%device% ne peut pas être utilisé : %reason%.',
  'storage.create_failed': "Le disque virtuel n'a pas pu être créé : %detail%",
  'storage.destroy_failed': "Le disque virtuel n'a pas pu être détruit : %detail%",
  'storage.destroy_bad_password': "Ce n'est pas le mot de passe de l'administrateur — le disque n'a pas été touché.",
  'storage.level_already': 'Le disque virtuel est déjà en %level%.',
  'storage.level_raid1_to_raid5_needs_two': "mdadm ne convertit sur place qu'un RAID 1 de 2 disques en RAID 5 ; ce disque virtuel a %count% disques. Créez plutôt un disque virtuel RAID 5 d'au moins 3 disques.",
  'storage.level_needs_members': "%level% exige au moins %min% disques membres ; ce disque virtuel en a %count%. Ajoutez d'abord un disque.",
  'storage.scrub_idle': 'Aucune vérification en cours',
  'storage.not_available': 'Non disponible',
  'storage.snapshots.pool_not_found': 'Pool introuvable : %pool%.',
  'storage.snapshots.run_failed_reason': "L'instantané n'a pas pu s'exécuter : %detail%",
  'storage.grow_failed': "Le disque virtuel n'a pas pu être agrandi : %detail%",
  'storage.level_needs_mdadm': "Le disque virtuel « %name% » n'est pas un ensemble mdadm — seuls les ensembles mdadm peuvent changer de niveau.",
  'storage.vd_not_found': "Le disque virtuel « %name% » n'existe plus.",
  'server.invalid_device': '%detail%',
  'explorer.list_failed': "Ce dossier n'a pas pu être ouvert : %detail%",
  'explorer.path_not_found': 'Chemin introuvable : %path%',
  'explorer.permission_denied_path': 'Accès refusé : %path%',
  'explorer.io_error': "Le système de fichiers a refusé l'opération : %detail%",
  'explorer.rename_failed_detail': "L'élément n'a pas pu être renommé : %detail%",
  'explorer.mkdir_failed_detail': 'Impossible de créer le dossier : %detail%',
  'server.permission_denied': 'Le serveur n\'a pas la permission de faire cela.',
  'server.body_invalid':
    'La demande a été refusée : un champ obligatoire manque ou contient une valeur inattendue. Vérifiez les valeurs saisies.',
  'settings.usb_copy_destination_absolute': 'La destination doit être un chemin absolu.',
  'settings.usb_copy_destination_forbidden': 'La destination ne peut pas se trouver dans %path%.',
  'settings.usb_copy_source_traversal': "Le chemin source ne peut pas contenir '..'.",
  'settings.usb_copy_source_missing': "Le fichier ou le dossier source est introuvable sur l'appareil : %path%.",
  'users.username_taken': 'Ce nom est déjà utilisé.',
  'settings.wol_name_exists': 'Une machine nommée « %label% » existe déjà.',
  'storage.snapshots.schedule_exists':
    'Une planification pour le pool %pool% avec le préfixe %prefix% existe déjà.',
  'users.invalid_username': 'Identifiant invalide.',
  'users.username_required': 'Identifiant requis.',
  'users.username_too_long': 'Identifiant trop long.',
  'cache.cron_invalid': "La planification du mover doit être une expression cron à 5 champs (minute heure jour mois jour de la semaine).",
  'storage.btrfs.path_missing': "Ce répertoire n'existe pas sur le serveur.",
  'destinations.name_taken': 'Un ordinateur nommé « %name% » existe déjà.',
  'destinations.name_required': "Donnez d'abord un nom à l'ordinateur.",
  'destinations.name_too_long': 'Un nom ne peut pas dépasser %max% caractères.',
  'destinations.name_lowercase': 'Le nom doit être en minuscules.',
  'destinations.name_invalid':
    "Le nom ne peut contenir que des lettres, des chiffres, « - » et « _ » (pas de / ni de chemin).",
  'destinations.name_leading_dash': 'Le nom ne peut pas commencer par « - ».',
  'destinations.activate_failed': "L'ordinateur n'a pas pu être activé : %detail%",
  'destinations.activate_no_permission':
    "L'ordinateur n'a pas pu être activé : le serveur n'a pas le droit d'écrire sa configuration (il doit tourner en root).",
  'destinations.save_no_permission':
    "Les réglages n'ont pas pu être appliqués : le serveur n'a pas le droit d'écrire sa configuration (il doit tourner en root).",
  'server.save_settings_failed': "Les réglages n'ont pas pu être enregistrés : %detail%",
  'destinations.rotate_failed': "Le nouveau jeton n'a pas pu être activé : %detail%",
  'restic.check_busy':
    'Le dépôt est occupé : une autre opération restic est en cours. Réessayez dans un instant.',
  'destinations.data_exists': 'Des sauvegardes reçues existent déjà pour « %name% ». Supprimez ces données avant de réutiliser le nom.',
  'destinations.tenant_missing': 'Cet ordinateur n’existe plus.',
  'destinations.verify_failed_detail': 'Le contrôle du dépôt a échoué : %detail%',
  'destinations.purge_failed': 'Les données du dépôt n’ont pas pu être supprimées : %detail%',

  'tasks.validation_timezone': "Fuseau inconnu %detail% — utilisez un nom IANA tel que Europe/Paris.",
  'notifications.scheduled_task_title': "Tâche planifiée HomeVault",
  'notifications.task_title': "Tâche : %name%",
  'users.access_group_load_failed': 'Impossible de charger les droits des groupes',
  'directory.unavailable_login': "L'annuaire est injoignable (%detail%) — connectez-vous avec un compte local",
  'directory.refused': "L'annuaire a refusé la requête : %detail%",
  'health.msg_unavailable': "Vérification indisponible : %detail%",
  'health.msg_auth_ok': "La base des comptes répond",
  'health.msg_storage_ok': "Dossier de stockage accessible : %path%",
  'health.msg_storage_missing': "Dossier de stockage introuvable : %path%",
  'health.msg_memory_normal': "Mémoire normale : %percent%%",
  'health.msg_temp_critical': "Températures critiques : %list%",
  'health.msg_temp_high': "Températures élevées : %list%",
  'health.msg_temp_none': "Aucune donnée de température disponible",
  'health.msg_temp_avg': "Moyenne : %value%C",
  'health.msg_disk_critical': "Critique : %mounts%",
  'health.msg_disk_ok': "Tous les systèmes de fichiers ont assez d'espace",
  'health.msg_mdadm_no_state': "mdadm ne rapporte pas l'état des grappes",
  'health.msg_mdadm_failed': "Impossible d'interroger mdadm : %detail%",
  'health.msg_no_arrays': "Aucune grappe RAID définie",
  'health.msg_raid_failed': "Grappes en échec : %list%",
  'health.msg_raid_degraded': "Grappes dégradées : %list%",
  'health.msg_smart_unhealthy': "Disques en mauvaise santé : %list%",
  'health.msg_smart_none': "Aucune donnée SMART disponible",
  'health.msg_smart_ok': "Les %count% disques sont sains",
  'health.msg_net_none': "Aucune interface réseau active",
  'health.msg_net_loopback': "Aucune interface réseau hors bouclage",
  'health.msg_services_failed': "En échec : %list%",
  'health.msg_services_ok': "%count% services critiques en marche",
  'health.check_authentication': "Comptes",
  'health.check_storage': "Stockage",
  'health.check_disk_smart': "Santé des disques",
  'health.check_services': "Services",
  'health.check_temperatures': "Températures",
  'health.notify_title': 'Santé : %name%',
  'health.notify_resolved': '%name% est revenu à la normale',
  'health.msg_memory_high': 'Mémoire très utilisée : %percent%%',
  'health.msg_memory_critical': 'Mémoire saturée : %percent%%',
  'health.msg_disk_warning': 'Avertissement : %mounts%',
  'health.msg_raid_ok': 'Les %count% grappes RAID sont saines',
  'health.msg_net': '%up% interfaces actives, %down% inactives',
  'health.check_memory': 'Mémoire',
  'health.check_disk_space': 'Espace disque',
  'health.check_raid_arrays': 'Grappes RAID',
  'health.check_network': 'Réseau',
  'directory.err_role': "« %role% » n'est pas un rôle — utilisez « user » ou « admin »",
  'directory.err_mapping_duplicate': 'Le groupe « %group% » est associé deux fois',
  'directory.err_attribute_name': "L'attribut %what% « %name% » n'est pas un nom d'attribut LDAP valide",
  'directory.err_cache_ttl': 'Le cache de recherche peut être conservé %max% secondes au maximum',
  'oidc.err_client_id_required': "L'identifiant client est obligatoire",
  'oidc.err_claim_name': "La revendication %what% « %name% » n'est pas un nom de revendication valide",
  'saml.err_url_required': '%what% est obligatoire',
  'saml.err_url_https': '%what% doit utiliser https://',
  'saml.err_attr_required': "Le nom d'attribut %field% est obligatoire",
  'common.label_login_name': 'nom de connexion',
  'common.label_display_name': 'nom affiché',
  'common.label_email': 'e-mail',
  'common.label_group': 'groupe',
  'common.url_signon': "L'URL de connexion du fournisseur d'identité",
  'common.url_callback': "L'URL de rappel",
};

beforeEach(() => {
  translationsStore.set({ ...MESSAGES });
});

describe('serverMessages — home-folder refusals', () => {
  it('never prints the English detail that names a system path or a size', () => {
    const cases: Array<[string, string]> = [
      [
        "The user was not created: the home folder could not be set up: Home directory cannot be placed under the system directory '/etc'",
        'server.home_forbidden_root',
      ],
      [
        'The user was not created: the home folder could not be set up: Home directory size (838.19 GB) exceeds the free space available on \'/media/x\'',
        'server.home_size_too_big',
      ],
      [
        "The user was not created: the home folder could not be set up: Disk/partition '/home' not found or not mounted",
        'server.home_disk_missing',
      ],
      [
        "'ada' has no Linux account on this host (host account sync is off), so a home folder cannot be created for it",
        'server.home_no_linux_account',
      ],
      [
        'The user was not created: the home folder could not be set up: something nobody mapped',
        'server.home_setup_failed',
      ],
    ];
    for (const [raw, key] of cases) {
      expect(localizeServerMessage(raw), raw).toBe(MESSAGES[key]);
    }
  });
});

describe('serverMessages — Users-pane refusals (2026-11-21)', () => {
  it('maps the expiry refusal instead of printing "Expiry must be in the future"', () => {
    expect(localizeServerMessage('Expiry must be in the future')).toBe(
      MESSAGES['users.expiry_future'],
    );
  });

  it('maps an unreadable group list instead of printing the English shell-out error', () => {
    // `GET /users/{u}/groups` answers 200 + [] for a HomeVault account with no
    // Linux identity; a genuine failure must still read in French.
    expect(localizeServerMessage('Failed to get user groups: User not found: ada')).toBe(
      MESSAGES['users.access_group_load_failed'],
    );
  });
});

describe('serverMessages — backup destination refusals', () => {
  it('localizes duplicate names, retained data and missing tenants', () => {
    expect(localizeServerMessage("A backup tenant named 'laptop' already exists")).toBe(
      'Un ordinateur nommé « laptop » existe déjà.',
    );
    expect(localizeServerMessage('A backup tenant named “laptop” already exists')).toBe(
      'Un ordinateur nommé « laptop » existe déjà.',
    );
    expect(localizeServerMessage('a tenant named “laptop” already exists')).toBe(
      'Un ordinateur nommé « laptop » existe déjà.',
    );
    expect(
      localizeServerMessage("Received backup data already exists for 'laptop'; purge it before reusing the name"),
    ).toBe(MESSAGES['destinations.data_exists'].replace('%name%', 'laptop'));
    expect(localizeServerMessage('That tenant no longer exists')).toBe(
      MESSAGES['destinations.tenant_missing'],
    );
  });

  it('keeps the technical detail in a localized sentence', () => {
    expect(localizeServerMessage('The repository check failed: pack truncated')).toBe(
      'Le contrôle du dépôt a échoué : pack truncated',
    );
    expect(localizeServerMessage('The repository data could not be deleted: permission denied')).toBe(
      "Les données du dépôt n’ont pas pu être supprimées : Le serveur n'a pas la permission de faire cela.",
    );
  });

  it('explains a refused name in the reader’s language', () => {
    expect(localizeServerMessage('a tenant name is required')).toBe(
      MESSAGES['destinations.name_required'],
    );
    expect(localizeServerMessage('a tenant name must be 64 characters or fewer')).toBe(
      'Un nom ne peut pas dépasser 64 caractères.',
    );
    expect(localizeServerMessage('a tenant name must be lowercase')).toBe(
      MESSAGES['destinations.name_lowercase'],
    );
    expect(
      localizeServerMessage(
        "a tenant name may only contain letters, digits, '-' and '_' (no path characters)",
      ),
    ).toBe(MESSAGES['destinations.name_invalid']);
    expect(localizeServerMessage("a tenant name cannot start with '-'")).toBe(
      MESSAGES['destinations.name_leading_dash'],
    );
  });

  it('localizes an activation the host refused, keeping another cause visible', () => {
    // The E2E server runs unprivileged on purpose: adding a computer answers
    // 500 because it cannot rewrite a root-owned config, and that sentence
    // used to land verbatim in a French dialog.
    expect(
      localizeServerMessage(
        'The tenant could not be activated: cannot create the config dir: Permission denied (os error 13)',
      ),
    ).toBe(MESSAGES['destinations.activate_no_permission']);
    expect(
      localizeServerMessage('The tenant could not be activated: systemctl restart failed'),
    ).toBe("L'ordinateur n'a pas pu être activé : systemctl restart failed");
    expect(
      localizeServerMessage('The token could not be activated: htpasswd rewrite failed'),
    ).toBe("Le nouveau jeton n'a pas pu être activé : htpasswd rewrite failed");
    // The settings card sends the same PUT: an unprivileged server answers
    // `Failed to save the settings: cannot create the config dir: …` and the
    // toggle used to print that English sentence under a French card.
    expect(
      localizeServerMessage(
        'Failed to save the settings: cannot create the config dir: Permission denied (os error 13)',
      ),
    ).toBe(MESSAGES['destinations.save_no_permission']);
    expect(localizeServerMessage('Failed to save the settings: unit reload timed out')).toBe(
      "Les réglages n'ont pas pu être enregistrés : unit reload timed out",
    );
  });
});

describe('serverMessages — framework refusals', () => {
  it('localizes the generic body refusal the API answers for a bad value', () => {
    // `middleware::api_errors` rewrites the extractor's message into this
    // sentence. Before the fix it also embedded brotli bytes, so the screen
    // showed binary garbage.
    expect(
      localizeServerMessage(
        'The request body is missing a required field or has the wrong type.',
      ),
    ).toBe(MESSAGES['server.body_invalid']);
    expect(localizeServerMessage('The request is not valid.')).toBe(MESSAGES['server.body_invalid']);
    // A sentence that merely mentions the words is not the generic refusal.
    expect(
      localizeServerMessage('The request body is missing a required field or has the wrong type, port'),
    ).toBe(MESSAGES['server.body_invalid']);
  });
});

describe('serverMessages — Restic check verdict', () => {
  it('tells a busy repository apart from a broken one', () => {
    // `POST /restic/check` answers this fixed sentence when another restic
    // process held the lock past the wait: the check never ran.
    expect(
      localizeServerMessage(
        'The repository is busy: another restic operation is running. Try again in a moment.',
      ),
    ).toBe(MESSAGES['restic.check_busy']);
    expect(localizeServerMessage('The repository is busy: still locked')).toBe(
      'The repository is busy: still locked',
    );
  });
});

describe('serverMessages — notification titles', () => {
  it('translates the scheduled-task titles the backend writes in English', () => {
    expect(localizeNotificationText('HomeVault scheduled task')).toBe(
      MESSAGES['notifications.scheduled_task_title'],
    );
    expect(localizeNotificationText('Task: QA echo')).toBe('Tâche : QA echo');
  });

  it('leaves an unknown title alone instead of blanking it', () => {
    expect(localizeNotificationText('Weekly health report')).toBe('Weekly health report');
  });
});

describe('serverMessages — scheduled-task validation', () => {
  it('maps the command/cron/timezone refusals instead of printing them in English', () => {
    expect(localizeServerMessage('Command must be an absolute path (no shell, no lookup)')).toBe(
      MESSAGES['tasks.validation_command_absolute'],
    );
    expect(
      localizeServerMessage("Invalid cron expression: 0 nope\n  ^\nThe 'Minutes' field does not support using names."),
    ).toBe(MESSAGES['tasks.validation_cron']);
    expect(localizeServerMessage("Unknown timezone 'Nowhere/Land' — use an IANA name such as 'Europe/Paris'")).toBe(
      'Fuseau inconnu Nowhere/Land — utilisez un nom IANA tel que Europe/Paris.',
    );
  });
});

describe('serverMessages — VM refusals', () => {
  it('maps the running-VM memory refusal instead of Incus\' HTTP sentence', () => {
    expect(localizeServerMessage('Stop the machine before increasing its memory.')).toBe(
      MESSAGES['vm.memory_increase_needs_stop'],
    );
  });
});

describe('serverMessages — directory sign-in outages', () => {
  // A directory that is down is not a wrong password (`DirectoryError::
  // Unavailable`), and the panel/login page printed the English sentence
  // verbatim in a French UI. The transport reason is kept as the detail.
  it('maps the directory outage and keeps the transport reason', () => {
    const raw =
      'The directory is unavailable (I/O error: Connection refused (os error 111)) — sign in with a local account';
    expect(localizeServerMessage(raw)).toBe(
      "L'annuaire est injoignable (I/O error: Connection refused (os error 111)) — connectez-vous avec un compte local",
    );
  });

  it('maps a refused request', () => {
    expect(localizeServerMessage('The directory refused the request: invalid filter')).toBe(
      "L'annuaire a refusé la requête : invalid filter",
    );
  });
});

describe('serverMessages — directory sign-in settings refusals', () => {
  // The three provider forms used to print these sentences verbatim in a
  // French UI. The ones carrying a label translate that label too (`%what%`,
  // `%field%`), through the recursion in `localizeServerMessage`.
  it('maps a role that is not a role', () => {
    expect(localizeServerMessage("'viewer' is not a role — use 'user' or 'admin'")).toBe(
      "« viewer » n'est pas un rôle — utilisez « user » ou « admin »",
    );
  });

  it('maps a duplicated group mapping, keeping the group name', () => {
    expect(localizeServerMessage("The group 'vpn' is mapped twice")).toBe(
      'Le groupe « vpn » est associé deux fois',
    );
  });

  it('maps an invalid LDAP attribute and translates the label it names', () => {
    expect(
      localizeServerMessage("The login name attribute 'uid number' is not a valid LDAP attribute name"),
    ).toBe("L'attribut nom de connexion « uid number » n'est pas un nom d'attribut LDAP valide");
  });

  it('maps the lookup-cache bound with its value', () => {
    expect(localizeServerMessage('The lookup cache may be kept for at most 3600 seconds')).toBe(
      'Le cache de recherche peut être conservé 3600 secondes au maximum',
    );
  });

  it('maps the OIDC client-id and claim refusals', () => {
    expect(localizeServerMessage('The client ID is required')).toBe(
      "L'identifiant client est obligatoire",
    );
    expect(
      localizeServerMessage("The display name claim 'name, full' is not a valid claim name"),
    ).toBe("La revendication nom affiché « name, full » n'est pas un nom de revendication valide");
  });

  it('maps the SAML URL and attribute refusals, label included', () => {
    expect(localizeServerMessage('The identity provider sign-on URL is required')).toBe(
      "L'URL de connexion du fournisseur d'identité est obligatoire",
    );
    expect(localizeServerMessage('The callback URL must use https://')).toBe(
      "L'URL de rappel doit utiliser https://",
    );
    expect(localizeServerMessage('The display-name attribute name is required')).toBe(
      "Le nom d'attribut nom affiché est obligatoire",
    );
  });
});

describe('serverMessages — account step-up refusals', () => {
  // `POST /auth/2fa/setup` (`verify` / `disable`) and the second-factor
  // sign-in step answer these two sentences; a French UI used to print them
  // verbatim.
  it('maps a wrong confirmation password', () => {
    expect(localizeServerMessage('Invalid password')).toBe(MESSAGES['account.current_password_wrong']);
  });

  it('maps a wrong authenticator code', () => {
    expect(localizeServerMessage('Invalid verification code')).toBe(MESSAGES['account.2fa_code_wrong']);
  });
});

describe('serverMessages — Docker refusals', () => {
  it('maps a predefined-network refusal to the translated sentence', () => {
    const raw =
      'Failed to remove network: Command failed: Error response from daemon: none is a pre-defined network and cannot be removed\nexit status 1';
    expect(localizeServerMessage(raw)).toBe(MESSAGES['server.network_predefined']);
  });

  it('maps a network that is still in use', () => {
    const raw =
      'Failed to remove network: Command failed: Error response from daemon: error while removing network: network penpot_penpot has active endpoints\nexit status 1';
    expect(localizeServerMessage(raw)).toBe(MESSAGES['server.network_in_use']);
  });

  it('maps every image-reference refusal the pull dialog can produce', () => {
    const cases: Array<[string, string]> = [
      ['the image reference must not contain spaces', 'server.image_ref_spaces'],
      ['the image reference must not be empty', 'server.image_ref_required'],
      ['the image reference is too long', 'server.image_ref_too_long'],
      ['the image reference contains an unexpected character', 'server.image_ref_chars'],
      [
        "'nope' is not a sha256 digest; use '@sha256:<64 hex characters>'",
        'server.image_ref_digest',
      ],
    ];
    for (const [sentence, key] of cases) {
      expect(localizeServerMessage(`Failed to pull image: ${sentence}`), sentence).toBe(
        MESSAGES[key],
      );
    }
  });

  it('maps the registry login refusals', () => {
    const unreachable =
      'Registry login failed: Command failed: Error response from daemon: Get "https://registry.invalid/v2/": dial tcp: lookup registry.invalid: no such host\nexit status 1';
    expect(localizeServerMessage(unreachable)).toBe(MESSAGES['server.registry_unreachable']);

    const refused =
      'Registry login failed: Command failed: Error response from daemon: login attempt to https://reg.example/v2/ failed with status: 401 Unauthorized\nexit status 1';
    expect(localizeServerMessage(refused)).toBe(MESSAGES['server.registry_unauthorized']);
  });

  it('leaves an unknown sentence alone instead of blanking it', () => {
    const raw = 'Something the catalogue has never seen';
    expect(localizeServerMessage(raw)).toBe(raw);
  });
});

describe('serverMessages — health alert notifications', () => {
  // The health engine titles its alerts `Health: <id>` and sends the check's
  // own English sentence as the body (src/health.rs, notification_engine.rs).
  it('names the check in the title, from the id the engine sends', () => {
    expect(localizeNotificationText('Health: disk_space')).toBe('Santé : Espace disque');
  });

  it('says a cleared problem is back to normal, by name', () => {
    expect(localizeNotificationText('memory: resolved')).toBe('Mémoire est revenu à la normale');
  });

  it('maps the memory thresholds with their percentage', () => {
    expect(localizeNotificationText('Memory usage high: 76%')).toBe(
      'Mémoire très utilisée : 76%',
    );
    expect(localizeNotificationText('Memory usage critical: 95%')).toBe('Mémoire saturée : 95%');
  });

  it('maps the disk list and the RAID summary', () => {
    expect(localizeNotificationText('Warning: /mnt (85%)')).toBe('Avertissement : /mnt (85%)');
    expect(localizeNotificationText('All 2 RAID array(s) healthy')).toBe(
      'Les 2 grappes RAID sont saines',
    );
  });

  it('maps the interface counts', () => {
    expect(localizeNotificationText('3 interfaces up, 1 down')).toBe(
      '3 interfaces actives, 1 inactives',
    );
  });

  // Every shape `src/health.rs` can put in a notification body, pinned to its
  // French sentence: a change of wording on the server silently stops matching
  // a rule, and this table is what makes that visible.
  it('maps every health message shape the engine can send', () => {
    const cases: Array<[string, string]> = [
      ['Authentication store reachable', 'La base des comptes répond'],
      ['Storage directory accessible: /var/lib/homevault', 'Dossier de stockage accessible : /var/lib/homevault'],
      ['Storage directory not found: /mnt/data', 'Dossier de stockage introuvable : /mnt/data'],
      ['Memory usage normal: 40%', 'Mémoire normale : 40%'],
      ['Critical: / (96%)', 'Critique : / (96%)'],
      ['All filesystems have sufficient space', "Tous les systèmes de fichiers ont assez d'espace"],
      ['mdadm is not reporting array state', "mdadm ne rapporte pas l'état des grappes"],
      ['Could not query mdadm: exit status 1', "Impossible d'interroger mdadm : exit status 1"],
      ['No RAID arrays defined', 'Aucune grappe RAID définie'],
      ['Failed arrays: /dev/sdb (faulty)', 'Grappes en échec : /dev/sdb (faulty)'],
      ['Degraded arrays: /dev/sdc (degraded)', 'Grappes dégradées : /dev/sdc (degraded)'],
      ['Unhealthy disks: sda', 'Disques en mauvaise santé : sda'],
      ['No SMART data available', 'Aucune donnée SMART disponible'],
      ['All 3 disks healthy', 'Les 3 disques sont sains'],
      ['No active network interfaces', 'Aucune interface réseau active'],
      ['No non-loopback network interfaces', 'Aucune interface réseau hors bouclage'],
      ['Failed: smbd, nfs-server', 'En échec : smbd, nfs-server'],
      ['5 critical services running', '5 services critiques en marche'],
      ['Critical temperatures: [95.0]', 'Températures critiques : [95.0]'],
      ['High temperatures: [85.0]', 'Températures élevées : [85.0]'],
      ['No temperature data available', 'Aucune donnée de température disponible'],
      ['Average: 42.5C', 'Moyenne : 42.5C'],
      ['Check unavailable: permission denied', 'Vérification indisponible : permission denied'],
    ];
    for (const [raw, expected] of cases) {
      expect(localizeNotificationText(raw), raw).toBe(expected);
    }
  });
});
describe('serverMessages — Shares quota capability reasons', () => {
  it('localizes the unsupported-filesystem reason and keeps the filesystem name', () => {
    expect(
      localizeServerMessage(
        "the 'ext4' filesystem has no per-directory quota this build can enforce — use ZFS, a Btrfs subvolume, or XFS with prjquota",
      ),
    ).toBe(MESSAGES['shares.quota_reason_filesystem'].replace('%fs%', 'ext4'));
  });

  it('localizes the plain-Btrfs-folder and missing-prjquota reasons', () => {
    expect(
      localizeServerMessage(
        'this share is a plain folder inside a Btrfs subvolume, and a qgroup limit would cap the whole subvolume — every share in it. Move the share onto its own subvolume to give it a quota',
      ),
    ).toBe(MESSAGES['shares.quota_reason_btrfs_plain']);
    expect(
      localizeServerMessage(
        'the mount does not carry `prjquota`, so XFS cannot cap this folder — remount it with prjquota to use a share quota',
      ),
    ).toBe(MESSAGES['shares.quota_reason_xfs_no_prjquota']);
  });
});

describe('serverMessages — Storage & RAID (2026-11-22)', () => {
  // These sentences reached a French screen verbatim: the RAID wizard's "in
  // use" rows, the Storage destroy confirmation, and the level-change dialog's
  // refusal list (which is served as data, not as a message).
  it('maps a refused device and its reason, through the nested sentences', () => {
    expect(
      localizeServerMessage(
        'Failed to create virtual disk: Device /dev/sda is not available — it has 1 child device (partitions, LUKS, LVM…)',
      ),
    ).toBe(
      "Le disque virtuel n'a pas pu être créé : /dev/sda ne peut pas être utilisé : il a 1 périphérique(s) enfant(s) (partitions, LUKS, LVM…).",
    );
    expect(
      localizeServerMessage(
        'Failed to create virtual disk: Device /dev/sdb is not available — it is mounted at \'/media/usb\'',
      ),
    ).toBe(
      "Le disque virtuel n'a pas pu être créé : /dev/sdb ne peut pas être utilisé : il est monté sur « /media/usb ».",
    );
  });

  it('maps the destroy refusal that names the wrong password', () => {
    expect(localizeServerMessage('Password confirmation failed — the disk was not touched')).toBe(
      MESSAGES['storage.destroy_bad_password'],
    );
  });

  it('maps the destroy failure wrapper and keeps the tool detail', () => {
    const raw =
      "Failed to destroy virtual disk: Command 'umount /dev/md/hvtest1' failed: Unmount — umount: /dev/md/hvtest1: not mounted.";
    const localized = localizeServerMessage(raw);
    expect(localized.startsWith("Le disque virtuel n'a pas pu être détruit : ")).toBe(true);
    // The tool's own last line stays readable: it is the diagnosable part.
    expect(localized).toContain('not mounted');
  });

  it('maps the level-change refusals the dialog lists', () => {
    expect(localizeServerMessage('The array is already RAID 5')).toBe(
      'Le disque virtuel est déjà en RAID 5.',
    );
    expect(
      localizeServerMessage(
        'mdadm only converts a 2-disk RAID 1 to RAID 5 in place; this array has 3 member disks — create a RAID 5 virtual disk with at least 3 disks instead',
      ),
    ).toBe(MESSAGES['storage.level_raid1_to_raid5_needs_two'].replace('%count%', '3'));
    expect(
      localizeServerMessage(
        'RAID 6 needs at least 4 member disks; this array has 3 — add a disk first (Add disk)',
      ),
    ).toBe(
      "RAID 6 exige au moins 4 disques membres ; ce disque virtuel en a 3. Ajoutez d'abord un disque.",
    );
  });

  it('maps the consistency-check status words', () => {
    expect(localizeServerMessage('No scrub in progress')).toBe(MESSAGES['storage.scrub_idle']);
    expect(localizeServerMessage('Not available')).toBe(MESSAGES['storage.not_available']);
  });

  it('maps a snapshot schedule pointed at a missing pool', () => {
    // The Instants tab printed the engine's English sentence on the card.
    expect(localizeServerMessage('Pool not found: nosuchpool')).toBe(
      'Pool introuvable : nosuchpool.',
    );
  });

  it('maps "run now" failing on that schedule', () => {
    expect(localizeServerMessage('Schedule run failed: Pool not found: nostore')).toBe(
      "L'instantané n'a pas pu s'exécuter : Pool introuvable : nostore.",
    );
  });

  it('maps the grow / level-change wrappers and their own refusals', () => {
    expect(
      localizeServerMessage(
        "Failed to grow virtual disk: Invalid device: Device /dev/sdc is not available — it is mounted at '/media/usb'",
      ),
    ).toBe(
      "Le disque virtuel n'a pas pu être agrandi : /dev/sdc ne peut pas être utilisé : il est monté sur « /media/usb ».",
    );
    expect(
      localizeServerMessage(
        "Virtual disk 'hv1' is not an mdadm array — only mdadm arrays can change RAID level",
      ),
    ).toBe(
      "Le disque virtuel « hv1 » n'est pas un ensemble mdadm — seuls les ensembles mdadm peuvent changer de niveau.",
    );
    expect(localizeServerMessage("Virtual disk 'gone' not found")).toBe(
      "Le disque virtuel « gone » n'existe plus.",
    );
  });

  it('maps the Explorer error banner and refusals', () => {
    // Found live: clicking a stale "Recent" folder printed the handler's
    // English wrapper, then the BrowserError detail, inside a French screen.
    expect(
      localizeServerMessage(
        'Failed to list directory: Path not found: /tmp/hv-fx-e2e-mws0yfmm',
      ),
    ).toBe(
      "Ce dossier n'a pas pu être ouvert : Chemin introuvable : /tmp/hv-fx-e2e-mws0yfmm",
    );
    expect(
      localizeServerMessage('Failed to list directory: Permission denied: /home/homevault'),
    ).toBe(
      "Ce dossier n'a pas pu être ouvert : Accès refusé : /home/homevault",
    );
    // A rename whose destination cannot be reached used to read
    // "IO error: No such file or directory (os error 2)".
    expect(
      localizeServerMessage('Failed to rename item: IO error: No such file or directory (os error 2)'),
    ).toBe(
      "L'élément n'a pas pu être renommé : Le système de fichiers a refusé l'opération : No such file or directory (os error 2)",
    );
    expect(
      localizeServerMessage('Failed to create directory: IO error: Permission denied (os error 13)'),
    ).toBe(MESSAGES['server.permission_denied']);
    expect(
      localizeServerMessage('Failed to create directory: IO error: File exists (os error 17)'),
    ).toBe('Impossible de créer le dossier : Le système de fichiers a refusé l\'opération : Ce nom est déjà utilisé.');
    // The OS-level reason must win over the per-action rules for every
    // Explorer mutation, not only for mkdir: the generic `rename` rule used
    // to match first and left the refusal in English.
    expect(
      localizeServerMessage('Failed to rename item: IO error: Permission denied (os error 13)'),
    ).toBe(MESSAGES['server.permission_denied']);
    expect(
      localizeServerMessage('Failed to delete item: IO error: Permission denied (os error 13)'),
    ).toBe(MESSAGES['server.permission_denied']);
  });

  it('maps the Disk Cache Tier refusals the Cache tab shows', () => {
    expect(
      localizeServerMessage(
        'Mover schedule must be a 5-field cron expression (min hour day-of-month month day-of-week)',
      ),
    ).toBe(MESSAGES['cache.cron_invalid']);
    expect(localizeServerMessage('The policy path must be an existing directory')).toBe(
      MESSAGES['storage.btrfs.path_missing'],
    );
  });

  it('maps USB Copy profile validation into the reader language', () => {
    expect(localizeServerMessage('destination must be an absolute path')).toBe(
      MESSAGES['settings.usb_copy_destination_absolute'],
    );
    expect(localizeServerMessage('destination cannot be in /etc')).toBe(
      MESSAGES['settings.usb_copy_destination_forbidden'].replace('%path%', '/etc'),
    );
    expect(localizeServerMessage("source path cannot contain '..'")).toBe(
      MESSAGES['settings.usb_copy_source_traversal'],
    );
    expect(localizeServerMessage('source path does not exist: "/DCIM"')).toBe(
      MESSAGES['settings.usb_copy_source_missing'].replace('%path%', '"/DCIM"'),
    );
  });
});

/**
 * Traffic control (2026-11-27). Its refusals were reaching a French UI
 * verbatim — seen live as "The limit for 'smb' must be between 0 and 10000000
 * kbit/s" next to a French status card — because `serverMessages.ts` had no
 * rule for any of them.
 */
describe('serverMessages — traffic control refusals', () => {
  it('maps the rate bounds, naming the service and the maximum', () => {
    expect(
      localizeServerMessage("The limit for 'smb' must be between 0 and 10000000 kbit/s"),
    ).toBe(
      MESSAGES['traffic.err_rate_range']
        .replace('%service%', 'smb')
        .replace('%max%', '10000000'),
    );
  });

  it('maps the interface, schedule and service refusals', () => {
    expect(localizeServerMessage("'bad iface' is not a valid interface name")).toBe(
      MESSAGES['traffic.err_interface_invalid'].replace('%interface%', "'bad iface'"),
    );
    expect(localizeServerMessage('The loopback interface cannot be shaped')).toBe(
      MESSAGES['traffic.err_loopback'],
    );
    expect(localizeServerMessage("Service 'nfs' is listed twice")).toBe(
      MESSAGES['traffic.err_service_twice'].replace('%service%', 'nfs'),
    );
    expect(localizeServerMessage('At most 8 schedule windows are allowed')).toBe(
      MESSAGES['traffic.err_too_many_windows'].replace('%max%', '8'),
    );
    expect(
      localizeServerMessage('A schedule window cannot start and end at the same time'),
    ).toBe(MESSAGES['traffic.err_window_same_time']);
    expect(localizeServerMessage('A schedule time must be between 00:00 and 23:59')).toBe(
      MESSAGES['traffic.err_window_time'],
    );
  });

  it('maps the apply refusals the screen shows in its status card', () => {
    // "The `tc` tool is not installed" is caught by the generic
    // `… is not installed` rule, which already localises it.
    expect(localizeServerMessage('The `tc` tool is not installed')).toBe(
      MESSAGES['server.not_installed'].replace('%detail%', 'The `tc` tool'),
    );
    expect(localizeServerMessage('The policy could not be applied')).toBe(
      MESSAGES['traffic.err_apply'],
    );
    expect(localizeServerMessage('No interface is selected')).toBe(
      MESSAGES['traffic.err_no_interface'],
    );
  });
});

describe('serverMessages — a duplicate is named by its own subject', () => {
  /**
   * The bug this pins (live, 2026-11-29): the account rule was bare
   * `/exists|already taken/`, so **any** refusal containing "exists" became
   * "That username is already taken." A Wake-on-LAN duplicate and a snapshot
   * schedule duplicate both read as a username problem — in every locale.
   */
  it('localizes a Wake-on-LAN duplicate as a machine, never a username', () => {
    expect(localizeServerMessage("A host named 'nas' already exists")).toBe(
      MESSAGES['settings.wol_name_exists'].replace('%label%', 'nas'),
    );
    // The name may arrive in typographic quotes too.
    expect(localizeServerMessage('A host named ‘nas’ already exists')).toBe(
      MESSAGES['settings.wol_name_exists'].replace('%label%', 'nas'),
    );
  });

  it('localizes a snapshot-schedule duplicate with its pool and prefix', () => {
    expect(
      localizeServerMessage("A schedule for pool 'tank' with prefix 'auto' already exists"),
    ).toBe(
      MESSAGES['storage.snapshots.schedule_exists']
        .replace('%pool%', 'tank')
        .replace('%prefix%', 'auto'),
    );
  });

  it('still maps every real account duplicate', () => {
    // The anchored rule must keep working for the sentences it was written for.
    for (const sentence of [
      'Username already exists',
      'That username is already taken.',
      'User already exists',
      'An account with this name already exists',
    ]) {
      expect(localizeServerMessage(sentence), sentence).toBe(
        MESSAGES['users.username_taken'],
      );
    }
  });
});
