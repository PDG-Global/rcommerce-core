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

//! Request-side helpers for the admin audit log
//! (`rcommerce_core::services::admin_audit`).
//!
//! [`AuditContext`] is an extractor carrying the facts every audit row needs
//! from the request: the client IP resolved by `client_ip_middleware` (trusted
//! proxy aware; raw forwarding headers are never read here) and the user agent.
//!
//! Two ways to record:
//! - [`record_best_effort`] for views, sign-ins, and writes that were already
//!   committed before the audit insert (order cancel, refund, status change:
//!   the order service commits them through the pool, often after a gateway
//!   call). A failed insert is logged at error level with every field of the
//!   event, so the row can be reconstructed from the logs, and the request
//!   still succeeds: failing it would tell the client a cancel or refund did
//!   not happen when it did, inviting a retry of something that moved money.
//! - `admin_audit::record` inside the change's own transaction (fulfillment,
//!   payment refund), or [`record_or_fail`] right after a single-statement
//!   write (test-order flag): a failed insert fails the request, and for the
//!   transactional ones rolls the change back with it.

use std::convert::Infallible;
use std::net::IpAddr;

use axum::extract::FromRequestParts;
use axum::http::{header, request::Parts};
use sqlx::PgPool;

use rcommerce_core::services::admin_audit::{self, AuditAction, AuditActor, AuditEvent};
use rcommerce_core::Error;

use crate::admin_session::AdminSessionAuth;
use crate::middleware::{ClientIp, JwtAuth};

/// Client IP and user agent of the current request
#[derive(Debug, Clone, Default)]
pub struct AuditContext {
    pub ip: Option<IpAddr>,
    pub user_agent: Option<String>,
    /// Set when the request came from a browser admin session: whether that
    /// session passed a second factor. None for bearer tokens and API keys.
    pub used_second_factor: Option<bool>,
}

impl<S> FromRequestParts<S> for AuditContext
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self {
            ip: parts.extensions.get::<ClientIp>().map(ClientIp::ip),
            user_agent: parts
                .headers
                .get(header::USER_AGENT)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
            used_second_factor: parts
                .extensions
                .get::<AdminSessionAuth>()
                .map(|auth| auth.session.second_factor_verified),
        })
    }
}

impl AuditContext {
    /// An event by `actor`, stamped with this request's IP and user agent
    pub fn event(&self, actor: AuditActor, action: AuditAction) -> AuditEvent {
        AuditEvent::new(actor, action)
            .ip_address(self.ip)
            .user_agent(self.user_agent.as_deref())
            .used_second_factor(self.used_second_factor)
    }

    /// An event by the signed-in admin behind `auth`
    pub fn admin_event(&self, auth: &JwtAuth, action: AuditAction) -> AuditEvent {
        self.event(
            AuditActor::Admin {
                customer_id: auth.customer_id,
            },
            action,
        )
    }
}

/// Record an event whose request must not fail on an audit outage; a failed
/// insert is logged with the full event, never returned.
pub async fn record_best_effort(pool: &PgPool, event: &AuditEvent) {
    if let Err(e) = admin_audit::record(pool, event).await {
        log_unrecorded(event, &e);
    }
}

/// Every column of the row that could not be written, at error level.
fn log_unrecorded(event: &AuditEvent, error: &rcommerce_core::Error) {
    tracing::error!(
        audit_id = %event.id,
        actor_kind = event.actor.kind(),
        actor = ?event.actor,
        action = event.action.as_str(),
        entity_type = ?event.entity_type,
        entity_id = ?event.entity_id,
        ip_address = ?event.ip_address,
        user_agent = ?event.user_agent,
        used_second_factor = ?event.used_second_factor,
        changes = %event
            .changes_json()
            .map(|c| c.to_string())
            .unwrap_or_default(),
        "Failed to write admin audit log entry; event follows in fields: {}",
        error
    );
}

/// Record a single-statement write right after it; a failed insert is
/// logged with the full event and becomes a 500.
pub async fn record_or_fail(pool: &PgPool, event: &AuditEvent) -> Result<(), Error> {
    admin_audit::record(pool, event).await.map_err(|e| {
        log_unrecorded(event, &e);
        Error::internal("Failed to record audit log entry")
    })
}
