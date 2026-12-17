// Copyright (C) 2026 PDG Global Limited (Hong Kong)
// SPDX-License-Identifier: AGPL-3.0-or-later
//
// This file is part of rCommerce.
//
// rCommerce is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published
// by the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// rCommerce is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with rCommerce.  If not, see <https://www.gnu.org/licenses/>.

//! Admin sessions: server-side sessions for the browser admin app.
//!
//! Signing in (`POST /api/v1/admin/session`) opens a row in `admin_sessions`
//! (migration 031) and hands the browser a random 32-byte token in an HttpOnly
//! cookie. Only the token's SHA-256 is stored, so the table alone cannot be
//! turned back into a working cookie.
//!
//! A session ends at whichever comes first:
//! - its idle expiry, which every authenticated request moves forward
//!   ([`touch`]) but never past
//! - its absolute expiry, fixed at sign-in
//! - revocation: sign-out, a password change or reset, or any change of the
//!   account's role (a database trigger, see migration 031).
//!
//! The limits depend on whether the sign-in passed a second factor
//! ([`SessionLimits::for_second_factor`]).
//!
//! Two-factor sign-in (migration 032) adds a session [`SessionState`]: an
//! account with a confirmed second factor first gets a `code_required`
//! session that lives [`PENDING_CODE_MINUTES`] and can do nothing but submit
//! the code ([`upgrade`] then turns it into an active session under a NEW
//! token) or sign out; with `admin.require_2fa` on, an account without one
//! gets an `enrol_required` session. [`record_failed_attempt`] revokes a
//! session at its [`MAX_FAILED_ATTEMPTS`]th wrong code or failed
//! re-confirmation. A successful re-confirmation ([`grant_reconfirm`]) lets
//! exactly one money-moving action through within [`RECONFIRM_SECONDS`]
//! ([`consume_reconfirm`]).

use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::config::AdminConfig;
use crate::Result;

/// Name of the session cookie. The `__Host-` prefix makes browsers refuse it
/// unless it is Secure, has `Path=/` and no `Domain`, so it can neither be set
/// by a sibling subdomain nor be sent to one.
pub const COOKIE_NAME: &str = "__Host-rc_admin";

/// Random bytes in a session token
pub const TOKEN_BYTES: usize = 32;

/// Rows deleted per sweep call (one sign-in)
pub const SWEEP_LIMIT: i64 = 500;

/// Ended rows are kept this long before the sweep deletes them
pub const RETAIN_ENDED_DAYS: i64 = 30;

/// Lifetime of a `code_required` session (idle and absolute)
pub const PENDING_CODE_MINUTES: i64 = 5;

/// Wrong codes plus failed re-confirmations that revoke a session
pub const MAX_FAILED_ATTEMPTS: i32 = 5;

/// How long a re-confirmation stays usable (by one action)
pub const RECONFIRM_SECONDS: i64 = 120;

/// The columns every query below returns, in [`AdminSession`]'s order
const SESSION_COLUMNS: &str = "id, customer_id, created_at, last_seen_at, idle_expires_at, \
     absolute_expires_at, second_factor_verified, state, failed_attempts";

/// What a session may do (`admin_sessions.state`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// A normal session
    Active,
    /// Password accepted; waiting for the second factor
    CodeRequired,
    /// `admin.require_2fa` is on and the account has no second factor
    EnrolRequired,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionState::Active => "active",
            SessionState::CodeRequired => "code_required",
            SessionState::EnrolRequired => "enrol_required",
        }
    }
}

impl TryFrom<String> for SessionState {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        match value.as_str() {
            "active" => Ok(SessionState::Active),
            "code_required" => Ok(SessionState::CodeRequired),
            "enrol_required" => Ok(SessionState::EnrolRequired),
            other => Err(format!("unknown admin session state {other:?}")),
        }
    }
}

/// The kind of session [`start`] opens
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewSession {
    /// Signed in (with or without a second factor)
    SignedIn { second_factor_verified: bool },
    /// Waiting for the second factor ([`PENDING_CODE_MINUTES`])
    CodeRequired,
    /// Must enrol a second factor first (short limits)
    EnrolRequired,
}

/// Idle and absolute lifetime of one kind of session
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionLimits {
    pub idle: Duration,
    pub absolute: Duration,
}

/// The two pairs of limits from `[admin]`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPolicy {
    pub without_second_factor: SessionLimits,
    pub with_second_factor: SessionLimits,
}

impl SessionPolicy {
    pub fn from_config(config: &AdminConfig) -> Self {
        Self {
            without_second_factor: SessionLimits {
                idle: Duration::minutes(config.session_idle_minutes.into()),
                absolute: Duration::hours(config.session_absolute_hours.into()),
            },
            with_second_factor: SessionLimits {
                idle: Duration::minutes(config.session_idle_minutes_second_factor.into()),
                absolute: Duration::hours(config.session_absolute_hours_second_factor.into()),
            },
        }
    }

    /// Limits of a session that did (or did not) pass a second factor
    pub fn for_second_factor(&self, second_factor_verified: bool) -> SessionLimits {
        if second_factor_verified {
            self.with_second_factor
        } else {
            self.without_second_factor
        }
    }
}

impl Default for SessionPolicy {
    fn default() -> Self {
        Self::from_config(&AdminConfig::default())
    }
}

/// Why a session was ended (stored in `admin_sessions.revoked_reason`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeReason {
    /// The admin signed out
    SignOut,
    /// The password was changed or reset
    PasswordChange,
    /// The account's role changed (written by the migration 031 trigger)
    RoleChange,
    /// The account no longer qualifies (role lost admin, account gone),
    /// noticed on a request
    NotAdmin,
    /// Too many wrong codes or failed re-confirmations
    TooManyAttempts,
    /// The account locked (admin sign-in lockout) while a code was pending
    AccountLocked,
    /// The account enrolled a second factor in another session
    SecondFactorEnrolled,
    /// An operator reset the account's second factor
    SecondFactorReset,
}

impl RevokeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            RevokeReason::SignOut => "sign_out",
            RevokeReason::PasswordChange => "password_change",
            RevokeReason::RoleChange => "role_change",
            RevokeReason::NotAdmin => "not_admin",
            RevokeReason::TooManyAttempts => "too_many_attempts",
            RevokeReason::AccountLocked => "account_locked",
            RevokeReason::SecondFactorEnrolled => "second_factor_enrolled",
            RevokeReason::SecondFactorReset => "second_factor_reset",
        }
    }
}

/// A live session as read from its row
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct AdminSession {
    pub id: Uuid,
    pub customer_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub idle_expires_at: DateTime<Utc>,
    pub absolute_expires_at: DateTime<Utc>,
    pub second_factor_verified: bool,
    #[sqlx(try_from = "String")]
    pub state: SessionState,
    /// Wrong codes and failed re-confirmations so far
    pub failed_attempts: i32,
}

/// A fresh random session token (base64url, no padding: 43 characters).
/// It only ever lives in the cookie.
pub fn generate_token() -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let bytes: [u8; TOKEN_BYTES] = rand::random();
    URL_SAFE_NO_PAD.encode(bytes)
}

/// SHA-256 of a cookie token: the only form stored server-side
pub fn hash_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// Whether `token` has the shape [`generate_token`] produces. Anything else is
/// refused before it reaches the database.
pub fn is_well_formed_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Where the sign-in came from (stored on the row)
#[derive(Debug, Clone, Default)]
pub struct SessionOrigin<'a> {
    pub ip_address: Option<String>,
    pub user_agent: Option<&'a str>,
}

/// Open a session for `customer_id`; returns the cookie token and the row.
pub async fn start(
    pool: &PgPool,
    customer_id: Uuid,
    kind: NewSession,
    policy: &SessionPolicy,
    origin: SessionOrigin<'_>,
) -> Result<(String, AdminSession)> {
    let (second_factor_verified, state, limits) = match kind {
        NewSession::SignedIn {
            second_factor_verified,
        } => (
            second_factor_verified,
            SessionState::Active,
            policy.for_second_factor(second_factor_verified),
        ),
        NewSession::CodeRequired => {
            let pending = Duration::minutes(PENDING_CODE_MINUTES);
            (
                false,
                SessionState::CodeRequired,
                SessionLimits {
                    idle: pending,
                    absolute: pending,
                },
            )
        }
        NewSession::EnrolRequired => (
            false,
            SessionState::EnrolRequired,
            policy.for_second_factor(false),
        ),
    };
    let token = generate_token();
    let user_agent = origin
        .user_agent
        .map(|ua| ua.chars().take(512).collect::<String>());
    let session = sqlx::query_as::<_, AdminSession>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO admin_sessions (id, customer_id, token_hash, idle_expires_at, \
             absolute_expires_at, second_factor_verified, ip_address, user_agent, state) \
         VALUES ($1, $2, $3, \
             LEAST(NOW() + ($4::bigint * INTERVAL '1 second'), \
                   NOW() + ($5::bigint * INTERVAL '1 second')), \
             NOW() + ($5::bigint * INTERVAL '1 second'), $6, $7, $8, $9) \
         RETURNING {SESSION_COLUMNS}"
    )))
    .bind(Uuid::new_v4())
    .bind(customer_id)
    .bind(hash_token(&token))
    .bind(limits.idle.num_seconds())
    .bind(limits.absolute.num_seconds())
    .bind(second_factor_verified)
    .bind(origin.ip_address)
    .bind(user_agent)
    .bind(state.as_str())
    .fetch_one(pool)
    .await?;
    Ok((token, session))
}

/// Turn a session in state `from` (`code_required` after a correct code,
/// `enrol_required` or `active` after a confirmed enrolment) into an active
/// session that passed the second factor: a NEW token (the old cookie stops
/// working, so a token planted before sign-in is worthless), the longer
/// limits counted from now, and the failure count reset. One conditional
/// UPDATE: None if the session ended or left `from` meanwhile.
pub async fn upgrade<'e, E>(
    executor: E,
    session_id: Uuid,
    from: SessionState,
    policy: &SessionPolicy,
) -> Result<Option<(String, AdminSession)>>
where
    E: sqlx::PgExecutor<'e>,
{
    let limits = policy.for_second_factor(true);
    let token = generate_token();
    let session = sqlx::query_as::<_, AdminSession>(sqlx::AssertSqlSafe(format!(
        "UPDATE admin_sessions SET token_hash = $3, state = 'active', \
             second_factor_verified = true, failed_attempts = 0, last_seen_at = NOW(), \
             idle_expires_at = LEAST(NOW() + ($4::bigint * INTERVAL '1 second'), \
                                     NOW() + ($5::bigint * INTERVAL '1 second')), \
             absolute_expires_at = NOW() + ($5::bigint * INTERVAL '1 second') \
         WHERE id = $1 AND state = $2 AND revoked_at IS NULL \
           AND idle_expires_at > NOW() AND absolute_expires_at > NOW() \
         RETURNING {SESSION_COLUMNS}"
    )))
    .bind(session_id)
    .bind(from.as_str())
    .bind(hash_token(&token))
    .bind(limits.idle.num_seconds())
    .bind(limits.absolute.num_seconds())
    .fetch_optional(executor)
    .await?;
    Ok(session.map(|session| (token, session)))
}

/// Count a wrong code or failed re-confirmation; the
/// [`MAX_FAILED_ATTEMPTS`]th revokes the session. Returns the new count and
/// whether the session is now revoked.
pub async fn record_failed_attempt(pool: &PgPool, session_id: Uuid) -> Result<(i32, bool)> {
    let row: Option<(i32, bool)> = sqlx::query_as(
        "UPDATE admin_sessions SET failed_attempts = failed_attempts + 1, \
             reconfirmed_until = NULL, \
             revoked_at = CASE WHEN failed_attempts + 1 >= $2 THEN NOW() END, \
             revoked_reason = CASE WHEN failed_attempts + 1 >= $2 THEN $3 END \
         WHERE id = $1 AND revoked_at IS NULL \
         RETURNING failed_attempts, revoked_at IS NOT NULL",
    )
    .bind(session_id)
    .bind(MAX_FAILED_ATTEMPTS)
    .bind(RevokeReason::TooManyAttempts.as_str())
    .fetch_optional(pool)
    .await?;
    // Already ended: as good as revoked
    Ok(row.unwrap_or((MAX_FAILED_ATTEMPTS, true)))
}

/// After a successful re-confirmation: one money-moving action may go
/// through within [`RECONFIRM_SECONDS`]. Returns when that ends.
pub async fn grant_reconfirm(pool: &PgPool, session_id: Uuid) -> Result<Option<DateTime<Utc>>> {
    let until = sqlx::query_scalar(
        "UPDATE admin_sessions \
         SET reconfirmed_until = NOW() + ($2::bigint * INTERVAL '1 second') \
         WHERE id = $1 AND revoked_at IS NULL AND state = 'active' \
         RETURNING reconfirmed_until",
    )
    .bind(session_id)
    .bind(RECONFIRM_SECONDS)
    .fetch_optional(pool)
    .await?;
    Ok(until)
}

/// Use up the session's re-confirmation: true at most once per
/// [`grant_reconfirm`], and only before it expires. One conditional UPDATE,
/// so two concurrent actions cannot share it.
pub async fn consume_reconfirm(pool: &PgPool, session_id: Uuid) -> Result<bool> {
    let consumed: Option<Uuid> = sqlx::query_scalar(
        "UPDATE admin_sessions SET reconfirmed_until = NULL \
         WHERE id = $1 AND revoked_at IS NULL AND reconfirmed_until > NOW() \
         RETURNING id",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await?;
    Ok(consumed.is_some())
}

/// End every live session of `customer_id` except `keep` inside `tx`;
/// returns how many were ended.
pub async fn revoke_others_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    customer_id: Uuid,
    keep: Uuid,
    reason: RevokeReason,
) -> Result<u64> {
    let done = sqlx::query(
        "UPDATE admin_sessions SET revoked_at = NOW(), revoked_reason = $3 \
         WHERE customer_id = $1 AND id <> $2 AND revoked_at IS NULL",
    )
    .bind(customer_id)
    .bind(keep)
    .bind(reason.as_str())
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected())
}

/// Accept a request carrying `token`: if its session is live, record the
/// activity (idle expiry moves to now + idle limit, capped at the absolute
/// expiry) and return the session. Unknown, revoked or expired: `None`.
///
/// One conditional UPDATE, so a session that expires or is revoked
/// concurrently is never extended.
pub async fn touch(
    pool: &PgPool,
    token: &str,
    policy: &SessionPolicy,
) -> Result<Option<AdminSession>> {
    if !is_well_formed_token(token) {
        return Ok(None);
    }
    let session = sqlx::query_as::<_, AdminSession>(sqlx::AssertSqlSafe(format!(
        "UPDATE admin_sessions SET last_seen_at = NOW(), \
             idle_expires_at = LEAST( \
                 NOW() + (CASE WHEN second_factor_verified THEN $2::bigint ELSE $3::bigint END \
                          * INTERVAL '1 second'), \
                 absolute_expires_at) \
         WHERE token_hash = $1 AND revoked_at IS NULL \
           AND idle_expires_at > NOW() AND absolute_expires_at > NOW() \
         RETURNING {SESSION_COLUMNS}"
    )))
    .bind(hash_token(token))
    .bind(policy.with_second_factor.idle.num_seconds())
    .bind(policy.without_second_factor.idle.num_seconds())
    .fetch_optional(pool)
    .await?;
    Ok(session)
}

/// End one session. Ending an ended session is a no-op.
pub async fn revoke(pool: &PgPool, session_id: Uuid, reason: RevokeReason) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE admin_sessions SET revoked_at = NOW(), revoked_reason = $2 \
         WHERE id = $1 AND revoked_at IS NULL",
    )
    .bind(session_id)
    .bind(reason.as_str())
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// End every live session of `customer_id` inside `tx` (commits with the
/// change that caused it); returns how many were ended.
pub async fn revoke_all_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    customer_id: Uuid,
    reason: RevokeReason,
) -> Result<u64> {
    let done = sqlx::query(
        "UPDATE admin_sessions SET revoked_at = NOW(), revoked_reason = $2 \
         WHERE customer_id = $1 AND revoked_at IS NULL",
    )
    .bind(customer_id)
    .bind(reason.as_str())
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected())
}

/// Delete up to `limit` rows that ended (revoked or expired) more than
/// [`RETAIN_ENDED_DAYS`] ago. Called at sign-in, so the table cannot grow
/// for ever; the recent past stays available for investigation.
pub async fn sweep_ended(pool: &PgPool, limit: i64) -> Result<u64> {
    let done = sqlx::query(
        "DELETE FROM admin_sessions WHERE id IN \
         (SELECT id FROM admin_sessions \
          WHERE revoked_at < NOW() - ($1::bigint * INTERVAL '1 day') \
             OR absolute_expires_at < NOW() - ($1::bigint * INTERVAL '1 day') \
             OR idle_expires_at < NOW() - ($1::bigint * INTERVAL '1 day') \
          LIMIT $2)",
    )
    .bind(RETAIN_ENDED_DAYS)
    .bind(limit)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_32_random_bytes_in_base64url() {
        let a = generate_token();
        let b = generate_token();
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert!(is_well_formed_token(&a));
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        assert_eq!(URL_SAFE_NO_PAD.decode(&a).unwrap().len(), TOKEN_BYTES);
    }

    #[test]
    fn token_hash_is_sha256_of_the_token() {
        let hash = hash_token("abc");
        assert_eq!(hash.len(), 32);
        // SHA-256("abc"), FIPS 180-2 test vector
        let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(hash_token("abd"), hash);
    }

    #[test]
    fn malformed_tokens_are_refused() {
        assert!(!is_well_formed_token(""));
        assert!(!is_well_formed_token("short"));
        assert!(!is_well_formed_token(&"a".repeat(44)));
        assert!(!is_well_formed_token(&format!("{}=", "a".repeat(42))));
        assert!(!is_well_formed_token(&format!("{};", "a".repeat(42))));
        assert!(is_well_formed_token(&"a".repeat(43)));
    }

    #[test]
    fn policy_defaults_follow_the_second_factor() {
        let policy = SessionPolicy::default();
        assert_eq!(
            policy.for_second_factor(false),
            SessionLimits {
                idle: Duration::minutes(15),
                absolute: Duration::hours(4),
            }
        );
        assert_eq!(
            policy.for_second_factor(true),
            SessionLimits {
                idle: Duration::minutes(30),
                absolute: Duration::hours(8),
            }
        );
    }

    #[test]
    fn revoke_reasons_fit_their_column() {
        for reason in [
            RevokeReason::SignOut,
            RevokeReason::PasswordChange,
            RevokeReason::RoleChange,
            RevokeReason::NotAdmin,
            RevokeReason::TooManyAttempts,
            RevokeReason::AccountLocked,
            RevokeReason::SecondFactorEnrolled,
            RevokeReason::SecondFactorReset,
        ] {
            assert!(reason.as_str().len() <= 32);
        }
    }

    #[test]
    fn states_round_trip_their_column_values() {
        for state in [
            SessionState::Active,
            SessionState::CodeRequired,
            SessionState::EnrolRequired,
        ] {
            assert_eq!(
                SessionState::try_from(state.as_str().to_string()),
                Ok(state)
            );
            assert!(state.as_str().len() <= 16);
        }
        assert!(SessionState::try_from("bogus".to_string()).is_err());
    }
}
