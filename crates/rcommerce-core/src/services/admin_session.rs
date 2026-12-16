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
//! ([`SessionLimits::for_second_factor`]); until second factors exist every
//! session is opened without one.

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
}

impl RevokeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            RevokeReason::SignOut => "sign_out",
            RevokeReason::PasswordChange => "password_change",
            RevokeReason::RoleChange => "role_change",
            RevokeReason::NotAdmin => "not_admin",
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
    second_factor_verified: bool,
    policy: &SessionPolicy,
    origin: SessionOrigin<'_>,
) -> Result<(String, AdminSession)> {
    let limits = policy.for_second_factor(second_factor_verified);
    let token = generate_token();
    let user_agent = origin
        .user_agent
        .map(|ua| ua.chars().take(512).collect::<String>());
    let session = sqlx::query_as::<_, AdminSession>(
        "INSERT INTO admin_sessions (id, customer_id, token_hash, idle_expires_at, \
             absolute_expires_at, second_factor_verified, ip_address, user_agent) \
         VALUES ($1, $2, $3, \
             LEAST(NOW() + ($4::bigint * INTERVAL '1 second'), \
                   NOW() + ($5::bigint * INTERVAL '1 second')), \
             NOW() + ($5::bigint * INTERVAL '1 second'), $6, $7, $8) \
         RETURNING id, customer_id, created_at, last_seen_at, idle_expires_at, \
             absolute_expires_at, second_factor_verified",
    )
    .bind(Uuid::new_v4())
    .bind(customer_id)
    .bind(hash_token(&token))
    .bind(limits.idle.num_seconds())
    .bind(limits.absolute.num_seconds())
    .bind(second_factor_verified)
    .bind(origin.ip_address)
    .bind(user_agent)
    .fetch_one(pool)
    .await?;
    Ok((token, session))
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
    let session = sqlx::query_as::<_, AdminSession>(
        "UPDATE admin_sessions SET last_seen_at = NOW(), \
             idle_expires_at = LEAST( \
                 NOW() + (CASE WHEN second_factor_verified THEN $2::bigint ELSE $3::bigint END \
                          * INTERVAL '1 second'), \
                 absolute_expires_at) \
         WHERE token_hash = $1 AND revoked_at IS NULL \
           AND idle_expires_at > NOW() AND absolute_expires_at > NOW() \
         RETURNING id, customer_id, created_at, last_seen_at, idle_expires_at, \
             absolute_expires_at, second_factor_verified",
    )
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
        ] {
            assert!(reason.as_str().len() <= 32);
        }
    }
}
