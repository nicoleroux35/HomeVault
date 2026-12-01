<!-- ========================================================================
     File          : Login.svelte
     Author        : Nicolas Le Roux
     Created       : 28/09/2026
     Last modified : 21/10/2026 by Nicolas Le Roux
     Version       : 1.0.0

     Description:
     The login screen: credentials + optional 2FA step, remember-me,
     recovery-code entry point, and admin-only enforcement (a valid
     non-admin login is rejected with an explanatory error).

     Dependencies:
       - svelte (>= 5), stores (auth, appGate, i18n), theme primitives

     Usage:
     Rendered by App.svelte when the app gate is on 'login'; also the
     redirect target of the app-proxy auth entry.
     ======================================================================== -->
<script lang="ts">
  import { onMount, onDestroy, tick } from 'svelte';
  import { api } from '$lib/services/api';
  import { authStore } from '$lib/stores/auth';
  import { passkeySupported } from '$lib/stores/passkey';
  import { appGate } from '$lib/stores/appGate';
  import { t as i18nT, translations, languageStore } from '$lib/stores/i18n';
  import { IconAlertTriangle, IconArrowLeft, IconEye, IconEyeOff, IconFingerprint, IconLock, IconLogin, IconRefresh, IconShieldCheckered, IconUser, IconWifiOff } from '$lib/icons/lucide';
  import { Modal, Button } from '$lib/components/theme';
  import { Checkbox } from '$lib/components/ui/checkbox/index.js';
  import { Switch } from '$lib/components/ui/switch/index.js';
  import { cn } from '$lib/utils.js';

  let username = '';
  let password = '';
  let showPassword = false;
  let rememberMe = false;
  let rememberDevice = false;
  let totpCode = '';
  let codeDigits: string[] = ['', '', '', '', '', ''];
  let codeInputs: HTMLInputElement[] = [];
  let isLoading = false;
  let requires2fa = false;
  // Set by the app gate (`App.svelte`): the server is unreachable, so no setup
  // status could be read (drives the connection-error screen).
  export let connectionError = false;
  // Set by the app gate on the hardware-change recovery route: an admin already
  // exists but the recorded fingerprint changed, so signing in once confirms
  // the new hardware (step-up authentication) instead of dead-ending on the
  // Setup Wizard.
  export let recoveryMode = false;
  // Set by the app gate on the forced password-change route (`must_change_password`,
  // migration 049): the signed-in session holds an admin-chosen password, and
  // the only thing it may do — client-side like server-side — is set a new
  // one. The gateway shell (wallpaper, clock, card) is reused; the form below
  // is the change flow.
  export let passwordChangeMode = false;
  // Real server version + TLS indicator for the card footer. The version comes
  // from the public `/api/settings/public` endpoint (no auth needed on the
  // login screen); TLS is detected by the transport (HTTPS = built-in TLS or a
  // TLS-terminating reverse proxy).
  let serverVersion = '';
  $: tlsActive = typeof window !== 'undefined' && window.location.protocol === 'https:';

  // Gateway motion (approved mock): the card shakes on a failed attempt and shrinks
  // + fades out while a successful login unlocks toward the desktop.
  let shaking = false;
  let unlocking = false;

  // TOTP countdown ring (RFC 6238 30 s step — mirrors the 2FA step).
  const TOTP_R = 12;
  const TOTP_CIRC = 2 * Math.PI * TOTP_R;
  let totpProgress = 1;
  let totpRemaining = 30;
  let totpPulse = false;

  let showErrorModal = false;
  let errorModalMessage = '';
  // Inline field error (the approved mock shows it under the fields) — shown
  // alongside the modal so the E2E error flow stays intact.
  let inlineError = '';
  // Single sign-on: the server is the only place that knows whether an
  // integration is on, so the buttons are drawn from `/auth/methods` rather
  // than from anything the browser guesses. Each label is the text an
  // administrator configured ("Sign in with Authentik"), shown as-is.
  // Two providers can be on at once (OpenID Connect and SAML), so this is a
  // list, not a boolean — and `ssoBusy` names the one in flight so only that
  // button shows the spinner.
  type SsoProvider = { id: 'oidc' | 'saml'; label: string };
  let ssoProviders: SsoProvider[] = [];
  let ssoBusy: 'oidc' | 'saml' | null = null;
  // Plain-HTTP warning: the password travels in the clear and the browser gives
  // no hint. Loopback is exempt — nothing leaves the machine there.
  let insecureConnection = false;
  // The element that had focus when the error modal opened. The modal moves
  // focus into itself; on close we must put it back where the user was
  // (WCAG 2.4.3 / the project's overlay invariant), not drop it on <body>.
  let errorModalTrigger: HTMLElement | null = null;

  // The login screen's own wording historically lives in the bundled seed
  // dictionary below (`translations`), while newer keys — passkeys, single
  // sign-on — exist only in the TOML files the server flattens into the map
  // every other screen reads. Ask the server map first, then the seed, so
  // neither source can render a raw `login.*` key on the sign-in card.
  $: t = (key: string) => {
    const fromServer = $i18nT(key);
    if (fromServer !== key) return fromServer;
    return (
      (translations as any)?.[$languageStore]?.[key] ??
      (translations as any)?.en?.[key] ??
      key
    );
  };

  $: totpCode = codeDigits.join('');

  $: stepLabel = unlocking
    ? t('login.authenticated')
    : showForgotPassword
      ? t('login.forgot_heading')
      : passwordChangeMode
        ? t('login.pwchange_heading')
        : requires2fa
          ? t('login.2fa_heading')
          : t('login.secure_signin');

  $: timerColorClass =
    totpRemaining <= 5
      ? 'stroke-[var(--hv-login-timer-danger)] text-[var(--hv-login-timer-danger)]'
      : totpRemaining <= 10
        ? 'stroke-[var(--hv-login-timer-warn)] text-[var(--hv-login-timer-warn)]'
        : 'stroke-[var(--hv-login-timer-ok)] text-[var(--hv-login-timer-ok)]';

  // base.css ships unlayered global `input { width:100%; border; background;
  // padding; … }` rules that would otherwise beat Tailwind's layered
  // utilities, so every form field carries the trailing `!` important
  // modifier. The field look lives on the wrapper; the inner input is
  // transparent and borderless, the focus ring lives on the wrapper.
  const textInputClass =
    'min-w-0 flex-1 p-0! border-none! bg-transparent! text-[var(--hv-shell-text-strong)] caret-[var(--hv-login-accent)] outline-none placeholder:text-[var(--hv-login-muted)]! focus:shadow-none! disabled:bg-transparent!';
  // The field box grows with the type it contains (min-h-11 = the 44px touch
  // floor, not a cap). A fixed `h-11` clipped the 16.25px text a 1.25×
  // reader-size produces on touch pointers (HIG Layout → Adaptability,
  // ROADMAP 34.1) — the box must be a floor, never a ceiling.
  const fieldWrapperClass =
    'flex min-h-11 items-center gap-2 rounded-md border border-[var(--hv-login-field-border)] bg-[var(--hv-login-field-bg)] px-3 py-2 text-c-base focus-within:border-[var(--hv-login-accent)] focus-within:shadow-[0_0_0_3px_var(--hv-login-accent-ring)]';
  const ctaClass =
    'bg-[image:var(--hv-login-btn-grad)]! rounded-md! shadow-[var(--hv-login-btn-shadow)] hover:brightness-105 active:scale-[0.98] disabled:opacity-60 disabled:shadow-none';
  // Card header — one definition shared by all four login modes so the logo,
  // title and subtitle keep the same type steps and spacing everywhere.
  // The gaps and padding come from the spacing scale / card-padding roles in
  // tokens.css (16px logo → title, 4px title → subtitle, 32/24px card padding),
  // never from ad-hoc utilities. The `!` on the heading and paragraph keeps
  // base.css's unlayered `h1` size and `p` margin from winning.
  const brandHeaderClass =
    'px-[var(--hv-card-padding)] pt-[var(--hv-card-padding)] pb-[var(--hv-space-6)] text-center max-[480px]:px-[var(--hv-card-padding-sm)] max-[480px]:pt-[var(--hv-card-padding-sm)] max-[480px]:pb-[var(--hv-space-5)]';
  const brandLogoClass =
    'mx-auto mb-[var(--hv-space-4)] grid h-14 w-14 place-items-center rounded-2xl bg-[image:var(--hv-login-logo-grad)] shadow-[var(--hv-login-logo-shadow)]';
  const brandTitleClass =
    'm-0! text-t-title-1! font-semibold! leading-[1.1]! tracking-[-0.015em]! text-[var(--hv-shell-text-strong)]';
  const brandSubtitleClass =
    'mb-0! mt-[var(--hv-space-1)]! text-t-body! text-[var(--hv-login-muted)]';
  // Secondary CTA (passkey + SSO): one full-width box so every sign-in option
  // lines up with the primary button above it, at every card width.
  const secondaryActionClass =
    'flex h-11 w-full cursor-pointer items-center justify-center gap-2 rounded-lg border border-[var(--hv-login-hairline)] bg-transparent px-4 text-t-body font-medium text-[var(--hv-shell-text-2)] transition-colors hover:text-[var(--hv-shell-text-strong)] disabled:opacity-60';

  let clock = '';
  let dateLabel = '';
  let clockTimer: ReturnType<typeof setInterval>;

  function updateClock() {
    const now = new Date();
    clock = now.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', hour12: false });
    dateLabel = now.toLocaleDateString([], { weekday: 'long', day: 'numeric', month: 'long', year: 'numeric' });
    const s = now.getSeconds() % 30;
    totpProgress = 1 - s / 30;
    totpRemaining = Math.round(totpProgress * 30);
    totpPulse = s === 0;
  }

  function shake() {
    shaking = true;
    setTimeout(() => (shaking = false), 500);
  }

  function gotoDesktop() {
    // The app-proxy auth flow lands here as `/login?next=/app-auth?app=…`:
    // after sign-in, finish that round-trip instead of dead-dropping on the
    // desktop. This must be a full (non-SPA) navigation — `/app-auth` is a
    // server endpoint that mints the app-session cookie and bounces to the
    // app's proxy port. Same-origin paths only: an absolute or
    // scheme-relative `next` would be an open redirect in.
    const requested = new URLSearchParams(window.location.search).get('next') || '';
    const safeSameOrigin =
      requested.startsWith('/') && !requested.startsWith('//') && !requested.includes('\\');
    if (safeSameOrigin) {
      window.location.href = requested;
      return;
    }
    // Let the gate take over — it re-renders the desktop and syncs the URL.
    appGate.enterApp();
    window.history.pushState({}, '', '/desktop');
    window.dispatchEvent(new PopStateEvent('popstate'));
  }

  // The connection-error screen's retry: re-run the whole gate (setup status
  // + session), not just this component's view of it.
  function retryConnection() {
    appGate.refresh();
  }

  // ------------------------------------------------------------------
  // Single sign-on
  // ------------------------------------------------------------------

  /// One sentence per failure code the callback leaves in the URL. The server
  /// never sends free-form text there: a short code keeps the URL clean and
  /// lets the wording follow the reader's chosen language.
  const SSO_ERROR_KEYS: Record<string, string> = {
    state: 'login.sso_error_state',
    expired: 'login.sso_error_expired',
    denied: 'login.sso_error_denied',
    disabled: 'login.sso_error_disabled',
    unavailable: 'login.sso_error_unavailable',
    refused: 'login.sso_error_refused',
    claim: 'login.sso_error_claim',
    account: 'login.sso_error_account',
    account_disabled: 'login.sso_error_account_disabled',
    session: 'login.sso_error_session',
  };

  function ssoErrorText(code: string): string {
    return t(SSO_ERROR_KEYS[code] || 'login.sso_error_generic');
  }

  /**
   * Consume what a round-trip through the identity provider left behind.
   *
   * The ticket is a credential for exactly one exchange, so it is removed from
   * the URL *before* the exchange starts: a reload or a back button must not
   * find it again. The query is preserved so the app-proxy flow
   * (`/login?next=/app-auth…`) still finishes its round-trip afterwards.
   */
  function consumeSsoReturn() {
    if (typeof window === 'undefined') return;
    const params = new URLSearchParams(window.location.search);
    const failure = params.get('sso_error');
    if (failure) {
      params.delete('sso_error');
      const query = params.toString();
      window.history.replaceState({}, '', '/login' + (query ? `?${query}` : ''));
      inlineError = ssoErrorText(failure);
      return;
    }
    const hash = window.location.hash || '';
    if (!hash.startsWith('#sso=')) return;
    const fragment = new URLSearchParams(hash.slice(1));
    const ticket = (fragment.get('sso') || '').trim();
    const provider = fragment.get('p') === 'saml' ? 'saml' : 'oidc';
    window.history.replaceState({}, '', '/login' + (window.location.search || ''));
    if (!ticket) {
      inlineError = t('login.sso_error_generic');
      return;
    }
    void completeSsoSignIn(ticket, provider);
  }

  /**
   * Send the browser to the identity provider.
   *
   * The server answers with the URL and has already bound the flow to this
   * browser with an HttpOnly cookie, so neither the URL nor the state can be
   * forged here.
   */
  async function handleSsoSignIn(provider: 'oidc' | 'saml') {
    if (ssoBusy || isLoading) return;
    inlineError = '';
    ssoBusy = provider;
    try {
      const res = provider === 'saml' ? await api.startSamlSignIn() : await api.startOidcSignIn();
      const authorized = res.success ? res.data?.authorize_url || '' : '';
      if (authorized) {
        window.location.href = authorized;
        return;
      }
      ssoBusy = null;
      showErrorText(res.message || t('login.sso_error_unavailable'));
    } catch {
      ssoBusy = null;
      showErrorText(t('login.sso_error_unavailable'));
    }
  }

  /// The callback already created the session; this trades the ticket for it.
  async function completeSsoSignIn(ticket: string, provider: 'oidc' | 'saml' = 'oidc') {
    ssoBusy = provider;
    const result = await authStore.completeSso(ticket, provider);
    ssoBusy = null;
    if (result.success && result.isAdmin) {
      unlocking = true;
      setTimeout(gotoDesktop, 700);
      return;
    }
    if (result.success) {
      showLoginError('login.error.not_admin');
      return;
    }
    showErrorText(result.error || t('login.sso_error_generic'));
  }

  onMount(() => {
    insecureConnection = isInsecureConnection();
    // Consumed the one-shot confirmation: the key is read during component
    // initialisation (pwNotice) and cleared here so a later refresh shows a
    // plain login card.
    if (pwNotice) sessionStorage.removeItem('hv_password_changed');
    // A return from the identity provider carries either a one-shot ticket
    // (in the fragment) or a short error code. Both are consumed once, before
    // the form is usable, so a reload never replays either.
    consumeSsoReturn();
    api.getAuthMethods()
      .then((res) => {
        if (res.success && res.data) {
          const providers: SsoProvider[] = [];
          if (res.data.oidc?.enabled) {
            providers.push({ id: 'oidc', label: res.data.oidc.label || '' });
          }
          if (res.data.saml?.enabled) {
            providers.push({ id: 'saml', label: res.data.saml.label || '' });
          }
          ssoProviders = providers;
        }
      })
      .catch(() => {});
    api.getPublicSettings().then((res) => {
      if (res.success && res.data?.version) serverVersion = res.data.version;
    }).catch(() => {});
    updateClock();
    clockTimer = setInterval(updateClock, 1000);
  });

  onDestroy(() => {
    if (clockTimer) clearInterval(clockTimer);
  });

  $: if (requires2fa && codeInputs[0]) {
    tick().then(() => codeInputs[0]?.focus());
  }

  function togglePasswordVisibility() {
    showPassword = !showPassword;
  }

  /// `true` when the page is served over plain HTTP on a non-loopback host.
  function isInsecureConnection(): boolean {
    if (typeof window === 'undefined') return false;
    if (window.location.protocol !== 'http:') return false;
    const host = window.location.hostname;
    return !(host === 'localhost' || host === '127.0.0.1' || host === '[::1]' || host === '::1');
  }

  function showLoginError(key: string) {
    showErrorText(t(key));
  }

  /// Show an arbitrary sentence in the same modal + inline slot. Used by the
  /// single sign-on paths, whose failures are worded by the server (or by a
  /// code→sentence table) rather than by an `login.error.*` key.
  function showErrorText(message: string) {
    errorModalMessage = message;
    inlineError = message;
    if (!showErrorModal) {
      // Only a real element counts: the form submit is handled asynchronously,
      // so by the time the failure arrives the browser may already have dropped
      // focus to <body>. Storing <body> would make the restore a no-op.
      const active = document.activeElement;
      errorModalTrigger =
        active instanceof HTMLElement && active !== document.body ? active : null;
    }
    showErrorModal = true;
    shake();
  }

  /**
   * Put focus back on the element the user was on before the error modal
   * opened (WCAG 2.4.3 — never strand a keyboard user on <body>).
   *
   * The shared `Modal` wraps bits-ui, which restores focus itself a frame or
   * two after teardown — landing on <body> whenever its recorded trigger was
   * re-rendered meanwhile (our submit button re-renders as `isLoading` flips).
   * So rather than race it once, re-assert the target each frame while focus is
   * still on <body>, and stop as soon as it holds (or after ~20 frames).
   */
  function restoreFocusAfterModal(target: HTMLElement | null) {
    // The dialog marks the rest of the page `inert` while it is open and lifts
    // that only after its teardown animation, so a single `focus()` right after
    // closing is silently dropped (an `inert` subtree refuses focus). Poll for
    // up to ~1.2 s and stop as soon as the focus has actually landed.
    // `setTimeout`, not `requestAnimationFrame`: rAF does not fire in a
    // background tab or in headless browsers.
    let attempts = 0;
    const attempt = () => {
      attempts += 1;
      const el =
        target && document.contains(target)
          ? target
          : (document.getElementById('username') as HTMLInputElement | null);
      if (!el) return;
      if (document.activeElement !== el) el.focus();
      if (document.activeElement === el || attempts >= 24) return;
      setTimeout(attempt, 50);
    };
    attempt();
  }

  function closeErrorModal() {
    showErrorModal = false;
    // Restore focus to whatever the user was on before the modal opened; if
    // that element is gone, fall back to the first credential field so the
    // keyboard user is never stranded on <body>.
    const target = errorModalTrigger;
    errorModalTrigger = null;
    restoreFocusAfterModal(target);
  }

  function handleCodeInput(index: number, event: Event) {
    const input = event.target as HTMLInputElement;
    const value = input.value;
    if (!/^\d*$/.test(value)) { input.value = ''; codeDigits[index] = ''; return; }
    if (value.length > 1) input.value = value.slice(-1);
    codeDigits[index] = input.value;
    inlineError = '';
    if (input.value && index < 5) codeInputs[index + 1]?.focus();
    if (codeDigits.every(d => d !== '')) setTimeout(() => handleLogin(), 300);
  }

  function handleCodeKeydown(index: number, event: KeyboardEvent) {
    if (event.key === 'Backspace') {
      if (!codeDigits[index] && index > 0) {
        event.preventDefault();
        codeDigits[index - 1] = '';
        codeInputs[index - 1].value = '';
        codeInputs[index - 1]?.focus();
      }
    }
  }

  function handleCodePaste(index: number, event: ClipboardEvent) {
    event.preventDefault();
    const pasteData = event.clipboardData?.getData('text').replace(/\D/g, '') || '';
    pasteData.split('').forEach((char, i) => {
      if (index + i < 6) { codeDigits[index + i] = char; codeInputs[index + i].value = char; }
    });
    const lastIndex = Math.min(index + pasteData.length - 1, 5);
    codeInputs[lastIndex]?.focus();
  }

  // --- Passkey sign-in (WebAuthn, Phase 1 P1.3) --------------------------
  //
  // Shown only when the browser can actually run a ceremony, and only for a
  // username that has passkeys (the server answers an empty allow-list
  // otherwise, and the browser would show an empty chooser).
  // Declared as plain `let` to stay in the component's legacy (non-runes)
  // mode: a single `$state` would flip the whole file to runes and break its
  // `export let` props. `onMount` sets it once, after the first render, and
  // Svelte's legacy reactivity picks that up like every other assignment here.
  let passkeyAvailable = false;
  let passkeyBusy = false;

  onMount(() => {
    // A security key works without a platform authenticator, so the button is
    // offered whenever WebAuthn itself is available.
    passkeyAvailable = passkeySupported();
  });

  async function handlePasskeyLogin() {
    if (!username.trim()) {
      showLoginError('login.validation.username_required');
      return;
    }
    passkeyBusy = true;
    inlineError = '';
    try {
      const result = await authStore.loginWithPasskey(username.trim(), rememberMe);
      if (result.success) {
        if (result.mustChangePassword) {
          passkeyBusy = false;
          appGate.requirePasswordChange();
          return;
        }
        if (!result.isAdmin) {
          passkeyBusy = false;
          showLoginError('login.error.not_admin');
          return;
        }
        unlocking = true;
        setTimeout(gotoDesktop, 700);
        return;
      }
      // A cancelled ceremony or an unsupported browser is not a bad password.
      passkeyBusy = false;
      if (result.error === 'cancelled' || result.error === 'unsupported') {
        const key =
          result.error === 'cancelled'
            ? 'login.passkey_cancelled'
            : 'login.passkey_unsupported';
        inlineError = t(key);
        return;
      }
      inlineError = t('login.passkey_failed');
    } catch {
      passkeyBusy = false;
      inlineError = t('login.passkey_failed');
    }
  }

  async function handleLogin() {
    if (!username && !password) { showLoginError('login.validation.required'); return; }
    if (!username) { showLoginError('login.validation.username_required'); return; }
    if (!password) { showLoginError('login.validation.password_required'); return; }
    if (requires2fa) {
      if (!totpCode) { showLoginError('login.validation.totp_required'); return; }
      if (totpCode.length !== 6 || !/^\d{6}$/.test(totpCode)) { showLoginError('login.validation.totp_invalid'); return; }
    }

    isLoading = true;
    try {
      const result = await authStore.login(
        username,
        password,
        totpCode || undefined,
        rememberMe,
        rememberDevice,
      );
      if (result.success) {
        // An admin-chosen password (creation or reset) windows this session
        // to the password-change flow: the gate switches the login shell to
        // the change form instead of the desktop. Intercepted before the
        // admin check — a flagged member is not an admin and must still get
        // the change screen, not the "Access Denied" error.
        if (result.mustChangePassword) {
          isLoading = false;
          appGate.requirePasswordChange();
          return;
        }
        if (!result.isAdmin) { isLoading = false; showLoginError('login.error.not_admin'); return; }
        // Hardware-change recovery: the admin's sign-in doubles as the
        // confirmation step, so re-baseline the fingerprint before entering.
        if (recoveryMode) {
          const rebaseline = await api.rebaselineSetup();
          if (!rebaseline.success) {
            isLoading = false;
            showLoginError('login.hardware_recovery.failed');
            return;
          }
        }
        unlocking = true;
        setTimeout(gotoDesktop, 700);
      } else if (result.requires2fa) {
        requires2fa = true;
        inlineError = '';
      } else {
        const errorMsg = result.error || '';
        if (errorMsg.includes('credentials') || errorMsg.includes('invalid') || errorMsg.includes('password')) {
          showLoginError('login.error.invalid_credentials');
        } else if (errorMsg.includes('locked') || errorMsg.includes('disabled')) {
          showLoginError('login.error.account_locked');
        } else if (errorMsg.toLowerCase().includes('too many')) {
          showLoginError('login.error.rate_limited');
        } else if (errorMsg.includes('totp') || errorMsg.includes('2fa') || errorMsg.includes('code')) {
          if (requires2fa) { codeDigits = ['', '', '', '', '', '']; codeInputs.forEach(inp => inp.value = ''); codeInputs[0]?.focus(); }
          showLoginError('login.error.invalid_totp');
        } else if (errorMsg.includes('expired') || errorMsg.includes('session')) {
          showLoginError('login.error.session_expired');
        } else if (errorMsg.includes('network') || errorMsg.includes('fetch')) {
          showLoginError('login.error.network');
        } else if (errorMsg.includes('timeout')) {
          showLoginError('login.error.timeout');
        } else if (errorMsg.includes('500') || errorMsg.includes('server')) {
          showLoginError('login.error.server');
        } else {
          showLoginError('login.error');
        }
      }
    } catch (error: any) {
      if (error.message?.includes('fetch') || error.message?.includes('network')) {
        showLoginError('login.error.network');
      } else if (error.message?.includes('timeout')) {
        showLoginError('login.error.timeout');
      } else {
        showLoginError('login.error');
      }
    } finally {
      isLoading = false;
    }
  }

  function handleBackTo2FA() {
    requires2fa = false;
    codeDigits = ['', '', '', '', '', ''];
    totpCode = '';
    inlineError = '';
  }

  // Email-free "forgot password": the user re-types the numeric recovery code
  // they wrote down during setup, then chooses a new password in a popup.
  let showForgotPassword = false;
  let recoveryUsername = '';
  let recoveryCodeInput = '';
  let isVerifyingRecovery = false;
  let recoveryVerifyError = '';

  let showNewPasswordModal = false;
  let newPassword = '';
  let newPasswordConfirm = '';
  let showNewPasswordText = false;
  let isResettingRecovery = false;
  let recoveryResetError = '';
  let recoveryResetSuccess = false;

  // Account recovery through the rescue address — for the user who no longer
  // has the offline recovery code. The server answers the same thing whether
  // or not the account exists, so the form can never be used as a name oracle.
  let showEmailRecovery = false;
  let emailRecoverySent = false;
  let emailRecoveryCode = '';
  let emailRecoveryBusy = false;
  let emailRecoveryError = '';
  let emailRecoveryNotice = '';

  function openEmailRecovery() {
    showEmailRecovery = true;
    emailRecoverySent = false;
    emailRecoveryCode = '';
    emailRecoveryError = '';
    emailRecoveryNotice = '';
  }

  async function sendAccountRecoveryMail() {
    emailRecoveryError = '';
    if (!recoveryUsername.trim()) {
      emailRecoveryError = t('login.recovery_error_invalid');
      return;
    }
    emailRecoveryBusy = true;
    try {
      const res = await api.requestAccountRecovery(recoveryUsername.trim());
      if (res.success) {
        emailRecoverySent = true;
        emailRecoveryNotice = res.message || t('login.email_recovery_sent');
      } else {
        emailRecoveryError = res.message || t('login.recovery_error_invalid');
      }
    } catch {
      emailRecoveryError = t('login.error.network');
    } finally {
      emailRecoveryBusy = false;
    }
  }

  /**
   * Exchange the six-digit rescue code for a fresh offline recovery code, then
   * hand that to the ordinary reset modal: one reset path, one password policy.
   */
  async function verifyAccountRecoveryCode() {
    emailRecoveryError = '';
    if (!recoveryUsername.trim() || emailRecoveryCode.trim().length < 6) {
      emailRecoveryError = t('login.recovery_error_invalid');
      return;
    }
    emailRecoveryBusy = true;
    try {
      const res = await api.verifyAccountRecovery(recoveryUsername.trim(), emailRecoveryCode.trim());
      if (res.success && res.data?.recovery_code) {
        recoveryCodeInput = formatRecoveryCode(res.data.recovery_code);
        newPassword = '';
        newPasswordConfirm = '';
        recoveryResetError = '';
        showNewPasswordModal = true;
      } else {
        emailRecoveryError = res.message || t('login.recovery_error_invalid');
      }
    } catch {
      emailRecoveryError = t('login.error.network');
    } finally {
      emailRecoveryBusy = false;
    }
  }

  function openForgotPassword() {
    showForgotPassword = true;
    recoveryUsername = username;
    recoveryCodeInput = '';
    recoveryVerifyError = '';
    recoveryResetSuccess = false;
    showEmailRecovery = false;
    emailRecoverySent = false;
    emailRecoveryCode = '';
    emailRecoveryError = '';
    emailRecoveryNotice = '';
    inlineError = '';
  }

  function backToLoginFromForgot() {
    showForgotPassword = false;
    showNewPasswordModal = false;
    recoveryResetSuccess = false;
    recoveryVerifyError = '';
    recoveryResetError = '';
    showEmailRecovery = false;
    emailRecoverySent = false;
    emailRecoveryCode = '';
    emailRecoveryError = '';
    emailRecoveryNotice = '';
  }

  // Recovery codes are 32 digits shown as 8 groups of 4. Keep only digits and
  // re-insert a space every 4 so the user never has to type the separators.
  function formatRecoveryCode(raw: string): string {
    const digits = raw.replace(/\D/g, '').slice(0, 32);
    return digits.replace(/(.{4})(?=.)/g, '$1 ');
  }

  function handleRecoveryCodeInput(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    const caret = el.selectionStart ?? el.value.length;
    const digitsBeforeCaret = el.value.slice(0, caret).replace(/\D/g, '').length;
    const formatted = formatRecoveryCode(el.value);
    el.value = formatted;
    recoveryCodeInput = formatted;
    // Restore the caret after the same number of digits.
    let pos = 0;
    let seen = 0;
    while (pos < formatted.length && seen < digitsBeforeCaret) {
      if (/\d/.test(formatted[pos])) seen++;
      pos++;
    }
    if (formatted[pos] === ' ') pos++;
    el.setSelectionRange(pos, pos);
  }

  async function handleRecoveryVerify() {
    recoveryVerifyError = '';
    if (!recoveryUsername.trim() || !recoveryCodeInput.trim()) {
      recoveryVerifyError = t('login.recovery_error_invalid');
      return;
    }
    isVerifyingRecovery = true;
    try {
      const res = await api.verifyRecoveryCode(recoveryUsername.trim(), recoveryCodeInput.trim());
      if (res.success && res.data?.valid) {
        newPassword = '';
        newPasswordConfirm = '';
        recoveryResetError = '';
        showNewPasswordModal = true;
      } else {
        const msg = (res.message || (res as any).error || '').toLowerCase();
        recoveryVerifyError = msg.includes('too many')
          ? t('login.recovery_error_ratelimited')
          : t('login.recovery_error_invalid');
      }
    } catch {
      recoveryVerifyError = t('login.error.network');
    } finally {
      isVerifyingRecovery = false;
    }
  }

  function closeNewPasswordModal() {
    showNewPasswordModal = false;
  }

  async function handleRecoveryReset() {
    recoveryResetError = '';
    if (!newPassword || newPassword !== newPasswordConfirm) {
      recoveryResetError = t('login.reset_mismatch');
      return;
    }
    isResettingRecovery = true;
    try {
      const result = await api.resetPasswordWithRecovery(
        recoveryUsername.trim(),
        recoveryCodeInput.trim(),
        newPassword,
      );
      if (result.success) {
        showNewPasswordModal = false;
        recoveryResetSuccess = true;
      } else {
        const msg = (result.message || (result as any).error || '').toLowerCase();
        if (msg.includes('too many')) recoveryResetError = t('login.recovery_error_ratelimited');
        else if (msg.includes('recently') || msg.includes('reused')) recoveryResetError = t('login.reset_error_reused');
        else if (msg.includes('security requirements') || msg.includes('at least 12') || msg.includes('too common')) recoveryResetError = t('login.reset_error_weak');
        else if (msg.includes('incorrect') || msg.includes('recovery')) recoveryResetError = t('login.recovery_error_invalid');
        else recoveryResetError = result.message || t('login.reset_error');
      }
    } catch {
      recoveryResetError = t('login.error.network');
    } finally {
      isResettingRecovery = false;
    }
  }

  // -------------------------------------------------------------------------
  // Forced password change (must_change_password, migration 049)
  // -------------------------------------------------------------------------

  // Set right after a successful change, read (and cleared) by the freshly
  // mounted login card: "Password updated — sign in with your new password."
  let pwNotice =
    typeof window !== 'undefined' && sessionStorage.getItem('hv_password_changed') === '1';

  let pwCurrent = '';
  let pwNew = '';
  let pwConfirm = '';
  let showPwNewText = false;
  let pwLoading = false;
  let pwError = '';

  // Client mirror of SetupService::validate_password (min 12 chars, upper +
  // lower + digit) — the server re-validates; this just avoids a round trip.
  function pwValidate(next: string): string {
    if (next.length < 12) return t('login.pwchange_error_weak');
    if (!/[A-Z]/.test(next) || !/[a-z]/.test(next) || !/[0-9]/.test(next)) {
      return t('login.pwchange_error_weak');
    }
    return '';
  }

  async function handleForcedPasswordChange() {
    pwError = '';
    if (!pwCurrent) { pwError = t('login.validation.password_required'); return; }
    if (!pwNew) { pwError = t('login.pwchange_error_new_required'); return; }
    const weak = pwValidate(pwNew);
    if (weak) { pwError = weak; return; }
    if (pwNew !== pwConfirm) { pwError = t('login.pwchange_error_mismatch'); return; }

    pwLoading = true;
    try {
      const result = await authStore.completePasswordChange(pwCurrent, pwNew);
      if (result.success) {
        // update_password deleted every session server-side and the store
        // wiped the (dead) token pair: land on the normal login card with
        // the confirmation notice.
        sessionStorage.setItem('hv_password_changed', '1');
        pwNotice = true;
        appGate.signOut();
        return;
      }
      const msg = (result.message || '').toLowerCase();
      if (msg.includes('invalid password') || msg.includes('current password')) {
        pwError = t('login.pwchange_error_current');
      } else if (msg.includes('at least') || msg.includes('too common') || msg.includes('security requirements')) {
        pwError = t('login.pwchange_error_weak');
      } else {
        pwError = result.message || t('login.pwchange_error');
      }
    } catch {
      pwError = t('login.error.network');
    } finally {
      pwLoading = false;
    }
  }

  async function cancelForcedPasswordChange() {
    // The windowed session is worthless outside the change flow: end it for
    // real (server-side logout) instead of leaving a limited session alive.
    await authStore.logout();
    appGate.signOut();
  }

</script>

<div class="hv-login-page relative min-h-screen w-full overflow-y-auto bg-[image:var(--hv-login-bg-gradient)]" data-testid="login-page">
  <div class="pointer-events-none fixed inset-0 overflow-hidden" aria-hidden="true">
      <div class="absolute top-1/4 left-1/3 h-96 w-96 rounded-full bg-[image:var(--hv-login-orb-indigo)] opacity-40 blur-[70px]"></div>
      <div class="absolute right-1/3 bottom-1/4 h-80 w-80 rounded-full bg-[image:var(--hv-login-orb-pink)] opacity-30 blur-[60px]"></div>
    </div>

    {#if !connectionError}
      <div class="pointer-events-none fixed top-10 left-1/2 z-[1] -translate-x-1/2 text-center max-[480px]:top-6">
        <div data-numeric="true" class="font-[family-name:var(--hv-font-mono)] text-t-clock leading-none font-semibold tracking-[var(--hv-letter-spacing-tight)] text-[var(--hv-login-clock)] max-[480px]:text-t-clock-sm">{clock}</div>
        <div class="mt-[var(--hv-space-1)] text-t-callout text-[var(--hv-login-muted)]">{dateLabel}</div>
      </div>

      <div class="relative z-[1] flex min-h-screen items-center justify-center px-4 pt-[140px] pb-10 max-[480px]:pt-[116px] max-[480px]:pb-8">
        <div
          class={cn(
            // `w-full max-w-[…]` (not `w-[…] max-w-full`): the card must fill
            // the row up to its design width, so at 375px it measures
            // 375 - 2*16 = 343px and never re-derives itself from a
            // scroll-containing ancestor (it used to flip between 358 and
            // 326 depending on layout pass). The card is a single box that
            // stays well under its container at every width (HIG Boxes).
            'w-full max-w-[var(--hv-login-card-width)] overflow-hidden rounded-2xl border border-[var(--hv-login-card-border)] bg-white shadow-[var(--hv-login-card-shadow)] transition-all duration-500 ease-out',
            shaking && 'animate-[hv-shake_0.4s_ease]',
            unlocking && 'scale-95 opacity-0',
          )}
          data-testid="login-container"
        >
          {#if passwordChangeMode}
            <div class={brandHeaderClass}>
              <div class={brandLogoClass} data-testid="login-icon-box">
                <svg viewBox="0 0 24 24" width="30" height="30" fill="none" stroke="white" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M3 10.5 12 3l9 7.5"/><path d="M5 9.5V21h14V9.5"/><circle cx="12" cy="14" r="2.4"/><path d="M12 16.4V19"/></svg>
              </div>
              <h1 class={brandTitleClass} data-testid="login-brand-title">HomeVault</h1>
              <p class={brandSubtitleClass} data-testid="login-secure-signin">{stepLabel}</p>
            </div>

            <form onsubmit={(e)=>{e.preventDefault();handleForcedPasswordChange();}}>
              <div class="flex flex-col gap-4 px-8 py-6 max-[480px]:px-6 max-[480px]:py-5">
                <div class="flex items-start gap-2 rounded-md border border-[var(--hv-login-timer-warn)] bg-[var(--hv-login-accent-soft)] px-3 py-2.5" role="status" data-testid="login-pwchange-notice">
                  <IconAlertTriangle size={18} strokeWidth={1.8} class="mt-0.5 shrink-0 text-[var(--hv-login-timer-warn)]" />
                  <p class="m-0 text-t-body leading-relaxed text-[var(--hv-shell-text-2)]">{t('login.pwchange_notice')}</p>
                </div>
                <div class="flex flex-col gap-1.5">
                  <label for="pw-current" class="text-xs font-medium uppercase tracking-[0.1em] text-[var(--hv-login-muted)]">{t('login.password_label')}</label>
                  <div class={fieldWrapperClass}>
                    <IconLock size={19} strokeWidth={1.8} class="shrink-0 text-[var(--hv-login-muted)]" />
                    <input id="pw-current" type="password" class={textInputClass} bind:value={pwCurrent} oninput={() => pwError = ''} placeholder={t('login.password_placeholder')} disabled={pwLoading} autocomplete="current-password" aria-invalid={pwError ? 'true' : undefined} aria-labelledby="pw-current" />
                  </div>
                </div>
                <div class="flex flex-col gap-1.5">
                  <label for="pw-new" class="text-xs font-medium uppercase tracking-[0.1em] text-[var(--hv-login-muted)]">{t('login.pwchange_new_label')}</label>
                  <div class={fieldWrapperClass}>
                    <IconLock size={19} strokeWidth={1.8} class="shrink-0 text-[var(--hv-login-muted)]" />
                    <input id="pw-new" type={showPwNewText ? 'text' : 'password'} class={textInputClass} bind:value={pwNew} oninput={() => pwError = ''} placeholder={t('login.pwchange_new_placeholder')} disabled={pwLoading} autocomplete="new-password" aria-labelledby="pw-new" />
                    <button type="button" data-testid="login-pwchange-toggle" class="grid h-8 w-8 flex-none cursor-pointer place-items-center rounded-full border-none bg-transparent text-[var(--hv-login-muted)] hover:text-[var(--hv-shell-text-strong)] disabled:opacity-60 hv-ic" aria-label={showPwNewText ? t('login.hide_password') : t('login.show_password')} onclick={() => (showPwNewText = !showPwNewText)} disabled={pwLoading}>
                      {#if showPwNewText}<IconEyeOff size={20} strokeWidth={1.8}/>{:else}<IconEye size={20} strokeWidth={1.8}/>{/if}
                    </button>
                  </div>
                </div>
                <div class="flex flex-col gap-1.5">
                  <label for="pw-confirm" class="text-xs font-medium uppercase tracking-[0.1em] text-[var(--hv-login-muted)]">{t('login.pwchange_confirm_label')}</label>
                  <div class={fieldWrapperClass}>
                    <IconLock size={19} strokeWidth={1.8} class="shrink-0 text-[var(--hv-login-muted)]" />
                    <input id="pw-confirm" type="password" class={textInputClass} bind:value={pwConfirm} oninput={() => pwError = ''} placeholder={t('login.pwchange_new_placeholder')} disabled={pwLoading} autocomplete="new-password" aria-labelledby="pw-confirm" />
                  </div>
                </div>
                {#if pwError}
                  <div role="alert" aria-live="assertive" class="flex items-center gap-2 text-xs text-[var(--hv-login-error)]" data-testid="login-pwchange-error">
                    <svg viewBox="0 0 16 16" fill="currentColor" class="h-3.5 w-3.5 shrink-0" aria-hidden="true"><circle cx="8" cy="8" r="7" opacity=".15"/><path d="M8 4v5M8 11v1" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></svg>
                    {pwError}
                  </div>
                {/if}
                <Button variant="primary" class={ctaClass} size="lg" fullWidth type="submit" disabled={pwLoading} data-testid="login-pwchange-submit">
                  {#if pwLoading}<div class="hv-spinner"></div><span>{t('login.pwchange_working')}</span>{:else}<span>{t('login.pwchange_submit')}</span>{/if}
                </Button>
                <Button variant="ghost" fullWidth type="button" onclick={cancelForcedPasswordChange} disabled={pwLoading} data-testid="login-pwchange-cancel">
                  <IconArrowLeft size={16} strokeWidth={1.8} />{t('login.pwchange_cancel')}
                </Button>
              </div>
            </form>
          {:else if showForgotPassword}
            <div class={brandHeaderClass}>
              <div class={brandLogoClass} data-testid="login-icon-box">
                <svg viewBox="0 0 24 24" width="30" height="30" fill="none" stroke="white" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M3 10.5 12 3l9 7.5"/><path d="M5 9.5V21h14V9.5"/><circle cx="12" cy="14" r="2.4"/><path d="M12 16.4V19"/></svg>
              </div>
              <h1 class={brandTitleClass} data-testid="login-brand-title">HomeVault</h1>
              <p class={brandSubtitleClass} data-testid="login-secure-signin">{stepLabel}</p>
            </div>

            <div class="flex flex-col gap-4 px-8 py-6 max-[480px]:px-6 max-[480px]:py-5">
              {#if recoveryResetSuccess}
                <p class="m-0! text-center text-sm text-[var(--hv-shell-text-2)]" data-testid="login-recovery-success">{t('login.recovery_success')}</p>
                <Button variant="primary" class={ctaClass} size="lg" fullWidth type="button" onclick={backToLoginFromForgot}>
                  <IconLogin size={18} strokeWidth={1.8} />
                  <span>{t('login.sign_in')}</span>
                </Button>
              {:else}
                <p class="m-0! w-full text-center text-t-body leading-relaxed text-[var(--hv-shell-text-2)]">{t('login.recovery_description')}</p>
                <form class="flex flex-col gap-4" onsubmit={(e)=>{e.preventDefault();handleRecoveryVerify();}}>
                  <div class="flex flex-col gap-1.5">
                    <label for="recovery-username" class="text-xs font-medium uppercase tracking-[0.1em] text-[var(--hv-login-muted)]">{t('login.username_label')}</label>
                    <div class={fieldWrapperClass}>
                      <IconUser size={19} strokeWidth={1.8} class="shrink-0 text-[var(--hv-login-muted)]" />
                      <input id="recovery-username" type="text" class={textInputClass} bind:value={recoveryUsername} placeholder={t('login.username_placeholder')} disabled={isVerifyingRecovery} required autocomplete="username" />
                    </div>
                  </div>
                  {#if !showEmailRecovery}
                    <div class="flex flex-col gap-1.5">
                      <label for="recovery-code" class="text-xs font-medium uppercase tracking-[0.1em] text-[var(--hv-login-muted)]">{t('login.recovery_code_label')}</label>
                      <div class={fieldWrapperClass}>
                        <IconShieldCheckered size={19} strokeWidth={1.8} class="shrink-0 text-[var(--hv-login-muted)]" />
                        <input id="recovery-code" type="text" class={textInputClass} value={recoveryCodeInput} oninput={handleRecoveryCodeInput} placeholder={t('login.recovery_code_placeholder')} disabled={isVerifyingRecovery} inputmode="numeric" maxlength="39" autocomplete="off" required />
                      </div>
                    </div>
                    {#if recoveryVerifyError}<p class="m-0! text-t-body text-[var(--hv-login-error)]" role="alert" data-testid="login-reset-error">{recoveryVerifyError}</p>{/if}
                    <Button variant="primary" class={ctaClass} size="lg" fullWidth type="submit" disabled={isVerifyingRecovery} data-testid="login-recovery-submit">
                      {#if isVerifyingRecovery}<div class="hv-spinner"></div><span>{t('login.signing_in')}</span>{:else}<span>{t('login.recovery_submit')}</span>{/if}
                    </Button>
                  {/if}
                  <Button variant="ghost" fullWidth type="button" onclick={backToLoginFromForgot} disabled={isVerifyingRecovery} data-testid="login-back">
                    <IconArrowLeft size={16} strokeWidth={1.8} />{t('login.back')}
                  </Button>
                </form>

                <!-- Lost the written recovery code: prove control of the
                     rescue mailbox instead. -->
                {#if !showEmailRecovery}
                  <Button
                    variant="ghost"
                    fullWidth
                    type="button"
                    onclick={openEmailRecovery}
                    disabled={isVerifyingRecovery}
                    data-testid="login-email-recovery-link"
                  >
                    {t('login.email_recovery_link')}
                  </Button>
                {:else}
                  <div class="flex flex-col gap-3 border-t border-[var(--hv-login-hairline)] pt-3" data-testid="login-email-recovery">
                    <p class="m-0! text-t-body leading-relaxed text-[var(--hv-shell-text-2)]">{t('login.email_recovery_intro')}</p>
                    {#if emailRecoveryNotice}
                      <p class="m-0! text-t-body text-[var(--hv-success-text)]" role="status" data-testid="login-email-recovery-notice">{emailRecoveryNotice}</p>
                    {/if}
                    {#if !emailRecoverySent}
                      <Button variant="primary" class={ctaClass} size="lg" fullWidth type="button" onclick={sendAccountRecoveryMail} disabled={emailRecoveryBusy} data-testid="login-email-recovery-send">
                        {#if emailRecoveryBusy}<div class="hv-spinner"></div>{:else}<span>{t('login.email_recovery_send')}</span>{/if}
                      </Button>
                    {:else}
                      <div class="flex flex-col gap-1.5">
                        <label for="email-recovery-code" class="text-xs font-medium uppercase tracking-[0.1em] text-[var(--hv-login-muted)]">{t('login.email_recovery_code_label')}</label>
                        <div class={fieldWrapperClass}>
                          <IconShieldCheckered size={19} strokeWidth={1.8} class="shrink-0 text-[var(--hv-login-muted)]" />
                          <input id="email-recovery-code" data-testid="login-email-recovery-code" type="text" class={textInputClass} bind:value={emailRecoveryCode} inputmode="numeric" maxlength="6" autocomplete="one-time-code" placeholder="000000" disabled={emailRecoveryBusy} />
                        </div>
                      </div>
                      <Button variant="primary" class={ctaClass} size="lg" fullWidth type="button" onclick={verifyAccountRecoveryCode} disabled={emailRecoveryBusy || emailRecoveryCode.trim().length < 6} data-testid="login-email-recovery-verify">
                        {#if emailRecoveryBusy}<div class="hv-spinner"></div>{:else}<span>{t('login.email_recovery_verify')}</span>{/if}
                      </Button>
                    {/if}
                    {#if emailRecoveryError}
                      <p class="m-0! text-t-body text-[var(--hv-login-error)]" role="alert" data-testid="login-email-recovery-error">{emailRecoveryError}</p>
                    {/if}
                  </div>
                {/if}
              {/if}
            </div>
          {:else if !requires2fa}
            <div class={brandHeaderClass}>
              <div class={brandLogoClass} data-testid="login-icon-box">
                <svg viewBox="0 0 24 24" width="30" height="30" fill="none" stroke="white" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M3 10.5 12 3l9 7.5"/><path d="M5 9.5V21h14V9.5"/><circle cx="12" cy="14" r="2.4"/><path d="M12 16.4V19"/></svg>
              </div>
              <h1 class={brandTitleClass} data-testid="login-brand-title">HomeVault</h1>
              <p class={brandSubtitleClass} data-testid="login-secure-signin">{stepLabel}</p>
            </div>

            <form onsubmit={(e)=>{e.preventDefault();handleLogin();}}>
              <div class="flex flex-col gap-4 px-8 py-6 max-[480px]:px-6 max-[480px]:py-5">
                {#if pwNotice}
                  <div class="rounded-md border border-[var(--hv-login-accent-soft-border)] bg-[var(--hv-login-accent-soft)] px-3 py-2.5 text-center" role="status" data-testid="login-pw-changed">
                    <p class="m-0 text-t-body text-[var(--hv-shell-text-2)]">{t('login.pwchange_success')}</p>
                  </div>
                {/if}
                {#if insecureConnection}
                  <div class="flex items-start gap-2 rounded-md border border-[var(--hv-login-timer-warn)] bg-[var(--hv-login-accent-soft)] px-3 py-2.5" role="status" data-testid="login-insecure-banner">
                    <IconAlertTriangle size={18} strokeWidth={1.8} class="mt-0.5 shrink-0 text-[var(--hv-login-timer-warn)]" />
                    <p class="m-0 text-t-body leading-relaxed text-[var(--hv-shell-text-2)]">{t('login.insecure_notice')}</p>
                  </div>
                {/if}
                {#if recoveryMode}
                  <div class="flex items-start gap-2 rounded-md border border-[var(--hv-login-timer-warn)] bg-[var(--hv-login-accent-soft)] px-3 py-2.5" role="status" data-testid="login-hardware-recovery">
                    <IconAlertTriangle size={18} strokeWidth={1.8} class="mt-0.5 shrink-0 text-[var(--hv-login-timer-warn)]" />
                    <p class="m-0 text-t-body leading-relaxed text-[var(--hv-shell-text-2)]">{t('login.hardware_recovery.notice')}</p>
                  </div>
                {/if}
                <div class="flex flex-col gap-1.5">
                  <label for="username" class="text-xs font-medium uppercase tracking-[0.1em] text-[var(--hv-login-muted)]">{t('login.username_label')}</label>
                  <div class={fieldWrapperClass}>
                    <IconUser size={19} strokeWidth={1.8} class="shrink-0 text-[var(--hv-login-muted)]" />
                    <input id="username" type="text" class={textInputClass} bind:value={username} oninput={() => inlineError = ''} placeholder={t('login.username_placeholder')} disabled={isLoading} required autocomplete="username" aria-invalid={inlineError ? 'true' : undefined} aria-describedby={inlineError ? 'login-inline-error' : undefined} />
                  </div>
                </div>
                <div class="flex flex-col gap-1.5">
                  <label for="password" class="text-xs font-medium uppercase tracking-[0.1em] text-[var(--hv-login-muted)]">{t('login.password_label')}</label>
                  <div class={fieldWrapperClass}>
                    <IconLock size={19} strokeWidth={1.8} class="shrink-0 text-[var(--hv-login-muted)]" />
                    <input id="password" type={showPassword ? 'text' : 'password'} class={textInputClass} bind:value={password} oninput={() => inlineError = ''} placeholder={t('login.password_placeholder')} disabled={isLoading} required autocomplete="current-password" aria-invalid={inlineError ? 'true' : undefined} aria-describedby={inlineError ? 'login-inline-error' : undefined} />
                    <button type="button" data-testid="login-password-toggle" class="grid h-8 w-8 flex-none cursor-pointer place-items-center rounded-full border-none bg-transparent text-[var(--hv-login-muted)] hover:text-[var(--hv-shell-text-strong)] disabled:opacity-60 hv-ic" aria-label={showPassword ? t('login.hide_password') : t('login.show_password')} onclick={togglePasswordVisibility} disabled={isLoading}>
                      {#if showPassword}<IconEyeOff size={20} strokeWidth={1.8}/>{:else}<IconEye size={20} strokeWidth={1.8}/>{/if}
                    </button>
                  </div>
                </div>
                {#if inlineError}
                  <div id="login-inline-error" role="alert" aria-live="assertive" class="flex items-center gap-2 text-xs text-[var(--hv-login-error)]" data-testid="login-inline-error">
                    <svg viewBox="0 0 16 16" fill="currentColor" class="h-3.5 w-3.5 shrink-0" aria-hidden="true"><circle cx="8" cy="8" r="7" opacity=".15"/><path d="M8 4v5M8 11v1" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></svg>
                    {inlineError}
                  </div>
                {/if}
                <div class="flex items-center justify-between gap-2">
                  <label
                    data-testid="login-remember"
                    class="flex min-h-11 cursor-pointer items-center gap-2.5 text-t-body text-[var(--hv-shell-text-2)]"
                  >
                    <Checkbox
                      bind:checked={rememberMe}
                      disabled={isLoading}
                      aria-label={t('login.remember_me')}
                    />
                    <span>{t('login.remember_me')}</span>
                  </label>
                  <button type="button" data-testid="login-forgot-link" class="h-11 cursor-pointer border-none bg-transparent px-1 text-t-body font-medium text-[var(--hv-login-accent-deep)] hover:underline disabled:opacity-60" onclick={openForgotPassword} disabled={isLoading}>
                    {t('login.forgot_password_link')}
                  </button>
                </div>
                <Button variant="primary" class={ctaClass} size="lg" fullWidth type="submit" disabled={isLoading || passkeyBusy}>
                  {#if isLoading}<div class="hv-spinner"></div><span>{t('login.signing_in')}</span>{:else}<span>{t('login.sign_in')}</span>{/if}
                </Button>
                {#if passkeyAvailable}
                  <button
                    type="button"
                    data-testid="login-passkey"
                    class={secondaryActionClass}
                    onclick={handlePasskeyLogin}
                    disabled={isLoading || passkeyBusy}
                  >
                    {#if passkeyBusy}<div class="hv-spinner"></div>{:else}<IconFingerprint size={18} strokeWidth={1.8} />{/if}
                    <span>{passkeyBusy ? t('login.passkey_verifying') : t('login.passkey_button')}</span>
                  </button>
                {/if}
                {#if ssoProviders.length > 0}
                  <!-- The label is the text the administrator configured at the
                       provider ("Sign in with Authentik"), so it is shown as-is
                       rather than assembled from a translated template. Two
                       providers can be on at once, so each gets its own button
                       and only the one in flight shows the spinner. -->
                  <div class="flex items-center gap-3" aria-hidden="true">
                    <span class="h-px flex-1 bg-[var(--hv-login-hairline)]"></span>
                    <span class="text-xs uppercase tracking-[0.1em] text-[var(--hv-login-muted)]">{t('login.sso_divider')}</span>
                    <span class="h-px flex-1 bg-[var(--hv-login-hairline)]"></span>
                  </div>
                  {#each ssoProviders as provider (provider.id)}
                    <button
                      type="button"
                      data-testid={provider.id === 'oidc' ? 'login-sso' : 'login-sso-saml'}
                      class={secondaryActionClass}
                      onclick={() => handleSsoSignIn(provider.id)}
                      disabled={isLoading || ssoBusy !== null}
                    >
                      {#if ssoBusy === provider.id}<div class="hv-spinner"></div>{:else}<IconLogin size={18} strokeWidth={1.8} />{/if}
                      <span>{ssoBusy === provider.id ? t('login.sso_starting') : (provider.label || t('login.sso_generic'))}</span>
                    </button>
                  {/each}
                {/if}
              </div>
            </form>
          {:else}
            <div class={brandHeaderClass}>
              <div class={brandLogoClass} data-testid="login-icon-box">
                <svg viewBox="0 0 24 24" width="30" height="30" fill="none" stroke="white" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M3 10.5 12 3l9 7.5"/><path d="M5 9.5V21h14V9.5"/><circle cx="12" cy="14" r="2.4"/><path d="M12 16.4V19"/></svg>
              </div>
              <h1 class={brandTitleClass} data-testid="login-brand-title">HomeVault</h1>
              <p class={brandSubtitleClass} data-testid="login-secure-signin">{stepLabel}</p>
            </div>

            <form onsubmit={(e)=>{e.preventDefault();handleLogin();}}>
              <div class="flex flex-col gap-5 px-8 py-6 max-[480px]:px-6 max-[480px]:py-5">
                <div class="mb-1 flex items-center justify-center gap-2" data-testid="login-step-progress" aria-hidden="true">
                  <div class="grid h-6 w-6 place-items-center rounded-full border border-[var(--hv-login-accent-soft-border)] bg-[var(--hv-login-accent-soft)] text-[var(--hv-login-accent)]">
                    <svg viewBox="0 0 12 12" width="12" height="12" fill="none"><path d="M2 6l3 3 5-5" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/></svg>
                  </div>
                  <div class="h-px w-8 bg-[var(--hv-login-step-line)]"></div>
                  <div class="grid h-6 w-6 place-items-center rounded-full bg-[image:var(--hv-login-logo-grad)] text-xs font-semibold text-white">2</div>
                </div>

                <h2 class="m-0 text-center text-sm! font-medium text-[var(--hv-login-clock)]!" data-testid="login-step-title">{t('login.totp_prompt')}</h2>
                <p class="m-0 mt-1 text-center text-t-body text-[var(--hv-login-muted)]" data-testid="login-step-description">{t('login.totp_prompt_hint')}</p>

                <div class="flex items-center justify-center gap-2.5 max-[480px]:gap-2">
                  {#each codeDigits as digit, index}
                    <input
                      bind:this={codeInputs[index]}
                      type="text"
                      inputmode="numeric"
                      maxlength="1"
                      pattern="[0-9]*"
                      data-testid="login-code-input"
                      aria-label={`${t('login.totp_prompt')} ${index + 1} / ${codeDigits.length}`}
                      class={cn(
                        'h-[52px] w-11! max-[480px]:h-12 max-[480px]:w-10! text-center text-xl! font-semibold text-[var(--hv-shell-text-strong)] outline-none transition-all tabular-nums caret-transparent',
                        'rounded-xl! p-0!',
                        'focus:border-[var(--hv-login-accent)]! focus:shadow-[0_0_0_3px_var(--hv-login-accent-ring)]! disabled:opacity-60 disabled:bg-[var(--hv-login-field-bg)]!',
                        digit !== ''
                          ? 'border-[1.5px]! border-[var(--hv-login-accent)]! bg-[var(--hv-login-accent-soft)]! shadow-[0_0_0_3px_var(--hv-login-accent-ring)]!'
                          : 'border border-[var(--hv-login-muted)]! bg-[var(--hv-login-field-bg)]!',
                      )}
                      value={digit}
                      oninput={(e) => handleCodeInput(index, e)}
                      onkeydown={(e) => handleCodeKeydown(index, e)}
                      onpaste={(e) => handleCodePaste(index, e)}
                      disabled={isLoading}
                      autocomplete="one-time-code"
                    />
                  {/each}
                </div>

                {#if inlineError}
                  <div id="login-inline-error" role="alert" aria-live="assertive" class="flex items-center justify-center gap-2 text-xs text-[var(--hv-login-error)]" data-testid="login-inline-error">
                    <svg viewBox="0 0 16 16" fill="currentColor" class="h-3.5 w-3.5 shrink-0" aria-hidden="true"><circle cx="8" cy="8" r="7" opacity=".15"/><path d="M8 4v5M8 11v1" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></svg>
                    {inlineError}
                  </div>
                {/if}

                <div class={cn('flex items-center justify-center gap-2', totpPulse && 'animate-pulse')} data-testid="login-totp-timer">
                  <svg width="32" height="32" viewBox="0 0 32 32" class="-rotate-90">
                    <circle cx="16" cy="16" r={TOTP_R} class="fill-none stroke-[var(--hv-login-timer-track)] stroke-[2.5]"></circle>
                    <circle cx="16" cy="16" r={TOTP_R} class={cn('fill-none stroke-[2.5] stroke-linecap-round transition-[stroke-dashoffset] duration-[900ms] ease-linear', timerColorClass)} stroke-dasharray={TOTP_CIRC} stroke-dashoffset={TOTP_CIRC * (1 - totpProgress)}></circle>
                  </svg>
                  <span class={cn('text-t-body tabular-nums', timerColorClass)}>{String(totpRemaining).padStart(2, '0')}s</span>
                </div>

                <!-- Opt-in convenience: a trusted browser skips the second
                     factor for 30 days (docs/guides/identity.md). -->
                <div data-testid="login-remember-device" class="flex items-center justify-center gap-2.5">
                  <Switch bind:checked={rememberDevice} disabled={isLoading} aria-label={t('login.remember_device')} />
                  <span class="text-sm text-[var(--hv-shell-text-2)]">{t('login.remember_device')}</span>
                </div>

                <Button variant="primary" class={ctaClass} size="lg" fullWidth type="submit" disabled={isLoading}>
                  {#if isLoading}<div class="hv-spinner"></div><span>{t('login.verifying')}</span>{:else}<span>{t('login.verify')}</span>{/if}
                </Button>
                <button type="button" class="mx-auto cursor-pointer border-none bg-transparent text-xs text-[var(--hv-login-muted)] transition-colors hover:text-[var(--hv-shell-text-2)] disabled:opacity-60" data-testid="login-back" onclick={handleBackTo2FA} disabled={isLoading}>
                  ← {t('login.back')}
                </button>
              </div>
            </form>
          {/if}

          <div class="px-8 pb-6 text-center max-[480px]:px-6 max-[480px]:pb-5">
            <span class="text-xs text-[var(--hv-login-muted)]" data-testid="login-brand-subtitle">HomeVault{serverVersion ? ` v${serverVersion}` : ''} · {t('login.secure_signin')}{tlsActive ? ' · TLS 1.3' : ''}</span>
          </div>
        </div>
      </div>
    {:else}
      <div class="flex min-h-screen items-center justify-center px-4 py-6">
        {#if connectionError}
          <div data-testid="login-error-state" class="flex flex-col items-center gap-3 px-6 py-10 text-center text-[var(--hv-shell-text-2)]">
            <IconWifiOff size={32} strokeWidth={1.8} class="text-[var(--hv-login-muted)]" />
            <p class="m-0 text-sm">{t('login.connection_error')}</p>
            <Button variant="primary" class={cn('hv-error-retry', ctaClass)} onclick={retryConnection}><IconRefresh size={16} strokeWidth={1.8} /> {t('login.retry')}</Button>
          </div>
        {:else}
          <div class="hv-spinner hv-login-spinner h-8 w-8 border-4" data-testid="login-spinner"></div>
        {/if}
      </div>
    {/if}
</div>

<Modal open={showErrorModal} title={t('login.error_title')} size="sm" onclose={closeErrorModal}>
  {#snippet icon()}<IconAlertTriangle size={22} strokeWidth={1.8} />{/snippet}
  {#snippet children()}<p class="m-0 text-sm text-[var(--hv-shell-text-2)]" data-testid="login-error-msg">{errorModalMessage}</p>{/snippet}
  {#snippet footer()}<Button variant="primary" class={ctaClass} onclick={closeErrorModal} data-testid="login-error-dismiss">{t('login.error_dismiss')}</Button>{/snippet}
</Modal>

<Modal open={showNewPasswordModal} title={t('login.recovery_modal_title')} size="sm" onclose={closeNewPasswordModal}>
  {#snippet icon()}<IconLock size={22} strokeWidth={1.8} />{/snippet}
  {#snippet children()}
    <form onsubmit={(e)=>{e.preventDefault();handleRecoveryReset();}}>
      <div class="mb-4">
        <label for="recovery-new-pw" class="block mb-1.5 text-c-label font-semibold text-[var(--hv-shell-text-strong)]">{t('login.reset_new_password_label')}</label>
        <div class="flex min-h-12 items-center gap-2 rounded-md border border-[var(--hv-login-field-border)] bg-[var(--hv-login-field-bg)] px-3 py-2 focus-within:border-[var(--hv-login-accent)]">
          <IconLock size={19} strokeWidth={1.8} class="text-[var(--hv-login-muted)]" />
          <input id="recovery-new-pw" type={showNewPasswordText ? 'text' : 'password'} class="flex-1 min-w-0 border-none bg-transparent text-sm text-[var(--hv-shell-text-strong)] outline-none" bind:value={newPassword} placeholder={t('login.reset_new_password_placeholder')} disabled={isResettingRecovery} required autocomplete="new-password" />
          <button type="button" class="grid place-items-center w-8 h-8 flex-none rounded-full border-none bg-transparent text-[var(--hv-login-muted)] cursor-pointer hover:text-[var(--hv-shell-text-strong)] hv-ic" aria-label={showNewPasswordText ? t('login.hide_password') : t('login.show_password')} onclick={() => showNewPasswordText = !showNewPasswordText} disabled={isResettingRecovery}>
            {#if showNewPasswordText}<IconEyeOff size={20} strokeWidth={1.8}/>{:else}<IconEye size={20} strokeWidth={1.8}/>{/if}
          </button>
        </div>
      </div>
      <div class="mb-4">
        <label for="recovery-confirm-pw" class="block mb-1.5 text-c-label font-semibold text-[var(--hv-shell-text-strong)]">{t('login.reset_confirm_password_label')}</label>
        <div class="flex min-h-12 items-center gap-2 rounded-md border border-[var(--hv-login-field-border)] bg-[var(--hv-login-field-bg)] px-3 py-2 focus-within:border-[var(--hv-login-accent)]">
          <IconLock size={19} strokeWidth={1.8} class="text-[var(--hv-login-muted)]" />
          <input id="recovery-confirm-pw" type={showNewPasswordText ? 'text' : 'password'} class="flex-1 min-w-0 border-none bg-transparent text-sm text-[var(--hv-shell-text-strong)] outline-none" bind:value={newPasswordConfirm} placeholder={t('login.reset_confirm_password_placeholder')} disabled={isResettingRecovery} required autocomplete="new-password" />
        </div>
      </div>
      {#if recoveryResetError}<p class="m-0 mb-2 text-xs text-[var(--hv-login-error)]" role="alert" data-testid="login-reset-error">{recoveryResetError}</p>{/if}
      <Button variant="primary" class={ctaClass} size="lg" fullWidth type="submit" disabled={isResettingRecovery} data-testid="login-recovery-submit">
        {#if isResettingRecovery}<div class="hv-spinner"></div><span>{t('login.signing_in')}</span>{:else}<span>{t('login.recovery_modal_submit')}</span>{/if}
      </Button>
    </form>
  {/snippet}
</Modal>