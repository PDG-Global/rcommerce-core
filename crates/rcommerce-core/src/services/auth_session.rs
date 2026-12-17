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

//! Refresh-token sessions.
//!
//! Every login opens a session row. A refresh token names its session (`sid`) and the
//! id of the one token the session currently accepts (`jti`). Each refresh swaps that
//! id for a new one, so a refresh token works once. Presenting an older token of a live
//! session means a token was copied: the session is revoked, which also ends the
//! copy's access to it.
//!
//! Access tokens stay stateless (no lookup per request); they end at their own expiry.
//!
//! Redo of tranKILL's #36 design, with session cleanup on login and a
//! `password_changed_at` check in the refresh route (see routes/auth.rs).

use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use crate::Result;

/// The token a session currently accepts, and when the session ends
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionToken {
    /// Session id (`sid` claim)
    pub session_id: Uuid,
    /// Id of the refresh token the session accepts next (`jti` claim)
    pub token_id: Uuid,
    /// Absolute end of the session; rotation does not extend it
    pub expires_at: DateTime<Utc>,
}

/// Why a session was ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeReason {
    /// The customer signed out
    Logout,
    /// An already-used refresh token was presented again
    Reuse,
    /// The password was changed or reset
    PasswordChange,
}

impl RevokeReason {
    /// Value stored in `auth_sessions.revoked_reason`
    pub fn as_str(self) -> &'static str {
        match self {
            RevokeReason::Logout => "logout",
            RevokeReason::Reuse => "reuse",
            RevokeReason::PasswordChange => "password_change",
        }
    }
}

/// Result of presenting a refresh token
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rotation {
    /// The token was the current one; here is its successor
    Rotated(SessionToken),
    /// The token was used before: the session is now revoked
    Reused,
    /// The session is unknown, expired or already revoked
    Ended,
}

/// Open a session for `customer_id` that lasts `lifetime`.
///
/// Housekeeping: the customer's expired and revoked rows are deleted here, so
/// sessions do not accumulate. A deleted row can no longer be rotated (the
/// conditional update matches nothing), which is the same refusal as an
/// ended session.
pub async fn start(pool: &PgPool, customer_id: Uuid, lifetime: Duration) -> Result<SessionToken> {
    sqlx::query(
        "DELETE FROM auth_sessions \
         WHERE customer_id = $1 AND (expires_at < NOW() OR revoked_at IS NOT NULL)",
    )
    .bind(customer_id)
    .execute(pool)
    .await?;

    let token = SessionToken {
        session_id: Uuid::new_v4(),
        token_id: Uuid::new_v4(),
        expires_at: Utc::now() + lifetime,
    };
    sqlx::query(
        "INSERT INTO auth_sessions (id, customer_id, current_token_id, expires_at) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(token.session_id)
    .bind(customer_id)
    .bind(token.token_id)
    .bind(token.expires_at)
    .execute(pool)
    .await?;
    Ok(token)
}

/// Result of exchanging a pre-upgrade (no-session) refresh token
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyExchange {
    /// First use: here is the session it opened
    Exchanged(SessionToken),
    /// This token was exchanged before; it is refused
    AlreadyUsed,
}

/// Exchange a pre-upgrade refresh token exactly once, for a session lasting what
/// remains of the token's own lifetime.
///
/// The token's hash is recorded in `legacy_refresh_used` in the SAME transaction
/// as the session it opens. A conflict means the token was already exchanged:
/// nothing of this attempt commits, and the session the first exchange opened is
/// left alone — that device keeps working. Two concurrent exchanges of one token
/// therefore have exactly one winner.
pub async fn exchange_legacy(
    pool: &PgPool,
    customer_id: Uuid,
    lifetime: Duration,
    token_hash: &str,
) -> Result<LegacyExchange> {
    let mut tx = pool.begin().await?;
    let claimed = sqlx::query(
        "INSERT INTO legacy_refresh_used (token_hash, customer_id, used_at) \
         VALUES ($1, $2, $3) ON CONFLICT (token_hash) DO NOTHING",
    )
    .bind(token_hash)
    .bind(customer_id)
    .bind(Utc::now())
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() == 0 {
        tx.rollback().await?;
        return Ok(LegacyExchange::AlreadyUsed);
    }

    let token = SessionToken {
        session_id: Uuid::new_v4(),
        token_id: Uuid::new_v4(),
        expires_at: Utc::now() + lifetime,
    };
    sqlx::query(
        "INSERT INTO auth_sessions (id, customer_id, current_token_id, expires_at) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(token.session_id)
    .bind(customer_id)
    .bind(token.token_id)
    .bind(token.expires_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(LegacyExchange::Exchanged(token))
}

/// Delete used-token records older than the longest refresh lifetime: after that
/// no token they could refuse is still valid. Called at login, next to the
/// session cleanup in `start`.
pub async fn cleanup_legacy_used(pool: &PgPool, max_refresh_lifetime: Duration) -> Result<u64> {
    let cutoff = Utc::now() - max_refresh_lifetime;
    let removed = sqlx::query("DELETE FROM legacy_refresh_used WHERE used_at < $1")
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(removed.rows_affected())
}

/// Accept refresh token `token_id` of session `session_id` once and name its successor.
///
/// The swap is a single conditional update, so two concurrent refreshes with the same
/// token cannot both succeed: the second one counts as reuse.
pub async fn rotate(
    pool: &PgPool,
    customer_id: Uuid,
    session_id: Uuid,
    token_id: Uuid,
) -> Result<Rotation> {
    let next = Uuid::new_v4();
    let expires_at: Option<DateTime<Utc>> = sqlx::query_scalar(
        "UPDATE auth_sessions SET current_token_id = $4, last_used_at = NOW() \
         WHERE id = $1 AND customer_id = $2 AND current_token_id = $3 \
           AND revoked_at IS NULL AND expires_at > NOW() \
         RETURNING expires_at",
    )
    .bind(session_id)
    .bind(customer_id)
    .bind(token_id)
    .bind(next)
    .fetch_optional(pool)
    .await?;
    if let Some(expires_at) = expires_at {
        return Ok(Rotation::Rotated(SessionToken {
            session_id,
            token_id: next,
            expires_at,
        }));
    }
    let revoked = sqlx::query(
        "UPDATE auth_sessions SET revoked_at = NOW(), revoked_reason = $3 \
         WHERE id = $1 AND customer_id = $2 AND revoked_at IS NULL AND expires_at > NOW()",
    )
    .bind(session_id)
    .bind(customer_id)
    .bind(RevokeReason::Reuse.as_str())
    .execute(pool)
    .await?;
    Ok(if revoked.rows_affected() > 0 {
        Rotation::Reused
    } else {
        Rotation::Ended
    })
}

/// End one session of `customer_id`. Ending an unknown or ended session is a no-op.
pub async fn revoke(
    pool: &PgPool,
    customer_id: Uuid,
    session_id: Uuid,
    reason: RevokeReason,
) -> Result<()> {
    sqlx::query(
        "UPDATE auth_sessions SET revoked_at = NOW(), revoked_reason = $3 \
         WHERE id = $1 AND customer_id = $2 AND revoked_at IS NULL",
    )
    .bind(session_id)
    .bind(customer_id)
    .bind(reason.as_str())
    .execute(pool)
    .await?;
    Ok(())
}

/// End every live session of `customer_id`; returns how many were ended
pub async fn revoke_all(pool: &PgPool, customer_id: Uuid, reason: RevokeReason) -> Result<u64> {
    revoke_all_on(pool, customer_id, reason).await
}

/// Transactional form: commit together with the password hash + stamp, so a
/// failure cannot leave a changed password with live old sessions.
pub async fn revoke_all_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    customer_id: Uuid,
    reason: RevokeReason,
) -> Result<u64> {
    revoke_all_on(&mut **tx, customer_id, reason).await
}

async fn revoke_all_on<'e, E>(executor: E, customer_id: Uuid, reason: RevokeReason) -> Result<u64>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let done = sqlx::query(
        "UPDATE auth_sessions SET revoked_at = NOW(), revoked_reason = $2 \
         WHERE customer_id = $1 AND revoked_at IS NULL AND expires_at > NOW()",
    )
    .bind(customer_id)
    .bind(reason.as_str())
    .execute(executor)
    .await?;
    Ok(done.rows_affected())
}

/// Rows deleted per sweep call. Public so the login path and the test
/// pin the same number instead of drifting apart.
pub const SWEEP_LIMIT: i64 = 500;

/// Sweep up to `limit` expired or revoked rows of ANY customer, so the table
/// cannot grow for ever through customers who never log in again. Bounded per
/// call (one login); the per-customer cleanup in `start` handles the rest.
pub async fn sweep_expired(pool: &PgPool, limit: i64) -> Result<u64> {
    let done = sqlx::query(
        "DELETE FROM auth_sessions WHERE id IN \
         (SELECT id FROM auth_sessions \
          WHERE expires_at < NOW() OR revoked_at IS NOT NULL LIMIT $1)",
    )
    .bind(limit)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoke_reasons_fit_their_column() {
        for reason in [
            RevokeReason::Logout,
            RevokeReason::Reuse,
            RevokeReason::PasswordChange,
        ] {
            assert!(reason.as_str().len() <= 32);
        }
    }
}
