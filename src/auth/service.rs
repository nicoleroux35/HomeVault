/* =============================================================================
 * File          : service.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 10/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   The core authentication service: login with a per-account lockout that
 *   expires on its own (and a per-client-IP throttle against password
 *   spraying), session creation and validation (24 h, or 30 days with
 *   "remember me"), two-factor authentication (TOTP plus backup codes),
 *   password strength and history policy, and the numeric recovery-code
 *   "forgot password" flow. Beyond HomeVault's own accounts it also accepts
 *   host system accounts: these authenticate through the system's PAM stack,
 *   get a mirrored row in the users table, and inherit admin rights from
 *   their host groups.
 *
 * Dependencies:
 *   - argon2 (>= 0.6)
 *   - chrono (>= 0.4)
 *   - hmac (>= 0.13)
 *   - rand (>= 0.10)
 *   - serde_json (>= 1.0)
 *   - sha1 (>= 0.11)
 *   - sqlx (>= 0.9)
 *   - thiserror (>= 2)
 *   - tokio (>= 1.52)
 *
 * Usage:
 *   Built once at startup (AppState.auth) and used by the auth handlers
 *   (src/handlers/auth.rs) and the require_auth / require_admin checks
 *   (src/handlers/admin_guard.rs); sessions are validated on every
 *   protected request.
 * =============================================================================
 */

//! Authentication and account management service.
//!
//! Covers login (with lockout after repeated failures), session creation and
//! validation, two-factor authentication (TOTP + backup codes), password
//! policy and history, and the email-free numeric recovery code flow.
//! HomeVault database accounts are the primary path; host (PAM) accounts are
//! also accepted — they authenticate against the system's PAM stack, are
//! mirrored into the `users` table with a sentinel password hash, and derive
//! their admin status from the **application** admin group
//! (`homevault_admin`), not from host-root groups (`sudo`/`wheel`).

use super::models::{Session, User};
use crate::storage::database::ADMIN_GROUP_NAME;
use crate::storage::models::{ADMIN_ROLE_ID, PAM_PROVISIONED_HASH, USER_ROLE_ID};
use crate::storage::{
    is_expired, Database, LoginAttemptRepository, PasswordHistoryRepository,
    PasswordPolicyRepository, PasswordRecoveryCodeRepository, SessionRepository, User2faRepository,
    UserRepository,
};
use crate::utils::process::run_timed;
use chrono::{Duration, Utc};
use std::sync::Arc;
use thiserror::Error;

/// Deadline on one host-account probe on the authentication path (`python3`
/// running PyPAM, `id -un`, `id -Gn`).
///
/// A PyPAM module backed by an unreachable service blocks indefinitely, and
/// `id` behind a dead NSS backend does the same — either one would hold a
/// login request open with no ceiling (ROADMAP X.9).
const PAM_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// [`run_timed`] with the authentication probe budget, returning the error
/// string so the call sites keep their `Ok(out)` / `_` shape.
fn pam_run(cmd: &mut std::process::Command) -> Result<std::process::Output, String> {
    run_timed(cmd, PAM_PROBE_TIMEOUT)
}

const MAX_USERS: usize = 100;
const SESSION_LIFETIME_SECONDS: i64 = 86400;
/// Session lifetime granted when the user checks "remember me" at login.
const REMEMBER_ME_SESSION_LIFETIME_SECONDS: i64 = 30 * 86400;
const MAX_LOGIN_ATTEMPTS: u32 = 5;
const LOCKOUT_DURATION_SECONDS: i64 = 300;
const PASSWORD_HISTORY_SIZE: usize = 5;
/// Delegates to the single shared policy in [`crate::setup::SetupService`]
/// (12 characters, mixed case + digit, no compromised/obvious password, no
/// long repeated run) so the first-run admin, an admin-created user and a
/// password change can never disagree about what "strong enough" means.
const MIN_PASSWORD_LENGTH: usize = crate::setup::SetupService::MIN_PASSWORD_LEN;
/// Number of 4-digit groups in a generated recovery code. 8 groups = 32 digits
/// ≈ 106 bits of entropy (log2(10^32)), comfortably above the 96-bit target.
const RECOVERY_CODE_GROUPS: usize = 8;
/// Failed recovery-code attempts allowed within [`RECOVERY_CODE_WINDOW_SECONDS`]
/// before further attempts are refused. Brute-forcing a 106-bit code is
/// infeasible regardless; this is only defence-in-depth against online guessing.
const MAX_RECOVERY_CODE_ATTEMPTS: i64 = 5;
const RECOVERY_CODE_WINDOW_SECONDS: i64 = 900;

#[derive(Error, Debug)]
pub enum AuthError {
    #[error("User not found")]
    UserNotFound,
    #[error("User already exists")]
    UserAlreadyExists,
    #[error("Invalid password")]
    InvalidPassword,
    #[error("User locked")]
    UserLocked,
    #[error("Account expired")]
    AccountExpired,
    #[error("Session not found")]
    SessionNotFound,
    #[error("Session expired")]
    SessionExpired,
    #[error("Database error: {0}")]
    Database(String),
    #[error("Limit exceeded")]
    LimitExceeded,
    #[error("Password hashing error: {0}")]
    HashingError(String),
    #[error("Too many login attempts")]
    TooManyAttempts,
    #[error("Account temporarily locked")]
    AccountLocked,
    #[error("Password does not meet requirements")]
    WeakPassword,
    #[error("Password was used recently")]
    PasswordReused,
    #[error("2FA code required")]
    TwoFactorRequired,
    #[error("Invalid 2FA code")]
    InvalidTwoFactorCode,
    #[error("Invalid role: must be 1 (user) or 2 (admin)")]
    InvalidRole,
    #[error("Invalid recovery code")]
    InvalidRecoveryCode,
    #[error("Too many recovery attempts")]
    TooManyRecoveryAttempts,
    #[error("Host account update failed: {0}")]
    HostSync(String),
    #[error("Enter a valid e-mail address")]
    InvalidEmail,
}

impl From<crate::storage::DbError> for AuthError {
    fn from(err: crate::storage::DbError) -> Self {
        AuthError::Database(err.to_string())
    }
}

impl From<sqlx::Error> for AuthError {
    fn from(err: sqlx::Error) -> Self {
        AuthError::Database(err.to_string())
    }
}

#[derive(Clone)]
pub struct AuthService {
    pool: Arc<sqlx::SqlitePool>,
    /// Per-client-IP throttle for authentication attempts.
    ///
    /// The per-account counter ([`MAX_LOGIN_ATTEMPTS`]) stops a brute force on
    /// one account, but on its own it is *only* per account: an attacker
    /// spraying one password across many usernames never trips it, and a flood
    /// of attempts spread over different accounts was unlimited. This is the
    /// missing other axis. Both windows are checked on every attempt:
    /// 30 per minute and 120 per hour, per client IP.
    login_ip_limiter: Arc<crate::middleware::rate_limit::RateLimitState>,
    login_ip_hourly_limiter: Arc<crate::middleware::rate_limit::RateLimitState>,
}

/// Parse a debug-only E2E ceiling override. Anything unusable (absent, not a
/// number, zero) falls back to the shipped constant, so a typo can never make
/// the limiter stricter or unlimited by accident.
fn parse_override(raw: Option<&str>, fallback: u32) -> u32 {
    raw.and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(fallback)
}

/// Debug builds read `var` and let the E2E harness raise one ceiling; release
/// builds always return `fallback`, so a stray environment variable can never
/// loosen authentication in production.
fn debug_override(var: &str, fallback: u32) -> u32 {
    if !cfg!(debug_assertions) {
        return fallback;
    }
    parse_override(std::env::var(var).ok().as_deref(), fallback)
}

impl AuthService {
    /// Authentication attempts allowed per client IP inside one minute.
    pub const LOGIN_IP_MAX_PER_MINUTE: u32 = 30;
    /// Authentication attempts allowed per client IP inside one hour.
    pub const LOGIN_IP_MAX_PER_HOUR: u32 = 120;

    pub fn new(db: Database) -> Self {
        // The full E2E suite logs in hundreds of times from one IP in a
        // single run; the production ceilings (30/minute, 120/hour) lock the
        // suite out of its own server. Debug builds honour explicit overrides
        // so the harness can raise exactly those ceilings; release builds
        // always use the constants.
        let per_minute_max = debug_override(
            "HOMEVAULT_E2E_LOGIN_IP_MAX_PER_MINUTE",
            Self::LOGIN_IP_MAX_PER_MINUTE,
        );
        let hourly_max = debug_override(
            "HOMEVAULT_E2E_LOGIN_IP_MAX_PER_HOUR",
            Self::LOGIN_IP_MAX_PER_HOUR,
        );
        Self {
            pool: db.pool(),
            login_ip_limiter: Arc::new(crate::middleware::rate_limit::RateLimitState::new(
                per_minute_max,
                60,
            )),
            login_ip_hourly_limiter: Arc::new(crate::middleware::rate_limit::RateLimitState::new(
                hourly_max, 3600,
            )),
        }
    }

    pub async fn init(&self) -> Result<(), AuthError> {
        let session_repo = SessionRepository::new(Arc::clone(&self.pool));
        session_repo.delete_expired().await?;
        self.revoke_expired_account_sessions().await?;

        let login_attempt_repo = LoginAttemptRepository::new(Arc::clone(&self.pool));
        login_attempt_repo.prune_old_entries(7).await?;

        Ok(())
    }

    /// Sessions of accounts past their admin-set expiry horizon die with the
    /// account: a scheduler calls this (boot + a periodic loop), so a session
    /// an account already held is gone at most one sweep after the horizon.
    /// Sign-in is refused immediately and independently (see
    /// `authenticate`), this is the "deactivation path" for live sessions.
    pub async fn revoke_expired_account_sessions(&self) -> Result<u64, AuthError> {
        let session_repo = SessionRepository::new(Arc::clone(&self.pool));
        let deleted = session_repo.revoke_expired_user_sessions().await?;
        if deleted > 0 {
            tracing::info!(deleted, "Revoked sessions of expired accounts");
        }
        Ok(deleted)
    }

    pub async fn close(&self) -> Result<(), AuthError> {
        Ok(())
    }

    async fn check_rate_limit(&self, username: &str) -> Result<(), AuthError> {
        let login_attempt_repo = LoginAttemptRepository::new(Arc::clone(&self.pool));
        let count = login_attempt_repo
            .get_attempts_count(username, LOCKOUT_DURATION_SECONDS)
            .await?;

        if count >= MAX_LOGIN_ATTEMPTS as i64 {
            return Err(AuthError::TooManyAttempts);
        }

        Ok(())
    }

    /// Per-client-IP throttle, the axis the per-account counter cannot cover:
    /// one password tried against many usernames, or a plain flood.
    ///
    /// Returns [`AuthError::TooManyAttempts`] once either window is exhausted.
    /// The key is the caller-supplied client IP, which the handlers derive from
    /// the TCP peer (see `handlers::auth::client_ip`) — never from a
    /// client-settable header alone.
    pub fn check_ip_rate_limit(&self, ip_address: &str) -> Result<(), AuthError> {
        let key = if ip_address.trim().is_empty() {
            "unknown"
        } else {
            ip_address
        };
        self.login_ip_limiter.check_rate_limit(key).map_err(|_| {
            tracing::warn!(ip = %key, "Authentication rate limit exceeded for this client IP");
            AuthError::TooManyAttempts
        })?;
        self.login_ip_hourly_limiter
            .check_rate_limit(key)
            .map_err(|_| {
                tracing::warn!(
                    ip = %key,
                    "Authentication hourly rate limit exceeded for this client IP"
                );
                AuthError::TooManyAttempts
            })?;
        Ok(())
    }

    /// Locks an account automatically and records when the lock expires.
    ///
    /// `locked_until` is what separates this from an admin lock: an automatic
    /// lock lifts itself, a deliberate one (no `locked_until`) does not.
    async fn lock_account_temporarily(&self, username: &str) -> Result<(), AuthError> {
        let until = Utc::now() + chrono::Duration::seconds(LOCKOUT_DURATION_SECONDS);
        sqlx::query("UPDATE users SET locked = 1, locked_until = ? WHERE username = ?")
            .bind(until.to_rfc3339())
            .bind(username)
            .execute(self.pool.as_ref())
            .await?;
        Ok(())
    }

    /// Lifts an automatic lock once its expiry has passed.
    ///
    /// Returns `true` when the account is now usable. A permanent lock (no
    /// `locked_until`, i.e. an admin action) is never lifted here — it returns
    /// `false` and the caller keeps refusing the login.
    async fn release_expired_temporary_lock(&self, username: &str) -> Result<bool, AuthError> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT locked_until FROM users WHERE username = ?")
                .bind(username)
                .fetch_optional(self.pool.as_ref())
                .await?;

        let Some((locked_until,)) = row else {
            return Ok(false);
        };
        let Some(locked_until) = locked_until else {
            // No expiry: a deliberate, permanent lock. Only an admin lifts it.
            return Ok(false);
        };

        let expired = chrono::DateTime::parse_from_rfc3339(&locked_until)
            .map(|until| until.with_timezone(&Utc) <= Utc::now())
            .unwrap_or(true);
        if !expired {
            return Ok(false);
        }

        sqlx::query("UPDATE users SET locked = 0, locked_until = NULL WHERE username = ?")
            .bind(username)
            .execute(self.pool.as_ref())
            .await?;
        self.clear_failed_attempts(username).await?;
        tracing::info!(username = %username, "Temporary account lock expired; account unlocked");
        Ok(true)
    }

    /// Clears an automatic lock after a successful authentication, if one is
    /// still recorded (e.g. it expired between the check and the password
    /// verification). A permanent lock is deliberately left untouched.
    async fn clear_temporary_lock(&self, username: &str) -> Result<(), AuthError> {
        sqlx::query(
            "UPDATE users SET locked = 0, locked_until = NULL WHERE username = ? AND locked_until IS NOT NULL",
        )
        .bind(username)
        .execute(self.pool.as_ref())
        .await?;
        Ok(())
    }

    async fn record_failed_attempt(
        &self,
        username: &str,
        ip_address: &str,
        user_agent: Option<&str>,
    ) -> Result<(), AuthError> {
        let login_attempt_repo = LoginAttemptRepository::new(Arc::clone(&self.pool));
        login_attempt_repo
            .record_attempt(username, ip_address, false, user_agent)
            .await?;

        let count = login_attempt_repo
            .get_attempts_count(username, LOCKOUT_DURATION_SECONDS)
            .await?;
        if count >= MAX_LOGIN_ATTEMPTS as i64 {
            // Automatic lock WITH an expiry: five wrong passwords must not
            // brick the account for good (there is no support desk on a NAS,
            // and the only admin may be the locked account).
            self.lock_account_temporarily(username).await?;
            return Err(AuthError::AccountLocked);
        }

        Ok(())
    }

    async fn clear_failed_attempts(&self, username: &str) -> Result<(), AuthError> {
        let login_attempt_repo = LoginAttemptRepository::new(Arc::clone(&self.pool));
        login_attempt_repo.clear_attempts(username).await?;
        Ok(())
    }

    /// Record a successful login for the audit history. Failures are tracked
    /// by [`Self::authenticate`]; this is called from the login handlers once
    /// a session has actually been issued.
    pub async fn record_successful_attempt(
        &self,
        username: &str,
        ip_address: &str,
        user_agent: Option<&str>,
    ) -> Result<(), AuthError> {
        let login_attempt_repo = LoginAttemptRepository::new(Arc::clone(&self.pool));
        login_attempt_repo
            .record_attempt(username, ip_address, true, user_agent)
            .await?;
        Ok(())
    }

    fn validate_password_strength(&self, password: &str) -> Result<(), AuthError> {
        if password.len() < MIN_PASSWORD_LENGTH {
            return Err(AuthError::WeakPassword);
        }

        let has_uppercase = password.chars().any(|c| c.is_uppercase());
        let has_lowercase = password.chars().any(|c| c.is_lowercase());
        let has_digit = password.chars().any(|c| c.is_ascii_digit());

        if !has_uppercase || !has_lowercase || !has_digit {
            return Err(AuthError::WeakPassword);
        }

        // Same shared policy the Setup Wizard uses: compromised / obvious
        // passwords and long repeated runs are refused even when they satisfy
        // the composition rules above.
        if crate::setup::SetupService::is_banned_password(password)
            || crate::setup::SetupService::has_long_repeated_run(password)
        {
            return Err(AuthError::WeakPassword);
        }

        Ok(())
    }

    async fn check_password_history(
        &self,
        password: &str,
        username: &str,
    ) -> Result<(), AuthError> {
        let password_history_repo = PasswordHistoryRepository::new(Arc::clone(&self.pool));
        let history = password_history_repo
            .get_history(username, PASSWORD_HISTORY_SIZE)
            .await?;

        for old_hash in &history {
            if self.verify_password(password, old_hash) {
                return Err(AuthError::PasswordReused);
            }
        }

        Ok(())
    }

    async fn add_password_to_history(
        &self,
        username: &str,
        password_hash: &str,
    ) -> Result<(), AuthError> {
        let password_history_repo = PasswordHistoryRepository::new(Arc::clone(&self.pool));
        password_history_repo
            .add_entry(username, password_hash)
            .await?;
        password_history_repo
            .prune_old_entries(username, PASSWORD_HISTORY_SIZE)
            .await?;
        Ok(())
    }

    pub async fn is_2fa_enabled(&self, username: &str) -> Result<bool, AuthError> {
        let user_2fa_repo = User2faRepository::new(Arc::clone(&self.pool));
        let user_2fa = user_2fa_repo.get_by_username(username).await?;

        Ok(user_2fa.map(|u| u.enabled).unwrap_or(false))
    }

    pub async fn generate_totp_secret(
        &self,
        username: &str,
    ) -> Result<(String, String), AuthError> {
        let secret: Vec<u8> = (0..20).map(|_| rand::random::<u8>()).collect();
        let secret_b32 = Self::encode_base32(&secret);

        let issuer = "HomeVault";
        let otpauth_url = format!(
            "otpauth://totp/{}:{}?secret={}&issuer={}&algorithm=SHA1&digits=6&period=30",
            issuer, username, secret_b32, issuer
        );

        Ok((secret_b32, otpauth_url))
    }

    /// Verify a 6-digit TOTP code against the user's stored secret.
    ///
    /// Accepts a window of −1..=1 time step around `now` — RFC 6238's
    /// recommended tolerance, and the same window the first-run setup check
    /// ([`verify_totp_code_with_secret`]) has always used. Before 2026-10-18
    /// this only looked forward (0..=1), so a code displayed by the
    /// authenticator in the last seconds of a period was rejected the moment
    /// the window rolled — for a slow typist, a race with every keystroke
    /// after "generate code". The extra past window widens the accepted set
    /// by one code out of a million and matches every mainstream
    /// implementation's behaviour.
    pub async fn verify_totp_code(&self, username: &str, code: &str) -> Result<bool, AuthError> {
        let user_2fa_repo = User2faRepository::new(Arc::clone(&self.pool));
        let user_2fa = user_2fa_repo
            .get_by_username(username)
            .await?
            .ok_or(AuthError::UserNotFound)?;

        let secret = &user_2fa.totp_secret;
        let code_u64 = match code.parse::<u64>() {
            Ok(c) => c,
            Err(_) => return Ok(false),
        };

        let current_time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let current_step = (current_time / 30) as i64;
        for offset in -1..=1 {
            let check_time = (current_step + offset).max(0) as u64;
            let expected = Self::generate_totp(secret, check_time);
            if expected == code_u64 {
                return Ok(true);
            }
        }

        Ok(false)
    }

    pub async fn enable_2fa(&self, username: &str, secret: &str) -> Result<Vec<String>, AuthError> {
        let user_2fa_repo = User2faRepository::new(Arc::clone(&self.pool));

        let backup_codes = User2faRepository::generate_backup_codes(8);
        let backup_codes_json = serde_json::to_string(&backup_codes).unwrap_or_default();

        user_2fa_repo
            .save(username, secret, &backup_codes_json)
            .await?;

        Ok(backup_codes)
    }

    /// Verify a TOTP code against a raw base32 secret that has not been stored
    /// yet, as used by the first-run Setup Wizard before the admin account
    /// exists (the secret is generated client-side at the password step; the
    /// final, authoritative check runs again inside `handle_setup`).
    ///
    /// Accepts a window of −1..=1 time step around `now`, mirroring
    /// [`verify_totp_code`]: the wizard generates the secret and collects the
    /// code up to a full period before the account is created, so a code
    /// produced by the authenticator right at the edge of a period must not be
    /// rejected a moment later.
    pub fn verify_totp_code_with_secret(secret: &str, code: &str) -> bool {
        let code_u64 = match code.parse::<u64>() {
            Ok(c) => c,
            Err(_) => return false,
        };

        let current_time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let base_step = current_time / 30;

        for step in base_step.saturating_sub(1)..=base_step.saturating_add(1) {
            if Self::generate_totp(secret, step) == code_u64 {
                return true;
            }
        }

        false
    }

    pub async fn disable_2fa(&self, username: &str) -> Result<(), AuthError> {
        let user_2fa_repo = User2faRepository::new(Arc::clone(&self.pool));

        let user_2fa = user_2fa_repo.get_by_username(username).await?;
        if user_2fa.is_none() {
            return Ok(());
        }

        user_2fa_repo.delete(username).await?;
        Ok(())
    }

    pub async fn get_backup_codes(&self, username: &str) -> Result<Vec<String>, AuthError> {
        let user_2fa_repo = User2faRepository::new(Arc::clone(&self.pool));
        let user_2fa = user_2fa_repo
            .get_by_username(username)
            .await?
            .ok_or(AuthError::UserNotFound)?;

        let codes: Vec<String> = user_2fa
            .backup_codes
            .and_then(|c| serde_json::from_str(&c).ok())
            .unwrap_or_default();

        Ok(codes)
    }

    pub async fn verify_backup_code(&self, username: &str, code: &str) -> Result<bool, AuthError> {
        let user_2fa_repo = User2faRepository::new(Arc::clone(&self.pool));
        let result = user_2fa_repo.mark_backup_code_used(username, code).await?;
        Ok(result)
    }

    pub async fn authenticate(
        &self,
        username: &str,
        password: &str,
        ip_address: &str,
        user_agent: Option<&str>,
    ) -> Result<bool, AuthError> {
        self.check_ip_rate_limit(ip_address)?;
        self.check_rate_limit(username).await?;

        let user_repo = UserRepository::new(Arc::clone(&self.pool));
        let user = user_repo.find_by_username(username).await?;

        match user {
            Some(user) => {
                // An automatic lock lifts itself once its expiry has passed; a
                // permanent one (admin action) never does, and is reported as
                // such below.
                if user.locked && !self.release_expired_temporary_lock(username).await? {
                    return Err(AuthError::UserLocked);
                }

                // Expiry is checked before the password is even verified: no
                // feedback about credential correctness, and no lockout-ladder
                // footprint, for an account past its horizon. This also covers
                // the PAM fall-through below — an expired account cannot use
                // its host password either.
                if user.is_expired_at(Utc::now()) {
                    return Err(AuthError::AccountExpired);
                }

                if self.verify_password(password, &user.password_hash) {
                    self.clear_failed_attempts(username).await?;
                    self.clear_temporary_lock(username).await?;
                    return Ok(true);
                }

                // A host/PAM account provisioned on a previous login keeps a
                // sentinel hash it can never match — its real credential lives
                // in the host's PAM stack, so fall through to that.
                if user.password_hash == PAM_PROVISIONED_HASH
                    && Self::authenticate_with_pam(username, password)
                {
                    self.ensure_pam_user_row(username).await?;
                    self.clear_failed_attempts(username).await?;
                    self.clear_temporary_lock(username).await?;
                    return Ok(true);
                }

                self.record_failed_attempt(username, ip_address, user_agent)
                    .await?;
                Err(AuthError::InvalidPassword)
            }
            None => {
                // Fallback: authenticate against the host's PAM stack so any
                // Linux account on the server can log in. Gate on a fast
                // `id`-based existence check first — otherwise every bad
                // *username* pays for a `python3` spawn plus `pam_unix`'s
                // multi-second authentication-failure delay.
                let is_host_account = {
                    let uname = username.to_string();
                    tokio::task::spawn_blocking(move || Self::is_system_user(&uname))
                        .await
                        .unwrap_or(false)
                };

                if is_host_account && Self::authenticate_with_pam(username, password) {
                    // Persist a minimal `users` row: `sessions.username` (and
                    // many other tables) have a FK to `users`, so without this
                    // `create_session` fails outright for a host account.
                    self.ensure_pam_user_row(username).await?;
                    self.clear_failed_attempts(username).await?;
                    Ok(true)
                } else {
                    self.record_failed_attempt(username, ip_address, user_agent)
                        .await?;
                    Err(AuthError::InvalidPassword)
                }
            }
        }
    }

    /// Sentinel `password_hash` for host/PAM accounts that HomeVault mirrors
    /// into its own `users` table. It is not a valid Argon2 PHC string, so
    /// `verify_password` can never accept it — these accounts authenticate
    /// only through [`Self::authenticate_with_pam`].
    ///
    /// Upserts the row on every PAM login so the mirrored `role_id` tracks the
    /// account's *current* application-admin membership
    /// (`homevault_admin`), never host-root membership (`sudo`/`wheel`).
    async fn ensure_pam_user_row(&self, username: &str) -> Result<(), AuthError> {
        let is_admin = Self::user_belongs_to_admin_group(username)
            .await
            .unwrap_or(false);
        let role_id = if is_admin {
            ADMIN_ROLE_ID
        } else {
            USER_ROLE_ID
        };

        sqlx::query(
            "INSERT INTO users (username, password_hash, fullname, email, role_id, locked, created_at, avatar_seed)
             VALUES (?, ?, '', '', ?, 0, ?, ?)
             ON CONFLICT(username) DO UPDATE SET role_id = excluded.role_id",
        )
        .bind(username)
        .bind(PAM_PROVISIONED_HASH)
        .bind(role_id)
        .bind(Utc::now().to_rfc3339())
        .bind(crate::avatars::generate_random_seed())
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| AuthError::Database(e.to_string()))?;

        Ok(())
    }

    fn authenticate_with_pam(username: &str, password: &str) -> bool {
        use std::process::Command;

        // Escape the credentials for safe inclusion in the Python source.
        let username_py = username.replace('\\', "\\\\").replace('\'', "\\'");
        let password_py = password.replace('\\', "\\\\").replace('\'', "\\'");

        let script = format!(
            r#"
import sys
try:
    import PAM as pam

    _pwd = '{password}'
    _user = '{username}'
    _supplied = False

    def _conv(auth, query_list, _userdata):
        global _supplied
        resp = []
        for q, t in query_list:
            if t in (pam.PAM_PROMPT_ECHO_OFF, pam.PAM_PROMPT_ECHO_ON):
                if _supplied:
                    return None
                _supplied = True
                resp.append((_pwd, 0))
            else:
                resp.append(('', 0))
        return resp

    auth = pam.pam()
    auth.start('login')
    auth.set_item(pam.PAM_USER, _user)
    auth.set_item(pam.PAM_CONV, _conv)
    try:
        # PyPAM's authenticate() returns None on success and raises
        # PAM.error on failure -- its return value must NOT be tested
        # (the old `sys.exit(0 if ok else 1)` rejected every valid login
        # because `ok` was always None).
        auth.authenticate()
        sys.exit(0)
    except Exception:
        sys.exit(1)
except Exception as e:
    sys.stderr.write(str(e))
    sys.exit(2)
"#,
            username = username_py,
            password = password_py,
        );

        // Bounded: a PyPAM module whose backing service is unreachable (a
        // stopped `sssd`, an LDAP server that stopped answering) blocks the
        // helper for ever, and this runs on the login path (ROADMAP X.9).
        let output = pam_run(Command::new("python3").args(["-c", &script]));

        match output {
            Ok(out) => {
                if !out.status.success() {
                    tracing::debug!(
                        "PAM auth failed for {}: stderr={}",
                        username,
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
                out.status.success()
            }
            Err(why) => {
                // A timeout is *not* a wrong password: say so at debug level so
                // the operator can tell them apart.
                tracing::debug!("PAM auth for {} did not complete: {why}", username);
                false
            }
        }
    }

    pub async fn authenticate_with_2fa(
        &self,
        username: &str,
        password: &str,
        totp_code: &str,
        ip_address: &str,
        remember_me: bool,
        user_agent: Option<&str>,
    ) -> Result<Session, AuthError> {
        let valid = self
            .authenticate(username, password, ip_address, user_agent)
            .await?;

        if !valid {
            return Err(AuthError::InvalidPassword);
        }

        let two_fa_enabled = self.is_2fa_enabled(username).await?;
        if two_fa_enabled {
            let code_valid = self.verify_totp_code(username, totp_code).await?;

            if !code_valid {
                let backup_valid = self.verify_backup_code(username, totp_code).await?;
                if !backup_valid {
                    // TOTP/backup-code mismatch — audit it as a failed login
                    // without tripping the password-lockout counter.
                    let login_attempt_repo = LoginAttemptRepository::new(Arc::clone(&self.pool));
                    login_attempt_repo
                        .record_attempt(username, ip_address, false, user_agent)
                        .await?;
                    return Err(AuthError::InvalidTwoFactorCode);
                }
            }
        }

        let session = self
            .create_session(username.to_string(), ip_address.to_string(), remember_me)
            .await?;
        self.record_successful_attempt(username, ip_address, user_agent)
            .await?;
        Ok(session)
    }

    pub async fn get_user(&self, username: &str) -> Result<User, AuthError> {
        let user_repo = UserRepository::new(Arc::clone(&self.pool));
        user_repo
            .find_by_username(username)
            .await?
            .ok_or(AuthError::UserNotFound)
    }

    pub async fn create_user(
        &self,
        username: String,
        password: String,
        fullname: String,
        email: String,
        role_id: i64,
    ) -> Result<(), AuthError> {
        self.validate_password_strength(&password)?;

        if role_id != USER_ROLE_ID && role_id != ADMIN_ROLE_ID {
            return Err(AuthError::InvalidRole);
        }

        let user_repo = UserRepository::new(Arc::clone(&self.pool));

        let count = user_repo.count().await?;
        if count >= MAX_USERS as i64 {
            return Err(AuthError::LimitExceeded);
        }

        let existing = user_repo.find_by_username(&username).await?;
        if existing.is_some() {
            return Err(AuthError::UserAlreadyExists);
        }

        let password_hash = self
            .hash_password(&password)
            .map_err(AuthError::HashingError)?;

        let user = User {
            username: username.clone(),
            password_hash,
            fullname,
            email,
            role_id,
            locked: false,
            created_at: Utc::now(),
            avatar_seed: String::new(),
            // The password was chosen or generated by the admin who called
            // this, not by its owner: the owner must change it at their first
            // sign-in (see `middleware::password_change_guard`).
            must_change_password: true,
            // Accounts the admin provisions start without a horizon; only a
            // deliberate `PUT /users/{u}/expiry` ever sets one.
            expires_at: None,
        };

        if let Err(e) = user_repo.create(&user).await {
            // Two concurrent creations race past the existence check above; the
            // second one hit the UNIQUE index and used to surface as
            // "Database error: ... UNIQUE constraint failed" in the UI.
            let text = e.to_string();
            if text.contains("UNIQUE constraint failed") && text.contains("username") {
                return Err(AuthError::UserAlreadyExists);
            }
            return Err(AuthError::Database(text));
        }
        self.add_password_to_history(&username, &user.password_hash)
            .await?;

        // A HomeVault account is database-only until a protocol needs a Unix
        // identity. Provision it now, while the plaintext password is still
        // available: Samba's passdb cannot be fed an Argon2 hash later, and a
        // user created today must be able to open an SMB/FTP session without
        // the admin having to run `smbpasswd` by hand. The systemd unit sets
        // `HV_HOST_SYNC=1`; a bare test/dev process does not shell out to
        // `useradd`/`smbpasswd` for every in-memory account.
        if crate::host_accounts::host_sync_enabled() {
            if let Err(e) =
                crate::host_accounts::HostAccountService::ensure_linux_account(&username).await
            {
                tracing::warn!(
                    "User '{}' created but no Linux account could be provisioned: {}",
                    username,
                    e
                );
            }
            if let Err(e) =
                crate::host_accounts::HostAccountService::set_password(&username, &password).await
            {
                tracing::warn!(
                    "User '{}' created but the Linux password could not be set: {}",
                    username,
                    e
                );
            }
            if let Err(e) =
                crate::host_accounts::HostAccountService::set_samba_password(&username, &password)
                    .await
            {
                tracing::warn!(
                    "User '{}' created but no Samba credential could be provisioned: {}",
                    username,
                    e
                );
            }
        }

        Ok(())
    }

    pub async fn delete_user(&self, username: &str) -> Result<(), AuthError> {
        let user_repo = UserRepository::new(Arc::clone(&self.pool));

        let existing = user_repo.find_by_username(username).await?;
        if existing.is_none() {
            return Err(AuthError::UserNotFound);
        }

        user_repo.delete(username).await?;

        let password_history_repo = PasswordHistoryRepository::new(Arc::clone(&self.pool));
        password_history_repo.prune_old_entries(username, 0).await?;

        let user_2fa_repo = User2faRepository::new(Arc::clone(&self.pool));
        let _ = user_2fa_repo.delete(username).await;

        Ok(())
    }

    pub async fn create_session(
        &self,
        username: String,
        ip_address: String,
        remember_me: bool,
    ) -> Result<Session, AuthError> {
        let user_repo = UserRepository::new(Arc::clone(&self.pool));
        let session_repo = SessionRepository::new(Arc::clone(&self.pool));

        let user = user_repo.find_by_username(&username).await?;

        let is_admin = if let Some(u) = user {
            u.role_id == ADMIN_ROLE_ID
        } else if Self::is_system_user(&username) {
            // The user is not in the HomeVault DB but authenticated via PAM.
            // Grant application admin privileges only when the account is in
            // `homevault_admin`; host-root groups are a separate concern.
            Self::user_belongs_to_admin_group(&username)
                .await
                .unwrap_or(false)
        } else {
            false
        };

        let token = self.generate_token();
        let csrf_token = self.generate_token();
        let now = Utc::now();
        let lifetime_seconds = if remember_me {
            REMEMBER_ME_SESSION_LIFETIME_SECONDS
        } else {
            SESSION_LIFETIME_SECONDS
        };

        let session = Session {
            token: token.clone(),
            username: username.clone(),
            ip_address,
            csrf_token,
            created_at: now,
            expires_at: now + Duration::seconds(lifetime_seconds),
            is_admin,
        };

        session_repo.create(&session).await?;
        Ok(session)
    }

    /// Returns true if `username` exists as an account on the host system
    /// (i.e. has an entry in /etc/passwd or is resolvable via `id`).
    pub fn is_system_user(username: &str) -> bool {
        use std::process::Command;

        // Reject obviously invalid usernames early to avoid shelling out.
        if username.is_empty()
            || username.len() > 32
            || !username
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
        {
            return false;
        }

        pam_run(Command::new("id").args(["-un", username]))
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Returns true if the system user belongs to the **application** admin
    /// group (`homevault_admin`). Host-root groups (`homevault_hostadmin`,
    /// `sudo`, `wheel`) deliberately do **not** grant HomeVault admin: an
    /// operator who needs a root shell gets one from the host, not from the
    /// appliance's web UI (DSM7's `administrators` vs `wheel` split).
    async fn user_belongs_to_admin_group(username: &str) -> Result<bool, AuthError> {
        use std::process::Command;

        let username = username.to_string();
        let output = tokio::task::spawn_blocking(move || {
            pam_run(Command::new("id").args(["-Gn", &username]))
        })
        .await
        .map_err(|e| AuthError::Database(e.to_string()))?
        .map_err(AuthError::Database)?;

        if !output.status.success() {
            // `id` failed — treat as a regular user rather than granting
            // admin, which is the safer default.
            return Ok(false);
        }

        let groups_output = String::from_utf8_lossy(&output.stdout);
        Ok(groups_output
            .split_whitespace()
            .any(|g| g == ADMIN_GROUP_NAME))
    }

    pub async fn get_session(&self, token: &str) -> Result<Session, AuthError> {
        let session_repo = SessionRepository::new(Arc::clone(&self.pool));

        let session = session_repo.find_by_token(token).await?;

        match session {
            Some(mut session) => {
                if session.expires_at < Utc::now() {
                    return Err(AuthError::SessionExpired);
                }
                // `is_admin` is a snapshot taken at sign-in. Re-derive it from
                // the current role on every use: a demoted account would
                // otherwise keep admin API access for the rest of its session
                // lifetime (up to 30 days with "remember me"), which no
                // handler-side check could catch because they all read this
                // field. The lookup is the same indexed one `require_admin`
                // already pays for.
                session.is_admin = self.is_admin(&session.username).await;
                Ok(session)
            }
            None => Err(AuthError::SessionNotFound),
        }
    }

    pub async fn invalidate_session(&self, token: &str) -> Result<(), AuthError> {
        let session_repo = SessionRepository::new(Arc::clone(&self.pool));
        session_repo.delete(token).await?;
        Ok(())
    }

    pub async fn invalidate_user_sessions(&self, username: &str) -> Result<(), AuthError> {
        let session_repo = SessionRepository::new(Arc::clone(&self.pool));
        session_repo.delete_by_username(username).await?;
        Ok(())
    }

    /// Called on every `require_admin`-gated request (RAID, Docker, Restic,
    /// Storage pools, encryption, user/group management, ...). The large
    /// majority of accounts are HomeVault DB accounts created via the Setup
    /// Wizard, not host PAM accounts, so check the database first — a plain
    /// indexed SQLite lookup — and only fall back to `is_system_user`
    /// (spawns `id`) for accounts that aren't in the database at all. This
    /// mirrors the check order `create_session` already uses. The subprocess
    /// fallback itself is deported to `spawn_blocking` so it can never stall
    /// a Tokio worker thread even for a PAM account.
    pub async fn is_admin(&self, username: &str) -> bool {
        let user_repo = UserRepository::new(Arc::clone(&self.pool));
        if let Ok(Some(u)) = user_repo.find_by_username(username).await {
            return u.role_id == ADMIN_ROLE_ID;
        }

        // Not a HomeVault DB account — check whether it's a privileged host
        // (PAM) account instead.
        let uname = username.to_string();
        let is_system_user = tokio::task::spawn_blocking(move || Self::is_system_user(&uname))
            .await
            .unwrap_or(false);
        if !is_system_user {
            return false;
        }

        Self::user_belongs_to_admin_group(username)
            .await
            .unwrap_or(false)
    }

    /// Whether `username` may manage local users/groups without being an
    /// application admin (DSM's delegated "Local user and group management"
    /// role). Admins always can.
    pub async fn can_manage_accounts(&self, username: &str) -> bool {
        if self.is_admin(username).await {
            return true;
        }
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM account_managers WHERE username = ?")
            .bind(username)
            .fetch_one(self.pool.as_ref())
            .await
            .map(|n| n > 0)
            .unwrap_or(false)
    }

    /// Grant or revoke the delegated account-manager role.
    pub async fn set_account_manager(
        &self,
        username: &str,
        enabled: bool,
    ) -> Result<(), AuthError> {
        let result = if enabled {
            sqlx::query(
                "INSERT INTO account_managers (username) VALUES (?)
                 ON CONFLICT(username) DO NOTHING",
            )
            .bind(username)
            .execute(self.pool.as_ref())
            .await
        } else {
            sqlx::query("DELETE FROM account_managers WHERE username = ?")
                .bind(username)
                .execute(self.pool.as_ref())
                .await
        };
        result
            .map(|_| ())
            .map_err(|e| AuthError::Database(e.to_string()))
    }

    /// Every delegated account manager (for the Users list/detail).
    pub async fn list_account_managers(&self) -> Result<Vec<String>, AuthError> {
        sqlx::query_scalar::<_, String>("SELECT username FROM account_managers ORDER BY username")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| AuthError::Database(e.to_string()))
    }

    pub async fn validate_session_token(&self, token: &str) -> bool {
        self.get_session(token).await.is_ok()
    }

    pub async fn validate_session_csrf_token(&self, session_token: &str, csrf_token: &str) -> bool {
        if let Ok(session) = self.get_session(session_token).await {
            session.csrf_token == csrf_token
        } else {
            false
        }
    }

    pub async fn refresh_session(&self, token: &str) -> Result<(), AuthError> {
        let session_repo = SessionRepository::new(Arc::clone(&self.pool));

        let session = session_repo.find_by_token(token).await?;

        match session {
            Some(mut session) => {
                session.expires_at = Utc::now() + Duration::seconds(SESSION_LIFETIME_SECONDS);
                session_repo.delete(token).await?;
                session_repo.create(&session).await?;
                Ok(())
            }
            None => Err(AuthError::SessionNotFound),
        }
    }

    pub async fn cleanup_expired_sessions(&self) {
        let session_repo = SessionRepository::new(Arc::clone(&self.pool));
        let _ = session_repo.delete_expired().await;
    }

    pub async fn update_user(
        &self,
        username: &str,
        fullname: String,
        email: String,
    ) -> Result<(), AuthError> {
        let user_repo = UserRepository::new(Arc::clone(&self.pool));

        let mut user = user_repo
            .find_by_username(username)
            .await?
            .ok_or(AuthError::UserNotFound)?;

        // The profile e-mail is optional, but it is still an address. The
        // Account and Users forms save through a button (not a form submit),
        // so `type="email"` never runs and "pas-un-email" used to be stored
        // and then printed in the identity line. Same rule as the rescue
        // address (`identity::validate_rescue_email`), minus the "required"
        // half; surrounding spaces are dropped.
        let email = email.trim().to_string();
        if !email.is_empty() {
            crate::identity::validate_rescue_email(&email).map_err(|_| AuthError::InvalidEmail)?;
        }

        user.fullname = fullname;
        user.email = email;
        user_repo.update(&user).await?;

        Ok(())
    }

    /// Current global expiry policy, in days (`0` = never).
    pub async fn password_expiry_days(&self) -> Result<i64, AuthError> {
        PasswordPolicyRepository::new(Arc::clone(&self.pool))
            .get_expiry_days()
            .await
            .map_err(|e| AuthError::Database(e.to_string()))
    }

    /// At sign-in: if the stored policy has elapsed since the password was
    /// set, flag the account so the existing `password_change_guard` forces a
    /// change. Returns `true` when the flag was set by this call. A missing
    /// timestamp falls back to `created_at` (see the repository), and a
    /// policy of `0` is a no-op.
    pub async fn enforce_password_expiry(&self, username: &str) -> Result<bool, AuthError> {
        let repo = PasswordPolicyRepository::new(Arc::clone(&self.pool));
        let days = repo
            .get_expiry_days()
            .await
            .map_err(|e| AuthError::Database(e.to_string()))?;
        if days <= 0 {
            return Ok(false);
        }
        let changed_at = repo
            .password_changed_at(username)
            .await
            .map_err(|e| AuthError::Database(e.to_string()))?;
        let Some(changed_at) = changed_at else {
            return Ok(false);
        };
        if !is_expired(changed_at, days, Utc::now()) {
            return Ok(false);
        }
        let flagged = repo
            .mark_must_change(username)
            .await
            .map_err(|e| AuthError::Database(e.to_string()))?;
        if flagged {
            tracing::info!(
                username = %username,
                days,
                "Password expired; the account must change it at this sign-in"
            );
        }
        Ok(flagged)
    }

    pub async fn update_password(
        &self,
        username: &str,
        current_password: Option<&str>,
        new_password: &str,
        force_change: bool,
    ) -> Result<(), AuthError> {
        self.validate_password_strength(new_password)?;
        self.check_password_history(new_password, username).await?;

        let user_repo = UserRepository::new(Arc::clone(&self.pool));

        let user = user_repo
            .find_by_username(username)
            .await?
            .ok_or(AuthError::UserNotFound)?;

        if let Some(pwd) = current_password {
            if !self.verify_password(pwd, &user.password_hash) {
                return Err(AuthError::InvalidPassword);
            }
        }

        let old_hash = user.password_hash.clone();
        let new_hash = self
            .hash_password(new_password)
            .map_err(AuthError::HashingError)?;

        let mut updated_user = user;
        updated_user.password_hash = new_hash.clone();
        // `force_change` arms the next-login requirement (an admin chose this
        // password without knowing its owner's); a verified current password
        // means the owner picked it — which clears a pending requirement.
        updated_user.must_change_password = force_change;
        user_repo.update(&updated_user).await?;
        // The expiry clock restarts on every password write, including an
        // admin reset (`force_change = true`).
        PasswordPolicyRepository::new(Arc::clone(&self.pool))
            .touch_password_changed_at(username, Utc::now())
            .await
            .map_err(|e| AuthError::Database(e.to_string()))?;

        self.add_password_to_history(username, &old_hash).await?;

        // Keep the Linux account's password in step with the HomeVault one.
        // Without this, resetting a host-backed account's password left the
        // old host credential working for SSH and the web terminal — and for a
        // PAM-mirrored account (sentinel hash) the reset did nothing at all
        // until the row stopped being a mirror. Best-effort: the DB write has
        // already succeeded and is what the app authenticates against, so a
        // host hiccup is logged rather than turned into a misleading failure.
        if let Err(e) =
            crate::host_accounts::HostAccountService::set_password(username, new_password).await
        {
            tracing::warn!(
                "Password updated for '{}' but the Linux account could not follow: {}",
                username,
                e
            );
        }
        if crate::host_accounts::host_sync_enabled() {
            if let Err(e) =
                crate::host_accounts::HostAccountService::set_samba_password(username, new_password)
                    .await
            {
                tracing::warn!(
                    "Password updated for '{}' but the Samba credential could not follow: {}",
                    username,
                    e
                );
            }
        }

        let session_repo = SessionRepository::new(Arc::clone(&self.pool));
        session_repo.delete_by_username(username).await?;

        // A trusted device means "skip the second factor from this browser".
        // It was granted against the *old* password, so it must not outlive a
        // password change: otherwise a stolen laptop keeps signing in with one
        // factor after the owner rotated the credential it was trusted for.
        // Best effort — the password write already succeeded and is what
        // matters, and a device row that survives is revoked by the next
        // 2FA change anyway.
        if let Err(e) = crate::identity::DeviceStore::new(&self.pool)
            .revoke_all(username)
            .await
        {
            tracing::warn!(
                "Password updated for '{}' but its trusted devices could not be revoked: {}",
                username,
                e
            );
        }

        Ok(())
    }

    pub async fn update_role(&self, username: &str, role_id: i64) -> Result<(), AuthError> {
        if role_id != USER_ROLE_ID && role_id != ADMIN_ROLE_ID {
            return Err(AuthError::InvalidRole);
        }
        let user_repo = UserRepository::new(Arc::clone(&self.pool));

        let mut user = user_repo
            .find_by_username(username)
            .await?
            .ok_or(AuthError::UserNotFound)?;

        let old_role_id = user.role_id;
        let demoting = role_id != ADMIN_ROLE_ID && old_role_id == ADMIN_ROLE_ID;
        let promoting = role_id == ADMIN_ROLE_ID && old_role_id != ADMIN_ROLE_ID;

        // Demotion revokes the host grants FIRST, before the database row
        // changes. `is_admin` and `create_session` derive admin status from
        // `homevault_admin` membership, so a demotion that only rewrote
        // `role_id` (the pre-2026-10-21 behaviour, which cleared
        // `homevault_admin` alone) left the account with real root access
        // through `sudo`/`wheel` — and the next PAM sign-in promoted it
        // straight back to admin. Doing this first means a host failure aborts
        // with the DB still consistent with the host, instead of reporting a
        // demotion that did not happen.
        if demoting {
            match crate::host_accounts::HostAccountService::revoke_admin(username).await {
                Ok(removed) if !removed.is_empty() => tracing::info!(
                    "Demoted '{}': removed host admin group(s) {}",
                    username,
                    removed.join(", ")
                ),
                Ok(_) => {}
                Err(e) => return Err(AuthError::HostSync(e.to_string())),
            }
        }

        user.role_id = role_id;
        user_repo.update(&user).await?;

        if promoting {
            // Best-effort: the role is already the source of truth for the
            // app, and a host that cannot provision an account (missing sudo,
            // an over-long login name) must not roll the promotion back. The
            // warning names the account so it stays discoverable.
            match crate::host_accounts::HostAccountService::grant_admin(username).await {
                Ok(added) if !added.is_empty() => tracing::info!(
                    "Promoted '{}': granted host admin group(s) {}",
                    username,
                    added.join(", ")
                ),
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    "Promoted '{}' but the Linux account could not be provisioned: {}",
                    username,
                    e
                ),
            }
        }

        if demoting {
            // Sessions carry the `is_admin` flag they were created with, so
            // the demoted account would otherwise keep admin API access for
            // the rest of its session lifetime (up to 30 days with "remember
            // me"). Signing them out is the only way to make the demotion
            // immediate.
            let session_repo = SessionRepository::new(Arc::clone(&self.pool));
            session_repo.delete_by_username(username).await?;
        }

        Ok(())
    }

    pub async fn set_user_locked(&self, username: &str, locked: bool) -> Result<(), AuthError> {
        let user_repo = UserRepository::new(Arc::clone(&self.pool));

        let mut user = user_repo
            .find_by_username(username)
            .await?
            .ok_or(AuthError::UserNotFound)?;

        user.locked = locked;
        user_repo.update(&user).await?;

        // `locked_until` must follow the admin's intent, not a stale automatic
        // expiry: locking by hand clears it (a permanent lock), and unlocking by
        // hand clears it too (nothing left to expire).
        sqlx::query("UPDATE users SET locked_until = NULL WHERE username = ?")
            .bind(username)
            .execute(self.pool.as_ref())
            .await?;

        if !locked {
            self.clear_failed_attempts(username).await?;
        }

        // Lock the host credential too: the database flag stops a PAM sign-in,
        // but the same password still opened an SSH session or the web
        // terminal. Best-effort for the same reason as the password sync —
        // the account is locked in HomeVault either way, and an account with
        // no Linux user has nothing to lock.
        if let Err(e) = crate::host_accounts::HostAccountService::set_locked(username, locked).await
        {
            tracing::warn!(
                "User '{}' {} in HomeVault but the Linux account could not follow: {}",
                username,
                if locked { "locked" } else { "unlocked" },
                e
            );
        }
        if crate::host_accounts::host_sync_enabled() {
            if let Err(e) =
                crate::host_accounts::HostAccountService::set_samba_locked(username, locked).await
            {
                tracing::warn!(
                    "User '{}' {} in HomeVault but the Samba credential could not follow: {}",
                    username,
                    if locked { "locked" } else { "unlocked" },
                    e
                );
            }
        }

        Ok(())
    }

    pub async fn user_exists(&self, username: &str) -> bool {
        let user_repo = UserRepository::new(Arc::clone(&self.pool));
        user_repo
            .find_by_username(username)
            .await
            .ok()
            .flatten()
            .is_some()
    }

    pub async fn get_user_count(&self) -> Result<i64, AuthError> {
        let user_repo = UserRepository::new(Arc::clone(&self.pool));
        Ok(user_repo.count().await?)
    }

    pub async fn count_admins(&self) -> Result<i64, AuthError> {
        let user_repo = UserRepository::new(Arc::clone(&self.pool));
        Ok(user_repo.count_by_role(ADMIN_ROLE_ID).await?)
    }

    /// How many accounts can still sign in locally **as an administrator**.
    ///
    /// This is the break-glass count the directory screen shows. A principal
    /// mirrored from a directory can hold the admin role, but only a local
    /// account with its own password is guaranteed to work while the directory
    /// is unreachable — so the screen must be able to say, before anyone saves
    /// anything, "N local administrators keep their own way in".
    ///
    /// A locked account is not counted: it cannot sign in either, and counting
    /// it would turn a reassuring number into a false one.
    pub async fn count_local_admins(&self) -> i64 {
        sqlx::query_as::<_, (i64,)>(
            "SELECT COUNT(*) FROM users \
             WHERE role_id = ? AND auth_source = 'local' AND locked = 0",
        )
        .bind(ADMIN_ROLE_ID)
        .fetch_one(self.pool.as_ref())
        .await
        .map(|row| row.0)
        .unwrap_or(0)
    }

    pub async fn get_all_users(&self) -> Result<Vec<User>, AuthError> {
        let user_repo = UserRepository::new(Arc::clone(&self.pool));
        Ok(user_repo.find_all().await?)
    }

    pub async fn get_user_by_index(&self, index: i64) -> Result<Option<User>, AuthError> {
        let users = self.get_all_users().await?;
        Ok(users.into_iter().nth(index.saturating_sub(1) as usize))
    }

    pub async fn get_username_from_token(&self, token: &str) -> Option<String> {
        self.get_session(token).await.ok().map(|s| s.username)
    }

    pub fn hash_password(&self, password: &str) -> Result<String, String> {
        use argon2::password_hash::PasswordHasher;
        use argon2::Argon2;

        let argon2 = Argon2::default();

        match argon2.hash_password(password.as_bytes()) {
            Ok(hash) => Ok(hash.to_string()),
            Err(e) => Err(format!("Hashing error: {}", e)),
        }
    }

    pub fn verify_password(&self, password: &str, hash: &str) -> bool {
        use argon2::password_hash::PasswordVerifier;
        use argon2::Argon2;

        let argon2 = Argon2::default();
        argon2.verify_password(password.as_bytes(), hash).is_ok()
    }

    fn encode_base32(data: &[u8]) -> String {
        const BASE32_CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
        let mut result = String::new();
        let mut buffer = 0u64;
        let mut bits_left = 0;

        for byte in data {
            buffer = (buffer << 8) | (*byte as u64);
            bits_left += 8;

            while bits_left >= 5 {
                let index = ((buffer >> (bits_left - 5)) & 0x1F) as usize;
                result.push(BASE32_CHARS[index] as char);
                bits_left -= 5;
            }
        }

        if bits_left > 0 {
            let index = ((buffer << (5 - bits_left)) & 0x1F) as usize;
            result.push(BASE32_CHARS[index] as char);
        }

        result
    }

    fn decode_base32(data: &str) -> Result<Vec<u8>, AuthError> {
        // Maps 'A'-'Z' to 0-25 and '2'-'7' to 26-31 per RFC 4648; everything
        // else (including '0','1','8','9', which standard base32 excludes) is
        // invalid and skipped. Must stay the exact inverse of `encode_base32`'s
        // `BASE32_CHARS` alphabet, or generated TOTP secrets containing
        // 'W'-'Z' silently decode to the wrong bytes and 2FA codes never match.
        const DECODE_TABLE: [i8; 128] = [
            -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
            -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
            -1, -1, -1, -1, -1, -1, 26, 27, 28, 29, 30, 31, -1, -1, -1, -1, -1, -1, -1, -1, -1, 0,
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
            25, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
            -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        ];

        let data_upper = data.to_uppercase();
        let mut result = Vec::new();
        let mut buffer = 0u64;
        let mut bits_left = 0;

        for c in data_upper.chars() {
            let value = if c.is_ascii() {
                DECODE_TABLE[c as usize]
            } else {
                -1
            };
            if value < 0 {
                continue;
            }

            buffer = (buffer << 5) | (value as u64);
            bits_left += 5;

            while bits_left >= 8 {
                let byte = ((buffer >> (bits_left - 8)) & 0xFF) as u8;
                result.push(byte);
                bits_left -= 8;
            }
        }

        Ok(result)
    }

    fn generate_totp(secret: &str, counter: u64) -> u64 {
        let secret_bytes = match Self::decode_base32(secret) {
            Ok(bytes) => bytes,
            Err(_) => return 0,
        };

        use hmac::{Hmac, KeyInit, Mac};
        use sha1::Sha1;
        type HmacSha1 = Hmac<Sha1>;

        let mut mac = match HmacSha1::new_from_slice(&secret_bytes) {
            Ok(m) => m,
            Err(_) => return 0,
        };

        let counter_bytes = counter.to_be_bytes();
        mac.update(&counter_bytes);

        let result = mac.finalize();
        let hash: [u8; 20] = result.into_bytes().into();
        let offset = (hash[hash.len() - 1] & 0x0F) as usize;

        let truncated = ((hash[offset] & 0x7F) as u32) << 24
            | (hash[offset + 1] as u32) << 16
            | (hash[offset + 2] as u32) << 8
            | (hash[offset + 3] as u32);

        (truncated % 1_000_000) as u64
    }

    fn generate_token(&self) -> String {
        use rand::Rng;

        const CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        let mut rng = rand::rng();
        let mut token = String::with_capacity(32);

        let mut buf = [0u8; 32];
        rng.fill_bytes(&mut buf);

        for byte in buf {
            token.push(CHARSET[(byte as usize) % CHARSET.len()] as char);
        }
        token
    }

    // =====================================================================
    // Numeric recovery code (email-free "forgot password")
    // =====================================================================

    /// Generate a fresh recovery code: [`RECOVERY_CODE_GROUPS`] space-separated
    /// groups of 4 cryptographically-random digits, e.g.
    /// `"4821 0193 7756 2240 9310 5589 0021 4467"`.
    pub fn generate_recovery_code() -> String {
        use rand::Rng;

        let mut rng = rand::rng();
        let mut buf = [0u8; RECOVERY_CODE_GROUPS * 4];
        rng.fill_bytes(&mut buf);

        let digits: String = buf.iter().map(|b| char::from(b'0' + (*b % 10))).collect();

        digits
            .as_bytes()
            .chunks(4)
            .map(|c| std::str::from_utf8(c).unwrap_or(""))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Strip every non-digit character so `"4821 0193"`, `"4821-0193"` and
    /// `"48210193"` all compare equal.
    pub fn normalize_recovery_code(input: &str) -> String {
        input.chars().filter(|c| c.is_ascii_digit()).collect()
    }

    /// Whether the user currently has a recovery code set.
    pub async fn has_recovery_code(&self, username: &str) -> Result<bool, AuthError> {
        let repo = PasswordRecoveryCodeRepository::new(Arc::clone(&self.pool));
        Ok(repo.exists(username).await?)
    }

    /// Generate a new recovery code for the user, persist only its Argon2 hash,
    /// and return the plaintext code (the caller must show it exactly once).
    /// Replaces any existing code.
    pub async fn set_recovery_code(&self, username: &str) -> Result<String, AuthError> {
        // Guard against setting a code for a user that doesn't exist (the FK
        // would reject it anyway, but this gives a clean error).
        let user_repo = UserRepository::new(Arc::clone(&self.pool));
        if user_repo.find_by_username(username).await?.is_none() {
            return Err(AuthError::UserNotFound);
        }

        let code = Self::generate_recovery_code();
        let hash = self
            .hash_password(&Self::normalize_recovery_code(&code))
            .map_err(AuthError::HashingError)?;

        let repo = PasswordRecoveryCodeRepository::new(Arc::clone(&self.pool));
        repo.set(username, &hash).await?;

        Ok(code)
    }

    /// Verify a recovery code against the stored hash, rate-limited per user.
    /// Digit-only comparison (whitespace/dashes ignored).
    pub async fn verify_recovery_code(
        &self,
        username: &str,
        input: &str,
    ) -> Result<bool, AuthError> {
        let attempt_repo = LoginAttemptRepository::new(Arc::clone(&self.pool));
        // Namespaced key so recovery guesses never trip (or get tripped by) the
        // normal login lockout and never lock the account itself.
        let attempt_key = format!("recovery:{}", username);

        let recent = attempt_repo
            .get_attempts_count(&attempt_key, RECOVERY_CODE_WINDOW_SECONDS)
            .await?;
        if recent >= MAX_RECOVERY_CODE_ATTEMPTS {
            return Err(AuthError::TooManyRecoveryAttempts);
        }

        let repo = PasswordRecoveryCodeRepository::new(Arc::clone(&self.pool));
        let stored = repo.get_hash(username).await?;

        let normalized = Self::normalize_recovery_code(input);
        let ok = match &stored {
            Some(hash) => !normalized.is_empty() && self.verify_password(&normalized, hash),
            None => false,
        };

        if !ok {
            attempt_repo
                .record_attempt(&attempt_key, "0.0.0.0", false, None)
                .await?;
        } else {
            attempt_repo.clear_attempts(&attempt_key).await?;
        }

        Ok(ok)
    }

    /// Reset a password using a numeric recovery code.
    ///
    /// On success the code is left in place (it stays valid for a future reset),
    /// every session for the account is invalidated, and a locked account is
    /// unlocked.
    pub async fn reset_password_with_recovery_code(
        &self,
        username: &str,
        recovery_code: &str,
        new_password: &str,
    ) -> Result<(), AuthError> {
        if !self.verify_recovery_code(username, recovery_code).await? {
            return Err(AuthError::InvalidRecoveryCode);
        }

        self.validate_password_strength(new_password)?;
        self.check_password_history(new_password, username).await?;

        let user_repo = UserRepository::new(Arc::clone(&self.pool));
        let mut user = user_repo
            .find_by_username(username)
            .await?
            .ok_or(AuthError::UserNotFound)?;

        let old_hash = user.password_hash.clone();
        let new_hash = self
            .hash_password(new_password)
            .map_err(AuthError::HashingError)?;

        user.password_hash = new_hash.clone();
        // A recovery reset is performed by the owner (the code proves
        // possession): the new password is user-chosen, so any pending
        // admin-imposed change is satisfied and the flag clears.
        user.must_change_password = false;
        user_repo.update(&user).await?;
        PasswordPolicyRepository::new(Arc::clone(&self.pool))
            .touch_password_changed_at(username, Utc::now())
            .await
            .map_err(|e| AuthError::Database(e.to_string()))?;

        self.add_password_to_history(username, &old_hash).await?;

        // Invalidate all sessions (force re-login everywhere).
        let session_repo = SessionRepository::new(Arc::clone(&self.pool));
        session_repo.delete_by_username(username).await?;

        if user.locked {
            user.locked = false;
            user_repo.update(&user).await?;
            // A recovery-code reset is an explicit unlock: drop any automatic
            // expiry along with the flag.
            sqlx::query("UPDATE users SET locked_until = NULL WHERE username = ?")
                .bind(username)
                .execute(self.pool.as_ref())
                .await?;
            self.clear_failed_attempts(username).await?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod base32_totp_tests {
    use super::{debug_override, parse_override, AuthService};

    // Regression test for a bug where `decode_base32`'s lookup table mapped
    // 'W'/'X'/'Y'/'Z' to -1 (invalid) instead of 22-25, silently dropping
    // those characters from any TOTP secret that contained them. Since
    // secrets are randomly generated, this made 2FA enrollment/login fail
    // for the large majority of accounts.
    #[test]
    fn decode_base32_round_trips_every_alphabet_character() {
        // Covers all 32 valid base32 symbols, including the previously
        // broken 'W', 'X', 'Y', 'Z'.
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
        let encoded = AuthService::encode_base32(alphabet);
        let decoded = AuthService::decode_base32(&encoded).expect("valid base32");
        let re_encoded = AuthService::encode_base32(&decoded);
        assert_eq!(
            re_encoded, encoded,
            "decode(encode(x)) must re-encode to the same string"
        );
    }

    #[test]
    fn decode_base32_rejects_digits_outside_2_to_7() {
        // '0', '1', '8', '9' are not part of the RFC 4648 base32 alphabet
        // and must not silently decode to a value.
        for ch in ['0', '1', '8', '9'] {
            let s = ch.to_string();
            let decoded = AuthService::decode_base32(&s).expect("decode does not error");
            assert!(decoded.is_empty(), "'{}' must not decode to any bits", ch);
        }
    }

    #[test]
    fn recovery_code_has_eight_groups_of_four_digits() {
        let code = AuthService::generate_recovery_code();
        let groups: Vec<&str> = code.split(' ').collect();
        assert_eq!(groups.len(), 8, "expected 8 groups, got {:?}", groups);
        for g in groups {
            assert_eq!(g.len(), 4, "group '{}' is not 4 chars", g);
            assert!(
                g.chars().all(|c| c.is_ascii_digit()),
                "group '{}' has non-digits",
                g
            );
        }
    }

    #[test]
    fn recovery_codes_are_not_constant() {
        let a = AuthService::generate_recovery_code();
        let b = AuthService::generate_recovery_code();
        assert_ne!(a, b);
    }

    #[test]
    fn normalize_recovery_code_strips_separators() {
        assert_eq!(
            AuthService::normalize_recovery_code("4821 0193-7756\t2240"),
            "4821019377562240"
        );
        assert_eq!(AuthService::normalize_recovery_code("abc"), "");
    }

    #[test]
    fn totp_matches_known_rfc6238_test_vector() {
        // RFC 6238 test vector for the SHA1 case: secret "12345678901234567890"
        // (ASCII) base32-encoded, at T=59s (counter=1) yields code 94287082.
        // generate_totp() truncates to 6 digits (`% 1_000_000`), so this
        // checks the last 6 digits: "287082".
        let secret = AuthService::encode_base32(b"12345678901234567890");
        let code = AuthService::generate_totp(&secret, 1);
        assert_eq!(code, 287_082);
    }

    #[test]
    fn verify_totp_code_with_secret_accepts_the_current_code() {
        // Deterministic 20-byte secret. The −1..=1 acceptance window makes the
        // assertion race-free: even if a 30 s boundary ticks between computing
        // the code (floor N) and verifying it (floor N or N+1), floor N is
        // always inside the window.
        let secret = AuthService::encode_base32(&[8u8; 20]);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let code = AuthService::generate_totp(&secret, now / 30);
        assert!(AuthService::verify_totp_code_with_secret(
            &secret,
            &code.to_string()
        ));
    }

    #[test]
    fn verify_totp_code_with_secret_rejects_a_wrong_code() {
        let secret = AuthService::encode_base32(&[8u8; 20]);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let code = AuthService::generate_totp(&secret, now / 30);
        let wrong = (code + 1) % 1_000_000;
        assert!(!AuthService::verify_totp_code_with_secret(
            &secret,
            &wrong.to_string()
        ));
    }

    #[test]
    fn parse_override_accepts_only_a_positive_integer() {
        assert_eq!(parse_override(None, 30), 30);
        assert_eq!(parse_override(Some("100000"), 30), 100000);
        assert_eq!(parse_override(Some(" 42 "), 30), 42);
        for bad in ["", "0", "-1", "abc", "30.5"] {
            assert_eq!(parse_override(Some(bad), 30), 30, "{bad:?} must fall back");
        }
    }

    #[test]
    fn debug_override_reads_the_environment_in_debug_builds() {
        let var = "HOMEVAULT_TEST_LOGIN_OVERRIDE_UNIQUE";
        std::env::remove_var(var);
        assert_eq!(debug_override(var, 7), 7);
        std::env::set_var(var, "99");
        assert_eq!(debug_override(var, 7), 99);
        std::env::set_var(var, "nope");
        assert_eq!(debug_override(var, 7), 7);
        std::env::remove_var(var);
    }

    #[test]
    fn verify_totp_code_with_secret_rejects_non_numeric_code() {
        assert!(!AuthService::verify_totp_code_with_secret(
            "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
            "abc"
        ));
        assert!(!AuthService::verify_totp_code_with_secret(
            "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
            ""
        ));
    }
}
