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

pub mod products;

use crate::admin_audit::{record_or_fail, AuditContext};
use crate::middleware::JwtAuth;
use crate::state::AppState;
use axum::{
    extract::State,
    routing::{get, patch},
    Extension, Json, Router,
};
use rcommerce_core::repository::statistics_repository::PgStatisticsRepository;
use rcommerce_core::repository::ApiKeyRepository;
use rcommerce_core::services::admin_audit::AuditAction;
use rcommerce_core::services::statistics_service::StatisticsService;
use rcommerce_core::Error;

/// Get admin dashboard stats
///
/// GET /api/v1/admin/stats
pub async fn get_stats(State(state): State<AppState>) -> Result<Json<serde_json::Value>, Error> {
    let repository = PgStatisticsRepository::new(state.db.pool().clone());
    let service = StatisticsService::with_repository(repository);

    match service.get_dashboard_metrics().await {
        Ok(metrics) => Ok(Json(serde_json::json!({
            "status": "ok",
            "stats": {
                "total_orders": metrics.total_orders,
                "total_customers": metrics.total_customers,
                "total_revenue": metrics.total_revenue,
                "pending_orders": metrics.pending_orders,
            }
        }))),
        Err(e) => {
            tracing::error!("Failed to compute admin dashboard stats: {}", e);
            Err(Error::internal("Failed to compute dashboard statistics"))
        }
    }
}

/// List all API keys (admin only)
///
/// GET /api/v1/admin/api-keys
///
/// Returns key metadata only; secrets (key hashes) are never exposed.
pub async fn list_api_keys(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, Error> {
    let keys = state.api_key_repository.list_all().await?;

    let api_keys: Vec<serde_json::Value> = keys
        .into_iter()
        .map(|k| {
            serde_json::json!({
                "id": k.id,
                "key_prefix": k.key_prefix,
                "name": k.name,
                "scopes": k.scopes,
                "is_active": k.is_active,
                "customer_id": k.customer_id,
                "expires_at": k.expires_at,
                "last_used_at": k.last_used_at,
                "rate_limit_per_minute": k.rate_limit_per_minute,
                "created_at": k.created_at,
                "revoked_at": k.revoked_at,
                "revoked_reason": k.revoked_reason,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "api_keys": api_keys
    })))
}

/// Request body for flagging/unflagging an order as a test order.
#[derive(Debug, serde::Deserialize)]
pub struct SetOrderTestFlagBody {
    pub test: bool,
}

/// Flag or unflag an order as a test order (admin only; the whole admin
/// router sits behind the admin auth middleware).
///
/// PATCH /api/v1/admin/orders/:id with {"test": true|false}
///
/// Test orders are excluded from accounting exports; the accounting team
/// flags owner-created manual test orders through this endpoint.
pub async fn set_order_test_flag(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    audit: AuditContext,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
    Json(body): Json<SetOrderTestFlagBody>,
) -> Result<Json<serde_json::Value>, Error> {
    // One statement reads the previous flag (row-locked) and writes the new
    // one, so the audit row's "before" is the value this update replaced.
    let order = sqlx::query_as::<_, (uuid::Uuid, String, bool, bool)>(
        "UPDATE orders o SET test = $1, updated_at = NOW() \
         FROM (SELECT id, test FROM orders WHERE id = $2 FOR UPDATE) prev \
         WHERE o.id = prev.id \
         RETURNING o.id, o.order_number, o.test, prev.test",
    )
    .bind(body.test)
    .bind(id)
    .fetch_optional(state.db.pool())
    .await?;

    let Some((id, order_number, test, previous)) = order else {
        return Err(Error::not_found("Order not found"));
    };

    // Single statement, no transaction to join: recorded right after, and a
    // failed insert fails the request. Setting the flag to its current value
    // is still recorded (with no changes), as the admin did act.
    let event = audit
        .admin_event(&auth, AuditAction::OrderTestFlagChanged)
        .entity("order", id)
        .changes(
            &serde_json::json!({ "test": previous }),
            &serde_json::json!({ "test": test }),
        );
    record_or_fail(state.db.pool(), &event).await?;

    Ok(Json(serde_json::json!({
        "id": id,
        "order_number": order_number,
        "test": test,
    })))
}

/// Router for admin routes
///
/// Route paths already carry the "/admin" prefix; the server merges this
/// router directly under /api/v1 (nesting it under "/admin" again would
/// produce double-prefixed paths like /api/v1/admin/admin/stats).
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/stats", get(get_stats))
        .route("/admin/api-keys", get(list_api_keys))
        .route("/admin/orders/{id}", patch(set_order_test_flag))
        .merge(products::router())
}
