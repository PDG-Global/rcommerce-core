//! Request-side helpers for the admin audit log
//! (`rcommerce_core::services::admin_audit`).
//!
//! [`AuditContext`] is an extractor carrying the facts every audit row needs
//! from the request: the client IP resolved by `client_ip_middleware` (trusted
//! proxy aware; raw forwarding headers are never read here) and the user agent.
//!
//! Two ways to record:
//! - [`record_best_effort`] for views and sign-ins: a failed insert is logged
//!   and the request is still served. Refusing to show an order because the
//!   log is briefly unavailable would turn an audit outage into a store outage,
//!   and nothing was changed that the row would have to account for.
//! - [`record_or_fail`] (or `admin_audit::record` on an open transaction) for
//!   writes: if the change happened, its audit row must exist, so a failed
//!   insert fails the request.

use std::convert::Infallible;
use std::net::IpAddr;

use axum::extract::FromRequestParts;
use axum::http::{header, request::Parts};
use sqlx::PgPool;

use rcommerce_core::services::admin_audit::{self, AuditAction, AuditActor, AuditEvent};
use rcommerce_core::Error;

use crate::middleware::{ClientIp, JwtAuth};

/// Client IP and user agent of the current request
#[derive(Debug, Clone, Default)]
pub struct AuditContext {
    pub ip: Option<IpAddr>,
    pub user_agent: Option<String>,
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
        })
    }
}

impl AuditContext {
    /// An event by `actor`, stamped with this request's IP and user agent
    pub fn event(&self, actor: AuditActor, action: AuditAction) -> AuditEvent {
        AuditEvent::new(actor, action)
            .ip_address(self.ip)
            .user_agent(self.user_agent.as_deref())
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

/// Record a view or sign-in; failures are logged, never returned.
pub async fn record_best_effort(pool: &PgPool, event: &AuditEvent) {
    if let Err(e) = admin_audit::record(pool, event).await {
        tracing::error!(
            action = event.action.as_str(),
            entity_id = ?event.entity_id,
            "Failed to write admin audit log entry: {}",
            e
        );
    }
}

/// Record a write that already happened outside a transaction; a failed
/// insert becomes a 500 so an unaudited change is never reported as success.
pub async fn record_or_fail(pool: &PgPool, event: &AuditEvent) -> Result<(), Error> {
    admin_audit::record(pool, event).await.map_err(|e| {
        tracing::error!(
            action = event.action.as_str(),
            entity_id = ?event.entity_id,
            "Failed to write admin audit log entry for a completed change: {}",
            e
        );
        Error::internal("Failed to record audit log entry")
    })
}
