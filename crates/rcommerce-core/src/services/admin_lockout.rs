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

//! Per-account lockout at the browser admin sign-in surface (migration 032).
//!
//! Keyed by the normalised e-mail (trimmed, lowercased; stored only as its
//! SHA-256), and applied to EVERY e-mail offered to `POST /admin/session`,
//! registered or not, admin or not, so the lock itself cannot reveal which
//! addresses are admin accounts.
//!
//! Each attempt is reserved before its credential is checked ([`reserve`], one
//! atomic UPSERT, so a concurrent burst cannot slip past the limit) and only
//! a completed sign-in or re-confirmation clears the counter ([`clear`]).
//! [`MAX_ATTEMPTS`] uncleared attempts inside [`WINDOW_SECONDS`] are allowed;
//! the next one locks the account for [`LOCK_SECONDS`], and every attempt
//! while it is locked is refused before any credential is looked at (a right
//! password included).
//!
//! What counts: password attempts at admin sign-in (a right password for an
//! account that then still needs its second factor stays counted until the
//! code is accepted), second-factor codes at sign-in, and admin
//! re-confirmations. Bearer-token login (`POST /auth/login`), API keys and
//! refresh tokens never consult this table.

use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::Result;

/// Attempts allowed per window before the account locks
pub const MAX_ATTEMPTS: i32 = 10;
/// Window the attempts are counted in (15 min)
pub const WINDOW_SECONDS: i64 = 15 * 60;
/// How long a lock lasts (15 min)
pub const LOCK_SECONDS: i64 = 15 * 60;
/// Rows deleted per sweep call
pub const SWEEP_LIMIT: i64 = 500;

/// The canonical form of an e-mail for the lockout key
pub fn canonical_email(email: &str) -> String {
    email.trim().to_lowercase()
}

/// The stored key: SHA-256 of the canonical e-mail
pub fn email_key(email: &str) -> Vec<u8> {
    Sha256::digest(canonical_email(email).as_bytes()).to_vec()
}

/// Answer to [`reserve`]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    /// Go ahead and check the credential
    Allowed,
    /// Locked: refuse without checking anything
    Locked {
        /// Seconds until the lock ends (at least 1)
        retry_after: u64,
        /// This attempt is the one that locked the account
        newly_locked: bool,
    },
}

/// Count one attempt for `email` and say whether it may proceed.
pub async fn reserve(pool: &PgPool, email: &str) -> Result<Attempt> {
    let (attempts, locked_for): (i32, Option<i64>) = sqlx::query_as(
        "INSERT INTO admin_sign_in_lockouts AS l (email_hash, attempts, window_started_at) \
         VALUES ($1, 1, NOW()) \
         ON CONFLICT (email_hash) DO UPDATE SET \
             attempts = CASE \
                 WHEN l.locked_until > NOW() THEN l.attempts + 1 \
                 WHEN l.window_started_at <= NOW() - ($2::bigint * INTERVAL '1 second') THEN 1 \
                 ELSE l.attempts + 1 END, \
             window_started_at = CASE \
                 WHEN l.locked_until > NOW() THEN l.window_started_at \
                 WHEN l.window_started_at <= NOW() - ($2::bigint * INTERVAL '1 second') THEN NOW() \
                 ELSE l.window_started_at END, \
             locked_until = CASE \
                 WHEN l.locked_until > NOW() THEN l.locked_until \
                 WHEN l.window_started_at > NOW() - ($2::bigint * INTERVAL '1 second') \
                      AND l.attempts + 1 > $3 \
                     THEN NOW() + ($4::bigint * INTERVAL '1 second') \
                 ELSE NULL END \
         RETURNING attempts, \
             CASE WHEN locked_until > NOW() \
                  THEN CEIL(EXTRACT(EPOCH FROM locked_until - NOW()))::bigint END",
    )
    .bind(email_key(email))
    .bind(WINDOW_SECONDS)
    .bind(MAX_ATTEMPTS)
    .bind(LOCK_SECONDS)
    .fetch_one(pool)
    .await?;
    Ok(match locked_for {
        Some(seconds) => Attempt::Locked {
            retry_after: seconds.max(1) as u64,
            newly_locked: attempts == MAX_ATTEMPTS + 1,
        },
        None => Attempt::Allowed,
    })
}

/// Forget the attempts of `email` after a completed sign-in or
/// re-confirmation. Never lifts an active lock (a lock refuses before any
/// credential is checked, so nothing can succeed while it lasts).
pub async fn clear(pool: &PgPool, email: &str) -> Result<()> {
    sqlx::query(
        "DELETE FROM admin_sign_in_lockouts WHERE email_hash = $1 \
         AND (locked_until IS NULL OR locked_until <= NOW())",
    )
    .bind(email_key(email))
    .execute(pool)
    .await?;
    Ok(())
}

/// Delete up to `limit` rows whose window and lock have both ended
pub async fn sweep(pool: &PgPool, limit: i64) -> Result<u64> {
    let done = sqlx::query(
        "DELETE FROM admin_sign_in_lockouts WHERE email_hash IN \
         (SELECT email_hash FROM admin_sign_in_lockouts \
          WHERE window_started_at < NOW() - ($1::bigint * INTERVAL '1 second') \
            AND (locked_until IS NULL OR locked_until < NOW()) \
          LIMIT $2)",
    )
    .bind(WINDOW_SECONDS)
    .bind(limit)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_of_one_address_share_a_key() {
        assert_eq!(
            email_key(" Admin@Example.com "),
            email_key("admin@example.com")
        );
        assert_ne!(
            email_key("admin@example.com"),
            email_key("admin2@example.com")
        );
        assert_eq!(email_key("x").len(), 32);
    }
}
