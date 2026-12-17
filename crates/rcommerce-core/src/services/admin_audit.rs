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

//! Admin audit log: an append-only record of privileged activity.
//!
//! One row in `admin_audit_log` (migration 030) per admin sign-in, per admin
//! view of a customer's data, per admin change to an order, and per
//! two-factor event (enrolment, codes, re-confirmation, lockout) and operator
//! command (`rcommerce admin ...`, actor `cli`). Rows never hold passwords,
//! codes, secrets or recovery codes. The table
//! refuses UPDATE, DELETE and TRUNCATE, so rows written here are final.
//!
//! Build an [`AuditEvent`] and pass it to [`record`] with either the pool or
//! an open transaction. Write actions should be recorded in the same
//! transaction as the change wherever one exists, so a committed change always
//! has its audit row.

use std::net::IpAddr;

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::Result;

/// Longest user agent stored; longer ones are cut (in characters, not bytes).
pub const MAX_USER_AGENT_CHARS: usize = 512;

/// Longest admin-typed reason stored; longer ones are cut (in characters).
pub const MAX_REASON_CHARS: usize = 1000;

/// What was done. Stored as the dotted name from [`AuditAction::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditAction {
    /// An admin account signed in
    AdminSignIn,
    /// A sign-in for an admin account was refused
    AdminSignInFailed,
    /// An admin signed out of a browser session
    AdminSignOut,
    /// An account's admin sessions were ended by a password change or reset
    /// (role changes write the same action from a database trigger)
    AdminSessionsRevoked,
    /// An admin opened an order's detail view
    OrderViewed,
    /// An admin opened a customer's detail view
    CustomerViewed,
    /// An admin cancelled an order
    OrderCancelled,
    /// An admin moved an order to another status
    OrderStatusChanged,
    /// An admin refunded an order
    OrderRefunded,
    /// An admin refunded a payment directly
    PaymentRefunded,
    /// An admin marked an order as shipped
    FulfillmentCreated,
    /// An admin flagged or unflagged an order as a test order
    OrderTestFlagChanged,
    /// The password of an account with a second factor was accepted; the
    /// session waits for the code
    AdminSignInCodeRequired,
    /// A wrong second-factor code was offered at sign-in
    AdminSignInCodeFailed,
    /// A recovery code was spent (sign-in)
    AdminRecoveryCodeUsed,
    /// An admin confirmed a TOTP authenticator
    AdminTwoFactorEnrolled,
    /// An operator removed an admin's second factor
    AdminTwoFactorReset,
    /// An admin re-confirmed (code or password) before a money-moving action
    AdminReconfirmed,
    /// A re-confirmation failed
    AdminReconfirmFailed,
    /// The account was locked at the admin sign-in surface
    AdminLockedOut,
    /// An operator gave an account the admin role
    AdminPromoted,
    /// An operator took the admin role away
    AdminDemoted,
}

impl AuditAction {
    /// Value stored in `admin_audit_log.action`
    pub fn as_str(self) -> &'static str {
        match self {
            AuditAction::AdminSignIn => "admin.sign_in",
            AuditAction::AdminSignInFailed => "admin.sign_in_failed",
            AuditAction::AdminSignOut => "admin.sign_out",
            AuditAction::AdminSessionsRevoked => "admin.sessions_revoked",
            AuditAction::OrderViewed => "order.viewed",
            AuditAction::CustomerViewed => "customer.viewed",
            AuditAction::OrderCancelled => "order.cancelled",
            AuditAction::OrderStatusChanged => "order.status_changed",
            AuditAction::OrderRefunded => "order.refunded",
            AuditAction::PaymentRefunded => "payment.refunded",
            AuditAction::FulfillmentCreated => "fulfillment.created",
            AuditAction::OrderTestFlagChanged => "order.test_flag_changed",
            AuditAction::AdminSignInCodeRequired => "admin.sign_in_code_required",
            AuditAction::AdminSignInCodeFailed => "admin.sign_in_code_failed",
            AuditAction::AdminRecoveryCodeUsed => "admin.recovery_code_used",
            AuditAction::AdminTwoFactorEnrolled => "admin.two_factor_enrolled",
            AuditAction::AdminTwoFactorReset => "admin.two_factor_reset",
            AuditAction::AdminReconfirmed => "admin.reconfirmed",
            AuditAction::AdminReconfirmFailed => "admin.reconfirm_failed",
            AuditAction::AdminLockedOut => "admin.locked_out",
            AuditAction::AdminPromoted => "admin.promoted",
            AuditAction::AdminDemoted => "admin.demoted",
        }
    }
}

/// Who did it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditActor {
    /// A signed-in admin account (customer row with the admin role)
    Admin { customer_id: Uuid },
    /// An API key, optionally owned by an account
    ApiKey {
        key_id: Uuid,
        customer_id: Option<Uuid>,
    },
    /// The application itself (scheduled jobs, webhooks)
    System,
    /// An operator at the command line (`rcommerce admin ...`): whoever can
    /// run the CLI against the database; no account is attached
    Cli,
}

impl AuditActor {
    /// Value stored in `admin_audit_log.actor_kind`
    pub fn kind(self) -> &'static str {
        match self {
            AuditActor::Admin { .. } => "admin",
            AuditActor::ApiKey { .. } => "api_key",
            AuditActor::System => "system",
            AuditActor::Cli => "cli",
        }
    }

    fn customer_id(self) -> Option<Uuid> {
        match self {
            AuditActor::Admin { customer_id } => Some(customer_id),
            AuditActor::ApiKey { customer_id, .. } => customer_id,
            AuditActor::System | AuditActor::Cli => None,
        }
    }

    fn api_key_id(self) -> Option<Uuid> {
        match self {
            AuditActor::ApiKey { key_id, .. } => Some(key_id),
            _ => None,
        }
    }
}

/// One audit row, built up before it is recorded
#[derive(Debug, Clone, PartialEq)]
pub struct AuditEvent {
    pub id: Uuid,
    pub actor: AuditActor,
    pub action: AuditAction,
    pub entity_type: Option<&'static str>,
    pub entity_id: Option<Uuid>,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    /// Some(..) for browser admin sessions; None for bearer tokens and API keys
    pub used_second_factor: Option<bool>,
    /// `{"before": {...}, "after": {...}}` with only the changed fields
    pub changes: Option<Value>,
    /// Free text the admin typed (cancel/refund reason, status note); stored
    /// as `changes.reason`
    pub reason: Option<String>,
}

impl AuditEvent {
    pub fn new(actor: AuditActor, action: AuditAction) -> Self {
        Self {
            id: Uuid::new_v4(),
            actor,
            action,
            entity_type: None,
            entity_id: None,
            ip_address: None,
            user_agent: None,
            used_second_factor: None,
            changes: None,
            reason: None,
        }
    }

    /// The object acted on, e.g. `("order", order_id)`
    pub fn entity(mut self, entity_type: &'static str, entity_id: Uuid) -> Self {
        self.entity_type = Some(entity_type);
        self.entity_id = Some(entity_id);
        self
    }

    /// Client IP; pass the resolver's answer, never a raw forwarding header
    pub fn ip_address(mut self, ip: Option<IpAddr>) -> Self {
        self.ip_address = ip.map(|ip| ip.to_string());
        self
    }

    /// User agent, cut to [`MAX_USER_AGENT_CHARS`] characters
    pub fn user_agent(mut self, user_agent: Option<&str>) -> Self {
        self.user_agent = user_agent.map(|ua| truncate_chars(ua, MAX_USER_AGENT_CHARS));
        self
    }

    /// The admin's own note for the action, cut to [`MAX_REASON_CHARS`]
    /// characters. Blank notes are not stored.
    pub fn reason(mut self, reason: Option<&str>) -> Self {
        self.reason = reason
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(|r| truncate_chars(r, MAX_REASON_CHARS));
        self
    }

    /// The value stored in `admin_audit_log.changes`: the before/after diff
    /// plus `reason` when the admin gave one. Stored as plain JSON strings.
    pub fn changes_json(&self) -> Option<Value> {
        let Some(reason) = &self.reason else {
            return self.changes.clone();
        };
        let mut changes = match &self.changes {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        changes.insert("reason".to_string(), Value::String(reason.clone()));
        Some(Value::Object(changes))
    }

    /// Whether the acting session passed a second factor (None: not a
    /// session sign-in, e.g. a bearer token or API key)
    pub fn used_second_factor(mut self, used: Option<bool>) -> Self {
        self.used_second_factor = used;
        self
    }

    /// Record what changed between two snapshots. Only top-level fields whose
    /// values differ are kept, and fields that look like credentials are
    /// dropped whatever the caller passed. Nothing changed: no `changes`.
    pub fn changes(mut self, before: &Value, after: &Value) -> Self {
        self.changes = diff_changes(before, after);
        self
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((cut, _)) => text[..cut].to_string(),
        None => text.to_string(),
    }
}

/// Field names never written to the log, even when a caller passes them.
fn is_sensitive_field(name: &str) -> bool {
    const MARKERS: [&str; 8] = [
        "password",
        "token",
        "secret",
        "hash",
        "cvv",
        "cvc",
        "card_number",
        "api_key",
    ];
    let name = name.to_ascii_lowercase();
    MARKERS.iter().any(|marker| name.contains(marker))
}

/// `{"before": {...}, "after": {...}}` restricted to the top-level fields that
/// differ; a field present on one side only is null on the other. Non-object
/// snapshots are compared whole.
pub fn diff_changes(before: &Value, after: &Value) -> Option<Value> {
    let (Some(before_map), Some(after_map)) = (before.as_object(), after.as_object()) else {
        return (before != after).then(|| serde_json::json!({ "before": before, "after": after }));
    };

    let mut changed_before = Map::new();
    let mut changed_after = Map::new();
    let keys = before_map
        .keys()
        .chain(after_map.keys().filter(|k| !before_map.contains_key(*k)));
    for key in keys {
        if is_sensitive_field(key) {
            continue;
        }
        let old = before_map.get(key).unwrap_or(&Value::Null);
        let new = after_map.get(key).unwrap_or(&Value::Null);
        if old != new {
            changed_before.insert(key.clone(), old.clone());
            changed_after.insert(key.clone(), new.clone());
        }
    }
    if changed_after.is_empty() {
        return None;
    }
    Some(serde_json::json!({ "before": changed_before, "after": changed_after }))
}

/// Insert one audit row. `executor` is the pool or an open transaction
/// (`&mut *tx`); inside a transaction the row commits or rolls back with it.
pub async fn record<'e, E>(executor: E, event: &AuditEvent) -> Result<()>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query(
        "INSERT INTO admin_audit_log (id, actor_customer_id, actor_kind, actor_api_key_id, \
         action, entity_type, entity_id, ip_address, user_agent, used_second_factor, changes) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(event.id)
    .bind(event.actor.customer_id())
    .bind(event.actor.kind())
    .bind(event.actor.api_key_id())
    .bind(event.action.as_str())
    .bind(event.entity_type)
    .bind(event.entity_id)
    .bind(event.ip_address.as_deref())
    .bind(event.user_agent.as_deref())
    .bind(event.used_second_factor)
    .bind(event.changes_json())
    .execute(executor)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn admin() -> AuditActor {
        AuditActor::Admin {
            customer_id: Uuid::new_v4(),
        }
    }

    #[test]
    fn user_agent_is_cut_to_512_characters() {
        let long = "a".repeat(2000);
        let event = AuditEvent::new(admin(), AuditAction::OrderViewed).user_agent(Some(&long));
        assert_eq!(event.user_agent.unwrap().len(), MAX_USER_AGENT_CHARS);

        // Characters, not bytes: a multi-byte agent is not split mid-character.
        let wide = "é".repeat(600);
        let event = AuditEvent::new(admin(), AuditAction::OrderViewed).user_agent(Some(&wide));
        let kept = event.user_agent.unwrap();
        assert_eq!(kept.chars().count(), MAX_USER_AGENT_CHARS);
        assert!(wide.starts_with(&kept));

        let short = "Mozilla/5.0";
        let event = AuditEvent::new(admin(), AuditAction::OrderViewed).user_agent(Some(short));
        assert_eq!(event.user_agent.as_deref(), Some(short));

        let event = AuditEvent::new(admin(), AuditAction::OrderViewed).user_agent(None);
        assert_eq!(event.user_agent, None);
    }

    #[test]
    fn changes_keep_only_changed_fields() {
        let before = json!({"status": "confirmed", "payment_status": "paid", "currency": "USD"});
        let after = json!({"status": "cancelled", "payment_status": "paid", "currency": "USD"});
        let event = AuditEvent::new(admin(), AuditAction::OrderCancelled).changes(&before, &after);
        assert_eq!(
            event.changes,
            Some(json!({
                "before": {"status": "confirmed"},
                "after": {"status": "cancelled"},
            }))
        );
    }

    #[test]
    fn fields_on_one_side_only_are_null_on_the_other() {
        let before = json!({"status": "paid"});
        let after = json!({"status": "paid", "refund": {"amount": "5.00", "currency": "USD"}});
        assert_eq!(
            diff_changes(&before, &after),
            Some(json!({
                "before": {"refund": null},
                "after": {"refund": {"amount": "5.00", "currency": "USD"}},
            }))
        );
    }

    #[test]
    fn nothing_changed_means_no_changes() {
        let snapshot = json!({"status": "confirmed"});
        let event =
            AuditEvent::new(admin(), AuditAction::OrderStatusChanged).changes(&snapshot, &snapshot);
        assert_eq!(event.changes, None);
    }

    #[test]
    fn credential_fields_are_never_recorded() {
        let before = json!({"password_hash": "old", "api_token": "t1", "email": "a@example.com"});
        let after = json!({"password_hash": "new", "api_token": "t2", "email": "b@example.com"});
        assert_eq!(
            diff_changes(&before, &after),
            Some(json!({
                "before": {"email": "a@example.com"},
                "after": {"email": "b@example.com"},
            }))
        );
        let only_secrets = json!({"Card_Number": "4242", "cvv": "123"});
        assert_eq!(diff_changes(&json!({}), &only_secrets), None);
    }

    #[test]
    fn reason_is_capped_and_stored_beside_the_diff() {
        let before = json!({"status": "confirmed"});
        let after = json!({"status": "cancelled"});
        let event = AuditEvent::new(admin(), AuditAction::OrderCancelled)
            .changes(&before, &after)
            .reason(Some("  customer asked <b>twice</b>  "));
        assert_eq!(
            event.changes_json(),
            Some(json!({
                "before": {"status": "confirmed"},
                "after": {"status": "cancelled"},
                "reason": "customer asked <b>twice</b>",
            }))
        );

        // Reason alone (nothing changed) is still recorded.
        let event = AuditEvent::new(admin(), AuditAction::OrderRefunded).reason(Some("dup"));
        assert_eq!(event.changes_json(), Some(json!({"reason": "dup"})));

        let long = "é".repeat(MAX_REASON_CHARS + 50);
        let event = AuditEvent::new(admin(), AuditAction::OrderRefunded).reason(Some(&long));
        assert_eq!(
            event.reason.as_ref().unwrap().chars().count(),
            MAX_REASON_CHARS
        );

        for blank in [None, Some(""), Some("   ")] {
            let event = AuditEvent::new(admin(), AuditAction::OrderRefunded).reason(blank);
            assert_eq!(event.reason, None);
            assert_eq!(event.changes_json(), None);
        }
    }

    #[test]
    fn actors_and_actions_have_stable_names() {
        let key = Uuid::new_v4();
        let owner = Uuid::new_v4();
        let api = AuditActor::ApiKey {
            key_id: key,
            customer_id: Some(owner),
        };
        assert_eq!(api.kind(), "api_key");
        assert_eq!(api.api_key_id(), Some(key));
        assert_eq!(api.customer_id(), Some(owner));
        assert_eq!(admin().kind(), "admin");
        assert_eq!(AuditActor::System.kind(), "system");
        assert_eq!(AuditActor::System.customer_id(), None);
        assert_eq!(AuditActor::Cli.kind(), "cli");
        assert_eq!(AuditActor::Cli.customer_id(), None);
        for action in [
            AuditAction::AdminSignInCodeRequired,
            AuditAction::AdminSignInCodeFailed,
            AuditAction::AdminRecoveryCodeUsed,
            AuditAction::AdminTwoFactorEnrolled,
            AuditAction::AdminTwoFactorReset,
            AuditAction::AdminReconfirmed,
            AuditAction::AdminReconfirmFailed,
            AuditAction::AdminLockedOut,
            AuditAction::AdminPromoted,
            AuditAction::AdminDemoted,
        ] {
            assert!(action.as_str().starts_with("admin."));
            assert!(action.as_str().len() <= 64);
        }

        assert_eq!(AuditAction::AdminSignIn.as_str(), "admin.sign_in");
        assert_eq!(
            AuditAction::AdminSignInFailed.as_str(),
            "admin.sign_in_failed"
        );
        assert_eq!(AuditAction::OrderCancelled.as_str(), "order.cancelled");
        assert_eq!(
            AuditAction::FulfillmentCreated.as_str(),
            "fulfillment.created"
        );
        assert_eq!(
            AuditAction::OrderTestFlagChanged.as_str(),
            "order.test_flag_changed"
        );
        assert_eq!(AuditAction::AdminSignOut.as_str(), "admin.sign_out");
        assert_eq!(
            AuditAction::AdminSessionsRevoked.as_str(),
            "admin.sessions_revoked"
        );
    }

    #[test]
    fn builder_sets_entity_and_ip() {
        let order = Uuid::new_v4();
        let event = AuditEvent::new(admin(), AuditAction::OrderViewed)
            .entity("order", order)
            .ip_address(Some("203.0.113.9".parse().unwrap()));
        assert_eq!(event.entity_type, Some("order"));
        assert_eq!(event.entity_id, Some(order));
        assert_eq!(event.ip_address.as_deref(), Some("203.0.113.9"));
        assert_eq!(event.used_second_factor, None);
    }
}
