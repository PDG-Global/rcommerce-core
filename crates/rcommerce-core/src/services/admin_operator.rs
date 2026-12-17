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

//! Operator commands for admin accounts, run from the CLI
//! (`rcommerce admin promote|demote|reset-2fa <email>`).
//!
//! Each change commits together with an `admin_audit_log` row whose actor is
//! [`AuditActor::Cli`] (whoever can run the CLI against the database; no
//! account is attached). Role changes end every session of the account
//! through the migration 031 trigger (which logs `admin.sessions_revoked`
//! with actor `system`); resetting the second factor ends them here.

use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::services::admin_audit::{self, AuditAction, AuditActor, AuditEvent};
use crate::services::admin_session::{self, RevokeReason};
use crate::services::admin_two_factor;
use crate::Result;

/// Result of a role command
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleChange {
    /// No account has this e-mail
    NoSuchAccount,
    /// The account already had the requested standing; nothing changed
    Unchanged { customer_id: Uuid, role: String },
    /// Changed (and audited)
    Changed {
        customer_id: Uuid,
        from: String,
        to: String,
    },
}

/// Result of [`reset_two_factor`]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwoFactorReset {
    NoSuchAccount,
    Reset {
        customer_id: Uuid,
        /// Whether an enrolment (confirmed or not) existed
        had_two_factor: bool,
        /// Live admin sessions ended
        sessions_ended: u64,
    },
}

/// Give the account the `admin` role
pub async fn promote(pool: &PgPool, email: &str) -> Result<RoleChange> {
    set_role(pool, email, "admin", AuditAction::AdminPromoted, |role| {
        role == "admin"
    })
    .await
}

/// Take the `admin` role away (the account becomes a `customer`). Accounts
/// that are not admins are left alone.
pub async fn demote(pool: &PgPool, email: &str) -> Result<RoleChange> {
    set_role(pool, email, "customer", AuditAction::AdminDemoted, |role| {
        role != "admin"
    })
    .await
}

async fn set_role(
    pool: &PgPool,
    email: &str,
    to: &str,
    action: AuditAction,
    already_done: impl Fn(&str) -> bool,
) -> Result<RoleChange> {
    let mut tx = pool.begin().await?;
    let row: Option<(Uuid, String)> =
        sqlx::query_as("SELECT id, role::text FROM customers WHERE email = $1 FOR UPDATE")
            .bind(email.trim())
            .fetch_optional(&mut *tx)
            .await?;
    let Some((customer_id, from)) = row else {
        return Ok(RoleChange::NoSuchAccount);
    };
    if already_done(&from) {
        return Ok(RoleChange::Unchanged {
            customer_id,
            role: from,
        });
    }
    // The role-change trigger (migration 031) ends every session of the
    // account in this same transaction.
    sqlx::query("UPDATE customers SET role = $2::customer_role, updated_at = NOW() WHERE id = $1")
        .bind(customer_id)
        .bind(to)
        .execute(&mut *tx)
        .await?;
    let event = AuditEvent::new(AuditActor::Cli, action)
        .entity("customer", customer_id)
        .changes(&json!({ "role": from }), &json!({ "role": to }));
    admin_audit::record(&mut *tx, &event).await?;
    tx.commit().await?;
    Ok(RoleChange::Changed {
        customer_id,
        from,
        to: to.to_string(),
    })
}

/// Remove the account's second factor (enrolment and recovery codes) and end
/// all its admin sessions, so it signs in with the password alone and can
/// enrol again. Audited even when nothing was enrolled.
pub async fn reset_two_factor(pool: &PgPool, email: &str) -> Result<TwoFactorReset> {
    let mut tx = pool.begin().await?;
    let customer_id: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM customers WHERE email = $1 FOR UPDATE")
            .bind(email.trim())
            .fetch_optional(&mut *tx)
            .await?;
    let Some(customer_id) = customer_id else {
        return Ok(TwoFactorReset::NoSuchAccount);
    };
    let had_two_factor = admin_two_factor::reset(&mut tx, customer_id).await?;
    let sessions_ended =
        admin_session::revoke_all_tx(&mut tx, customer_id, RevokeReason::SecondFactorReset).await?;
    let event = AuditEvent::new(AuditActor::Cli, AuditAction::AdminTwoFactorReset)
        .entity("customer", customer_id)
        .changes(
            &json!({"second_factor": had_two_factor, "live_admin_sessions": sessions_ended}),
            &json!({"second_factor": false, "live_admin_sessions": 0}),
        );
    admin_audit::record(&mut *tx, &event).await?;
    tx.commit().await?;
    Ok(TwoFactorReset::Reset {
        customer_id,
        had_two_factor,
        sessions_ended,
    })
}
