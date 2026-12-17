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

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post, put},
    Json, Router,
};
use rust_decimal::Decimal;

use rcommerce_core::order::OrderStatus as LifecycleOrderStatus;
use rcommerce_core::services::admin_audit::{self, AuditAction, AuditEvent};
use rcommerce_core::Error;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::admin_audit::{record_best_effort, AuditContext};
use crate::admin_session::{require_reconfirm, AdminSessionAuth, GuardedError};
use crate::middleware::JwtAuth;
use crate::state::AppState;
use axum::Extension;

/// Order response
#[derive(Debug, Serialize)]
pub struct OrderResponse {
    pub id: Uuid,
    pub order_number: String,
    pub customer_id: Option<Uuid>,
    pub customer_email: String,
    pub status: String,
    pub payment_status: String,
    pub fulfillment_status: String,
    pub currency: String,
    pub subtotal: Decimal,
    pub tax_total: Decimal,
    pub shipping_total: Decimal,
    pub discount_total: Decimal,
    pub coupon_code: Option<String>,
    pub total: Decimal,
    pub items: Vec<OrderItemResponse>,
    /// Visible line count: bundle component lines are left out, matching
    /// what the order page and invoice show.
    pub item_count: i32,
    pub payments: Vec<OrderPaymentResponse>,
    pub billing_address: Option<serde_json::Value>,
    pub shipping_address: Option<serde_json::Value>,
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fulfillments: Vec<OrderFulfillmentResponse>,
    pub created_at: String,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct OrderFulfillmentResponse {
    pub id: Uuid,
    pub status: String,
    pub tracking_number: Option<String>,
    pub tracking_url: Option<String>,
    pub tracking_company: Option<String>,
    pub shipped_at: Option<chrono::DateTime<chrono::Utc>>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Serialize)]
pub struct OrderPaymentResponse {
    pub id: Uuid,
    pub amount: Decimal,
    pub currency: String,
    pub status: String,
    pub gateway: String,
    pub card_brand: Option<String>,
    pub card_last_four: Option<String>,
    pub processed_at: Option<String>,
    pub refunds: Vec<OrderRefundResponse>,
}

#[derive(Debug, Serialize)]
pub struct OrderRefundResponse {
    pub id: Uuid,
    pub amount: Decimal,
    pub currency: String,
    pub status: String,
    pub reason: Option<String>,
    pub gateway_refund_id: Option<String>,
    pub created_at: String,
    pub settled_at: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
struct RefundRow {
    id: Uuid,
    payment_id: Uuid,
    amount: Decimal,
    currency_text: String,
    status_text: String,
    reason: Option<String>,
    gateway_refund_id: Option<String>,
    created_at: chrono::DateTime<chrono::Utc>,
    settled_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, sqlx::FromRow)]
struct PaymentRow {
    id: Uuid,
    amount: Decimal,
    currency_text: String,
    status_text: String,
    gateway: String,
    card_brand: Option<String>,
    card_last_four: Option<String>,
    processed_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Serialize)]
pub struct OrderItemResponse {
    pub id: Uuid,
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub name: String,
    pub sku: Option<String>,
    pub quantity: i32,
    pub price: Decimal,
    pub total: Decimal,
    /// True for bundle component lines (hidden on the order page/invoice).
    pub is_bundle_component: bool,
}

const ORDER_COLUMNS: &str = "id, order_number, customer_id, customer_email, currency::text AS currency_text, order_type, subtotal, tax_total, shipping_total, discount_total, total, status, payment_status, fulfillment_status, shipping_address_id, billing_address_id, payment_method, shipping_method, notes, tags, draft, subscription_id, billing_cycle, coupon_code, coupon_id, ip_address, user_agent, metadata, shipping_address, billing_address, created_at, updated_at, completed_at, cancelled_at";

/// Visible line count: bundle component lines are left out, matching what
/// the order page and invoice show (a 2-component bundle reads as 1 item).
fn visible_item_count(items: &[OrderItemResponse]) -> i32 {
    items.iter().filter(|i| !i.is_bundle_component).count() as i32
}

/// Paging parameters for the order list. Defaults: page 1, 10 per page.
/// `per_page` is capped at 50 so one request cannot dump the whole table.
#[derive(Debug, Deserialize)]
pub struct OrderListQuery {
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

/// List orders for the authenticated customer (or all orders for admin),
/// newest first, paged in SQL. `meta.total` is the FULL count for the
/// caller's scope — the customer filter is a bound WHERE clause, never a
/// post-fetch trim — so the storefront can render "Showing 11-20 of 47".
/// A page past the end returns an empty list with the real meta.
pub async fn list_orders(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    axum::extract::Query(query): axum::extract::Query<OrderListQuery>,
) -> Result<Json<serde_json::Value>, Error> {
    let page = query.page.unwrap_or(1);
    let per_page = query.per_page.unwrap_or(10);
    if page < 1 {
        return Err(Error::validation("page must be at least 1"));
    }
    if !(1..=50).contains(&per_page) {
        return Err(Error::validation("per_page must be between 1 and 50"));
    }
    let offset = (page - 1)
        .checked_mul(per_page)
        .ok_or_else(|| Error::validation("page is too large"))?;

    // Stable order: created_at newest first, id as the tiebreaker so equal
    // timestamps cannot shuffle rows between pages.
    let (total, orders) = if auth.is_admin() {
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
            .fetch_one(state.db.pool())
            .await
            .map_err(|e| {
                tracing::error!("Failed to count orders: {}", e);
                Error::internal("Failed to list orders")
            })?;
        let orders = sqlx::query_as::<_, rcommerce_core::models::Order>(sqlx::AssertSqlSafe(
            format!(
                "SELECT {} FROM orders ORDER BY created_at DESC, id DESC LIMIT $1 OFFSET $2",
                ORDER_COLUMNS
            )
            .as_str(),
        ))
        .bind(per_page)
        .bind(offset)
        .fetch_all(state.db.pool())
        .await
        .map_err(|e| {
            tracing::error!("Failed to list orders: {}", e);
            Error::internal("Failed to list orders")
        })?;
        (total, orders)
    } else {
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders WHERE customer_id = $1")
            .bind(auth.customer_id)
            .fetch_one(state.db.pool())
            .await
            .map_err(|e| {
                tracing::error!("Failed to count customer orders: {}", e);
                Error::internal("Failed to list orders")
            })?;
        let orders = sqlx::query_as::<_, rcommerce_core::models::Order>(sqlx::AssertSqlSafe(
            format!(
                "SELECT {} FROM orders WHERE customer_id = $1 ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3",
                ORDER_COLUMNS
            )
            .as_str(),
        ))
        .bind(auth.customer_id)
        .bind(per_page)
        .bind(offset)
        .fetch_all(state.db.pool())
        .await
        .map_err(|e| {
            tracing::error!("Failed to list customer orders: {}", e);
            Error::internal("Failed to list orders")
        })?;
        (total, orders)
    };

    let order_ids: Vec<Uuid> = orders.iter().map(|order| order.id).collect();
    let mut items_by_order: std::collections::HashMap<Uuid, Vec<OrderItemResponse>> =
        std::collections::HashMap::new();
    if !order_ids.is_empty() {
        let items = sqlx::query_as::<_, rcommerce_core::models::OrderItem>(
            "SELECT * FROM order_items WHERE order_id = ANY($1)",
        )
        .bind(&order_ids)
        .fetch_all(state.db.pool())
        .await
        .map_err(|e| {
            tracing::error!("Failed to load items for order list: {}", e);
            Error::internal("Failed to list orders")
        })?;
        for item in items {
            items_by_order
                .entry(item.order_id)
                .or_default()
                .push(OrderItemResponse {
                    id: item.id,
                    product_id: item.product_id,
                    variant_id: item.variant_id,
                    name: item.title,
                    sku: item.sku,
                    quantity: item.quantity,
                    price: item.price,
                    total: item.total,
                    is_bundle_component: item.is_bundle_component == Some(true),
                });
        }
    }

    let order_responses: Vec<OrderResponse> = orders
        .into_iter()
        .map(|o| OrderResponse {
            id: o.id,
            order_number: o.order_number,
            customer_id: o.customer_id,
            customer_email: o.customer_email,
            status: o.status.as_label().to_string(),
            payment_status: o.payment_status.as_label().to_string(),
            fulfillment_status: o.fulfillment_status.as_label().to_string(),
            currency: o.currency.to_string(),
            subtotal: o.subtotal,
            tax_total: o.tax_total,
            shipping_total: o.shipping_total,
            discount_total: o.discount_total,
            coupon_code: o.coupon_code.clone(),
            total: o.total,
            item_count: items_by_order
                .get(&o.id)
                .map(|v| visible_item_count(v))
                .unwrap_or(0),
            items: items_by_order.remove(&o.id).unwrap_or_default(),
            payments: vec![],
            billing_address: o.billing_address.clone(),
            shipping_address: o.shipping_address.clone(),
            notes: o.notes.clone(),
            fulfillments: vec![],
            created_at: o.created_at.to_rfc3339(),
        })
        .collect();

    let total_pages = if total == 0 {
        0
    } else {
        (total + per_page - 1) / per_page
    };
    Ok(Json(serde_json::json!({
        "orders": order_responses,
        "meta": {
            "total": total,
            "page": page,
            "per_page": per_page,
            "total_pages": total_pages,
        }
    })))
}

/// Get order by ID
pub async fn get_order(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    audit: AuditContext,
    Path(id): Path<Uuid>,
) -> Result<Json<OrderResponse>, (StatusCode, Json<serde_json::Value>)> {
    let order = match sqlx::query_as::<_, rcommerce_core::models::Order>(sqlx::AssertSqlSafe(
        format!("SELECT {} FROM orders WHERE id = $1", ORDER_COLUMNS),
    ))
    .bind(id)
    .fetch_optional(state.db.pool())
    .await
    {
        Ok(Some(o)) => o,
        Ok(None) => {
            return Err((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": format!("Order {} not found", id)})),
            ));
        }
        Err(e) => {
            tracing::error!("Database error: {}", e);
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "Database error"})),
            ));
        }
    };

    // Customers can only access their own orders unless admin
    if order.customer_id != Some(auth.customer_id) && !auth.is_admin() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "Access denied"})),
        ));
    }

    // Get order items
    let items = match sqlx::query_as::<_, rcommerce_core::models::OrderItem>(
        "SELECT * FROM order_items WHERE order_id = $1",
    )
    .bind(id)
    .fetch_all(state.db.pool())
    .await
    {
        Ok(items) => items,
        Err(e) => {
            tracing::error!("Database error: {}", e);
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "Database error"})),
            ));
        }
    };

    let item_responses: Vec<OrderItemResponse> = items
        .into_iter()
        .map(|i| OrderItemResponse {
            id: i.id,
            product_id: i.product_id,
            variant_id: i.variant_id,
            name: i.title.clone(),
            sku: i.sku,
            quantity: i.quantity,
            price: i.price,
            total: i.total,
            is_bundle_component: i.is_bundle_component == Some(true),
        })
        .collect();

    // Get payment records for the order
    let payment_rows = match sqlx::query_as::<_, PaymentRow>(
        r#"
        SELECT id, amount, currency::text AS currency_text, status::text AS status_text,
               gateway, card_brand, card_last_four, processed_at
        FROM payments
        WHERE order_id = $1
        ORDER BY created_at DESC
        "#,
    )
    .bind(id)
    .fetch_all(state.db.pool())
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("Failed to load payments for order {}: {}", id, e);
            vec![]
        }
    };

    let mut payment_responses: Vec<OrderPaymentResponse> = payment_rows
        .into_iter()
        .map(|p| OrderPaymentResponse {
            id: p.id,
            amount: p.amount,
            currency: p.currency_text,
            status: p.status_text,
            gateway: p.gateway,
            card_brand: p.card_brand,
            card_last_four: p.card_last_four,
            processed_at: p.processed_at.map(|t| t.to_rfc3339()),
            refunds: vec![],
        })
        .collect();
    attach_refunds(&state, order.id, &mut payment_responses).await;
    let fulfillments = load_fulfillments(&state, order.id).await.map_err(|e| {
        tracing::error!("Failed to load fulfillments for order {}: {}", order.id, e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "Database error"})),
        )
    })?;

    // Admin detail views are audited; a failed insert is logged and the order
    // is still served (see admin_audit::record_best_effort).
    if auth.is_admin() {
        let event = audit
            .admin_event(&auth, AuditAction::OrderViewed)
            .entity("order", order.id);
        record_best_effort(state.db.pool(), &event).await;
    }

    Ok(Json(OrderResponse {
        id: order.id,
        order_number: order.order_number,
        customer_id: order.customer_id,
        customer_email: order.customer_email,
        status: order.status.as_label().to_string(),
        payment_status: order.payment_status.as_label().to_string(),
        fulfillment_status: order.fulfillment_status.as_label().to_string(),
        currency: order.currency.to_string(),
        subtotal: order.subtotal,
        tax_total: order.tax_total,
        shipping_total: order.shipping_total,
        discount_total: order.discount_total,
        coupon_code: order.coupon_code.clone(),
        total: order.total,
        item_count: visible_item_count(&item_responses),
        items: item_responses,
        payments: payment_responses,
        billing_address: order.billing_address.clone(),
        shipping_address: order.shipping_address.clone(),
        notes: order.notes.clone(),
        fulfillments,
        created_at: order.created_at.to_rfc3339(),
    }))
}

/// GET /orders/:id/invoice - Generate PDF invoice for an order
async fn get_invoice(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> Result<axum::response::Response, (StatusCode, Json<serde_json::Value>)> {
    let order = sqlx::query_as::<_, rcommerce_core::models::Order>(
        "SELECT id, order_number, customer_id, customer_email, currency::text AS currency_text, order_type, subtotal, tax_total, shipping_total, discount_total, total, status, payment_status, fulfillment_status, billing_address_id, shipping_address_id, payment_method, shipping_method, notes, tags, draft, subscription_id, billing_cycle, coupon_code, coupon_id, ip_address, user_agent, metadata, shipping_address, billing_address, created_at, updated_at, completed_at, cancelled_at FROM orders WHERE id = $1"
    )
    .bind(id)
    .fetch_optional(state.db.pool())
    .await
    .map_err(|e| {
        tracing::error!("Database error: {}", e);
        (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": "Database error"})))
    })?
    .ok_or_else(|| (StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "Order not found"}))))?;

    // Check access
    if order.customer_id != Some(auth.customer_id) && !auth.is_admin() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "Access denied"})),
        ));
    }

    // Get order items
    let items = sqlx::query_as::<_, rcommerce_core::order::OrderItem>(
        "SELECT * FROM order_items WHERE order_id = $1",
    )
    .bind(id)
    .fetch_all(state.db.pool())
    .await
    .map_err(|e| {
        tracing::error!("Database error: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "Database error"})),
        )
    })?;

    // Build invoice data
    let data = super::invoice::invoice_data_from_order(&order, &items, &state.branding);

    match super::invoice::generate_invoice_html(&data) {
        Ok(html) => {
            let headers: [(axum::http::HeaderName, axum::http::HeaderValue); 1] = [(
                axum::http::header::CONTENT_TYPE,
                "text/html; charset=utf-8".parse().unwrap(),
            )];
            Ok((headers, html).into_response())
        }
        Err(e) => {
            tracing::error!("Failed to generate invoice: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "Failed to generate invoice"})),
            ))
        }
    }
}

/// Cancel order request
#[derive(Debug, Deserialize)]
pub struct CancelOrderRequest {
    pub reason: Option<String>,
}

/// POST /orders/:id/cancel - Cancel a pending/confirmed order
///
/// Releases inventory reservations and voids/refunds any payment via the
/// order service. Admin can cancel any order; customers can cancel their own.
///
/// Cancelling a PAID order refunds it, so through a browser admin session it
/// needs a fresh re-confirmation, used up by this call (403
/// `reconfirm_required` otherwise; see `admin_session::require_reconfirm`).
/// Bearer-token callers are unchanged.
pub async fn cancel_order(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    admin_session: Option<Extension<AdminSessionAuth>>,
    audit: AuditContext,
    Path(id): Path<Uuid>,
    Json(request): Json<CancelOrderRequest>,
) -> Result<Json<OrderResponse>, GuardedError> {
    // Access check: admin or the order's owner
    let customer_id: Option<Uuid> =
        sqlx::query_scalar("SELECT customer_id FROM orders WHERE id = $1")
            .bind(id)
            .fetch_optional(state.db.pool())
            .await?
            .ok_or_else(|| Error::not_found("Order not found"))?;

    if customer_id != Some(auth.customer_id) && !auth.is_admin() {
        return Err(Error::forbidden("Access denied").into());
    }

    // Only the admin's own words go to the audit log, not the default text.
    let typed_reason = request.reason.clone();
    let reason = request
        .reason
        .unwrap_or_else(|| "Canceled via API".to_string());

    let order_before = fetch_order(&state, id).await?;
    let payment_captured = matches!(
        order_before.payment_status,
        rcommerce_core::models::PaymentStatus::Paid
    );
    // The cancellation refunds a paid order: money moves.
    if payment_captured {
        require_reconfirm(&state, admin_session.as_deref()).await?;
    }

    let outcome = state
        .order_service
        .cancel_order_with_outcome(id, reason)
        .await?;

    let order = fetch_order(&state, id).await?;
    if !order.customer_email.is_empty() {
        let notification =
            super::email_helpers::build_order_cancelled_notification(&order, payment_captured);
        super::email_helpers::spawn_send(&state, notification, "order-cancelled email");
    }
    // Only reached when the cancellation succeeded. It is already committed
    // (several pool writes and possibly a gateway refund; no transaction to
    // join), so a failed audit insert is logged with the full event and the
    // request still succeeds (see admin_audit::record_best_effort). Customers
    // cancelling their own orders are not admin activity and are not logged.
    if auth.is_admin() {
        let mut before = order_status_snapshot(&order_before);
        let mut after = order_status_snapshot(&order);
        // Paid orders are refunded by the cancellation itself: say money moved.
        if let Some(refund) = &outcome.refund {
            before["refund"] = serde_json::Value::Null;
            after["refund"] = refund_snapshot(refund);
        }
        let event = audit
            .admin_event(&auth, AuditAction::OrderCancelled)
            .entity("order", id)
            .changes(&before, &after)
            .reason(typed_reason.as_deref());
        record_best_effort(state.db.pool(), &event).await;
    }
    Ok(Json(build_order_response(&state, order).await?))
}

/// Refund order request
#[derive(Debug, Deserialize)]
pub struct RefundOrderRequest {
    /// Optional partial refund amount; full refund when omitted
    pub amount: Option<String>,
    pub reason: Option<String>,
}

/// POST /orders/:id/refund - Refund a paid order through the payment gateway (admin only)
///
/// Refunds via the gateway using the recorded payment transaction id, restocks
/// the ordered items, and sets the order status to 'refunded'.
///
/// Through a browser admin session it needs a fresh re-confirmation, used up
/// by this call (403 `reconfirm_required` otherwise). Bearer-token callers
/// are unchanged.
pub async fn refund_order(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    admin_session: Option<Extension<AdminSessionAuth>>,
    audit: AuditContext,
    Path(id): Path<Uuid>,
    Json(request): Json<RefundOrderRequest>,
) -> Result<Json<OrderResponse>, GuardedError> {
    if !auth.is_admin() {
        return Err(Error::forbidden("Admin access required").into());
    }

    let amount = match request.amount {
        Some(amt_str) => Some(
            amt_str
                .parse::<Decimal>()
                .map_err(|_| Error::validation("Invalid amount format"))?,
        ),
        None => None,
    };
    if amount.is_some_and(|amount| amount <= Decimal::ZERO) {
        return Err(Error::validation("Refund amount must be positive").into());
    }

    let typed_reason = request.reason.clone();
    let reason = request
        .reason
        .unwrap_or_else(|| "Refunded via API".to_string());

    let order_before = fetch_order(&state, id).await?;
    require_reconfirm(&state, admin_session.as_deref()).await?;

    let outcome = state
        .order_service
        .refund_order_with_outcome(id, amount, reason)
        .await?;

    let order = fetch_order(&state, id).await?;
    // An already-refunded order is answered as before (200 with the order),
    // but nothing was refunded: no e-mail and no audit row.
    if let rcommerce_core::order::RefundOutcome::Refunded { refund, .. } = &outcome {
        if !order.customer_email.is_empty() {
            super::email_helpers::send_order_refunded_email(&state, id, refund.amount).await;
        }
        // Already committed (gateway call plus several pool writes, no
        // transaction to join): a failed audit insert is logged with the full
        // event and the request still succeeds.
        let mut before = order_status_snapshot(&order_before);
        before["refund"] = serde_json::Value::Null;
        let mut after = order_status_snapshot(&order);
        after["refund"] = refund_snapshot(refund);
        let event = audit
            .admin_event(&auth, AuditAction::OrderRefunded)
            .entity("order", id)
            .changes(&before, &after)
            .reason(typed_reason.as_deref());
        record_best_effort(state.db.pool(), &event).await;
    }
    Ok(Json(build_order_response(&state, order).await?))
}

#[derive(Debug, Deserialize)]
pub struct CreateFulfillmentRequest {
    pub carrier: String,
    pub tracking_number: String,
}

/// POST /orders/:id/fulfillments - Manually mark an entire order as shipped (admin only)
pub async fn create_fulfillment(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    audit: AuditContext,
    Path(id): Path<Uuid>,
    Json(request): Json<CreateFulfillmentRequest>,
) -> Result<(StatusCode, Json<OrderResponse>), Error> {
    if !auth.is_admin() {
        return Err(Error::forbidden("Admin access required"));
    }

    let carrier = canonical_carrier(&request.carrier)
        .ok_or_else(|| Error::validation("Unsupported shipping carrier"))?;
    let tracking_number = validate_tracking_number(&request.tracking_number)?;
    let tracking_url = carrier_tracking_url(carrier, &tracking_number);

    let audit_event = audit
        .admin_event(&auth, AuditAction::FulfillmentCreated)
        .entity("order", id);
    persist_manual_fulfillment(
        &state,
        id,
        carrier,
        &tracking_number,
        &tracking_url,
        audit_event,
    )
    .await?;
    super::email_helpers::send_order_shipped_email(
        &state,
        id,
        &tracking_number,
        Some(carrier),
        Some(&tracking_url),
    )
    .await;

    let order = fetch_order(&state, id).await?;
    Ok((
        StatusCode::CREATED,
        Json(build_order_response(&state, order).await?),
    ))
}

/// `audit_event` is recorded in the same transaction as the fulfillment, so a
/// committed shipment always has its audit row.
async fn persist_manual_fulfillment(
    state: &AppState,
    order_id: Uuid,
    carrier: &str,
    tracking_number: &str,
    tracking_url: &str,
    audit_event: AuditEvent,
) -> Result<(), Error> {
    let mut tx = state.db.pool().begin().await?;
    let order = sqlx::query_as::<_, rcommerce_core::models::Order>(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM orders WHERE id = $1 FOR UPDATE",
        ORDER_COLUMNS
    )))
    .bind(order_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::not_found("Order not found"))?;

    let order_eligible = matches!(
        order.status,
        rcommerce_core::models::OrderStatus::Confirmed
            | rcommerce_core::models::OrderStatus::Processing
    );
    let fulfillment_eligible = matches!(
        order.fulfillment_status,
        rcommerce_core::models::FulfillmentStatus::Pending
            | rcommerce_core::models::FulfillmentStatus::Processing
    );
    if !order_eligible || !fulfillment_eligible {
        return Err(Error::validation(
            "Order is not eligible for manual fulfillment",
        ));
    }

    let fulfillment_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO fulfillments (id, order_id, status, tracking_number, tracking_url, tracking_company, shipped_at) VALUES ($1, $2, 'shipped', $3, $4, $5, NOW())",
    )
    .bind(fulfillment_id)
    .bind(order_id)
    .bind(tracking_number)
    .bind(tracking_url)
    .bind(carrier)
    .execute(&mut *tx)
    .await?;

    let fulfilled_items = sqlx::query(
        "INSERT INTO fulfillment_items (id, fulfillment_id, order_item_id, quantity) SELECT gen_random_uuid(), $1, id, quantity FROM order_items WHERE order_id = $2",
    )
    .bind(fulfillment_id)
    .bind(order_id)
    .execute(&mut *tx)
    .await?;
    if fulfilled_items.rows_affected() == 0 {
        return Err(Error::validation("Order has no items to fulfill"));
    }

    let note = format!(
        "[{}] Shipped manually via {}. Tracking number: {}. Tracking URL: {}",
        chrono::Utc::now().to_rfc3339(),
        carrier,
        tracking_number,
        tracking_url
    );
    sqlx::query(
        "UPDATE orders SET fulfillment_status = 'shipped', notes = CASE WHEN notes IS NULL OR btrim(notes) = '' THEN $2 ELSE notes || E'\\n' || $2 END, updated_at = NOW() WHERE id = $1",
    )
    .bind(order_id)
    .bind(note)
    .execute(&mut *tx)
    .await?;

    // Shipping ends the committed reservations' claim on stock: reserved drops
    // (available unchanged) and the claims become 'fulfilled', in this same
    // transaction, so a later refund cannot restock goods that already shipped.
    let reservations = sqlx::query_as::<_, rcommerce_core::inventory::StockReservation>(
        "SELECT * FROM stock_reservations WHERE order_id = $1 AND status = 'committed' ORDER BY product_id, variant_id, location_id, id",
    )
    .bind(order_id)
    .fetch_all(&mut *tx)
    .await?;
    for reservation in reservations {
        state
            .inventory_service
            .fulfill_reservation_on(reservation.id, reservation.quantity, &mut tx)
            .await?;
    }

    let audit_event = audit_event.changes(
        &serde_json::json!({
            "fulfillment_status": order.fulfillment_status.as_label(),
            "fulfillment": null,
        }),
        &serde_json::json!({
            "fulfillment_status": "shipped",
            "fulfillment": {
                "id": fulfillment_id,
                "carrier": carrier,
                "tracking_number": tracking_number,
            },
        }),
    );
    admin_audit::record(&mut *tx, &audit_event).await?;

    tx.commit().await?;
    Ok(())
}

fn canonical_carrier(value: &str) -> Option<&'static str> {
    match value
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '-'], "_")
        .as_str()
    {
        "dhl" => Some("DHL"),
        "ups" => Some("UPS"),
        "fedex" => Some("FedEx"),
        "sf_express" => Some("SF Express"),
        _ => None,
    }
}

fn validate_tracking_number(value: &str) -> Result<String, Error> {
    let tracking_number = value.trim();
    if tracking_number.is_empty()
        || tracking_number.len() > 128
        || !tracking_number
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err(Error::validation(
            "Tracking number must contain only letters, numbers, and hyphens (maximum 128 characters)",
        ));
    }
    Ok(tracking_number.to_string())
}

fn carrier_tracking_url(carrier: &str, tracking_number: &str) -> String {
    let encoded: String =
        url::form_urlencoded::byte_serialize(tracking_number.as_bytes()).collect();
    match carrier {
        "DHL" => format!(
            "https://www.dhl.com/en/express/tracking.html?AWB={encoded}"
        ),
        "UPS" => format!("https://www.ups.com/track?tracknum={encoded}"),
        "FedEx" => format!("https://www.fedex.com/fedextrack/?trknbr={encoded}"),
        "SF Express" => format!(
            "https://www.sf-express.com/us/en/dynamic_function/waybill/#search/bill-number/{encoded}"
        ),
        _ => unreachable!("carrier was validated"),
    }
}

async fn load_fulfillments(
    state: &AppState,
    order_id: Uuid,
) -> Result<Vec<OrderFulfillmentResponse>, Error> {
    sqlx::query_as::<_, OrderFulfillmentResponse>(
        "SELECT id, status::text AS status, tracking_number, tracking_url, tracking_company, shipped_at, created_at FROM fulfillments WHERE order_id = $1 ORDER BY created_at DESC",
    )
    .bind(order_id)
    .fetch_all(state.db.pool())
    .await
    .map_err(Error::from)
}

/// Update order status request
#[derive(Debug, Deserialize)]
pub struct UpdateOrderStatusRequest {
    pub status: String,
    pub reason: Option<String>,
}

/// PUT /orders/:id/status - Admin order status transition (admin only)
///
/// The requested transition is validated against the allowed transitions in
/// `order::lifecycle::OrderStatus::can_transition_to`. Cancelled and refunded
/// are refused here (400): they need the cancel and refund actions, which
/// release stock and move money.
///
/// Pending → confirmed accepts an order without (or before) its payment
/// ("confirm without payment"): through a browser admin session it needs a
/// fresh re-confirmation, used up by this call (403 `reconfirm_required`
/// otherwise). Bearer-token callers are unchanged.
pub async fn update_order_status(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    admin_session: Option<Extension<AdminSessionAuth>>,
    audit: AuditContext,
    Path(id): Path<Uuid>,
    Json(request): Json<UpdateOrderStatusRequest>,
) -> Result<Json<OrderResponse>, GuardedError> {
    if !auth.is_admin() {
        return Err(Error::forbidden("Admin access required").into());
    }

    let new_status = parse_order_status(&request.status)
        .ok_or_else(|| Error::validation(format!("Invalid order status: {}", request.status)))?;

    // The consolidated schema has no 'shipped'/'delivered' order_status labels;
    // shipping progress is tracked via fulfillments
    if matches!(
        new_status,
        LifecycleOrderStatus::Shipped | LifecycleOrderStatus::Delivered
    ) {
        return Err(Error::validation(
            "Status not supported for orders; use the fulfillments API instead",
        )
        .into());
    }

    // Cancelling and refunding are more than a label: the cancel action
    // releases reserved stock and the refund action moves the money. A bare
    // status change would do neither, leaving stock held and the customer
    // unpaid while the order claims otherwise.
    if let Some(message) = status_change_refusal(new_status) {
        return Err(Error::validation(message).into());
    }

    let order = fetch_order(&state, id).await?;
    let current_status = map_models_status(order.status);

    if !current_status.can_transition_to(new_status) {
        return Err(Error::validation(format!(
            "Invalid status transition from {:?} to {:?}",
            current_status, new_status
        ))
        .into());
    }
    if current_status == LifecycleOrderStatus::Pending
        && new_status == LifecycleOrderStatus::Confirmed
    {
        require_reconfirm(&state, admin_session.as_deref()).await?;
    }

    state
        .order_service
        .update_order_status(id, new_status)
        .await?;

    let order_after = fetch_order(&state, id).await?;
    // Only reached when the update succeeded. The service commits it through
    // the pool (no transaction to join), so a failed audit insert is logged
    // with the full event and the request still succeeds.
    let event = audit
        .admin_event(&auth, AuditAction::OrderStatusChanged)
        .entity("order", id)
        .changes(
            &serde_json::json!({ "status": order.status.as_label() }),
            &serde_json::json!({ "status": order_after.status.as_label() }),
        )
        .reason(request.reason.as_deref());
    record_best_effort(state.db.pool(), &event).await;
    Ok(Json(build_order_response(&state, order_after).await?))
}

/// A gateway refund as recorded in the audit log: what moved, not how
fn refund_snapshot(refund: &rcommerce_core::payment::Refund) -> serde_json::Value {
    use rcommerce_core::payment::RefundStatus;
    serde_json::json!({
        "amount": refund.amount.to_string(),
        "currency": refund.currency.to_ascii_uppercase(),
        "status": match refund.status {
            RefundStatus::Pending => "pending",
            RefundStatus::Succeeded => "succeeded",
            RefundStatus::Failed => "failed",
            RefundStatus::Canceled => "canceled",
        },
        "gateway_refund_id": refund.id,
    })
}

/// Target statuses the status-change endpoint refuses, with the action to
/// use instead.
fn status_change_refusal(status: LifecycleOrderStatus) -> Option<&'static str> {
    match status {
        LifecycleOrderStatus::Canceled => Some(
            "Use POST /orders/{id}/cancel to cancel an order; a status change \
             would not release its stock",
        ),
        LifecycleOrderStatus::Refunded => Some(
            "Use POST /orders/{id}/refund to refund an order; a status change \
             would not return the money",
        ),
        _ => None,
    }
}

/// The order fields cancel and refund change, for the audit log's before/after
fn order_status_snapshot(order: &rcommerce_core::models::Order) -> serde_json::Value {
    serde_json::json!({
        "status": order.status.as_label(),
        "payment_status": order.payment_status.as_label(),
    })
}

/// Fetch an order by id (models::Order shape used by the response builders)
async fn fetch_order(state: &AppState, id: Uuid) -> Result<rcommerce_core::models::Order, Error> {
    sqlx::query_as::<_, rcommerce_core::models::Order>(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM orders WHERE id = $1",
        ORDER_COLUMNS
    )))
    .bind(id)
    .fetch_optional(state.db.pool())
    .await?
    .ok_or_else(|| Error::not_found("Order not found"))
}

/// Load refunds for an order and attach them to their parent payment responses.
async fn attach_refunds(state: &AppState, order_id: Uuid, payments: &mut [OrderPaymentResponse]) {
    let refund_rows = sqlx::query_as::<_, RefundRow>(
        r#"
        SELECT id, payment_id, amount, currency::text AS currency_text,
               status::text AS status_text, reason, gateway_refund_id,
               created_at, settled_at
        FROM refunds
        WHERE order_id = $1
        ORDER BY created_at DESC
        "#,
    )
    .bind(order_id)
    .fetch_all(state.db.pool())
    .await
    .unwrap_or_default();

    for payment in payments.iter_mut() {
        payment.refunds = refund_rows
            .iter()
            .filter(|r| r.payment_id == payment.id)
            .map(|r| OrderRefundResponse {
                id: r.id,
                amount: r.amount,
                currency: r.currency_text.clone(),
                status: r.status_text.clone(),
                reason: r.reason.clone(),
                gateway_refund_id: r.gateway_refund_id.clone(),
                created_at: r.created_at.to_rfc3339(),
                settled_at: r.settled_at.map(|t| t.to_rfc3339()),
            })
            .collect();
    }
}

/// Build an order response with items and payment records loaded
async fn build_order_response(
    state: &AppState,
    order: rcommerce_core::models::Order,
) -> Result<OrderResponse, Error> {
    let items = sqlx::query_as::<_, rcommerce_core::models::OrderItem>(
        "SELECT * FROM order_items WHERE order_id = $1",
    )
    .bind(order.id)
    .fetch_all(state.db.pool())
    .await?;

    let item_responses: Vec<OrderItemResponse> = items
        .into_iter()
        .map(|i| OrderItemResponse {
            id: i.id,
            product_id: i.product_id,
            variant_id: i.variant_id,
            name: i.title,
            sku: i.sku,
            quantity: i.quantity,
            price: i.price,
            total: i.total,
            is_bundle_component: i.is_bundle_component == Some(true),
        })
        .collect();

    let payment_rows = sqlx::query_as::<_, PaymentRow>(
        r#"
        SELECT id, amount, currency::text AS currency_text, status::text AS status_text,
               gateway, card_brand, card_last_four, processed_at
        FROM payments
        WHERE order_id = $1
        ORDER BY created_at DESC
        "#,
    )
    .bind(order.id)
    .fetch_all(state.db.pool())
    .await
    .unwrap_or_default();

    let mut payment_responses: Vec<OrderPaymentResponse> = payment_rows
        .into_iter()
        .map(|p| OrderPaymentResponse {
            id: p.id,
            amount: p.amount,
            currency: p.currency_text,
            status: p.status_text,
            gateway: p.gateway,
            card_brand: p.card_brand,
            card_last_four: p.card_last_four,
            processed_at: p.processed_at.map(|t| t.to_rfc3339()),
            refunds: vec![],
        })
        .collect();
    attach_refunds(state, order.id, &mut payment_responses).await;
    let fulfillments = load_fulfillments(state, order.id).await?;

    Ok(OrderResponse {
        id: order.id,
        order_number: order.order_number,
        customer_id: order.customer_id,
        customer_email: order.customer_email,
        status: order.status.as_label().to_string(),
        payment_status: order.payment_status.as_label().to_string(),
        fulfillment_status: order.fulfillment_status.as_label().to_string(),
        currency: order.currency.to_string(),
        subtotal: order.subtotal,
        tax_total: order.tax_total,
        shipping_total: order.shipping_total,
        discount_total: order.discount_total,
        coupon_code: order.coupon_code.clone(),
        total: order.total,
        item_count: visible_item_count(&item_responses),
        items: item_responses,
        payments: payment_responses,
        billing_address: order.billing_address.clone(),
        shipping_address: order.shipping_address.clone(),
        notes: order.notes.clone(),
        fulfillments,
        created_at: order.created_at.to_rfc3339(),
    })
}

/// Parse a status string into the lifecycle order status enum.
/// Accepts both 'cancelled' (database spelling) and 'canceled'.
fn parse_order_status(status: &str) -> Option<LifecycleOrderStatus> {
    match status.to_lowercase().as_str() {
        "pending" => Some(LifecycleOrderStatus::Pending),
        "confirmed" => Some(LifecycleOrderStatus::Confirmed),
        "processing" => Some(LifecycleOrderStatus::Processing),
        "on_hold" => Some(LifecycleOrderStatus::OnHold),
        "shipped" => Some(LifecycleOrderStatus::Shipped),
        "delivered" => Some(LifecycleOrderStatus::Delivered),
        "completed" => Some(LifecycleOrderStatus::Completed),
        "cancelled" | "canceled" => Some(LifecycleOrderStatus::Canceled),
        "refunded" => Some(LifecycleOrderStatus::Refunded),
        _ => None,
    }
}

/// Map the models order status (as read from the database) to the lifecycle enum
fn map_models_status(status: rcommerce_core::models::OrderStatus) -> LifecycleOrderStatus {
    match status {
        rcommerce_core::models::OrderStatus::Pending => LifecycleOrderStatus::Pending,
        rcommerce_core::models::OrderStatus::Confirmed => LifecycleOrderStatus::Confirmed,
        rcommerce_core::models::OrderStatus::Processing => LifecycleOrderStatus::Processing,
        rcommerce_core::models::OrderStatus::OnHold => LifecycleOrderStatus::OnHold,
        rcommerce_core::models::OrderStatus::Shipped => LifecycleOrderStatus::Shipped,
        rcommerce_core::models::OrderStatus::Delivered => LifecycleOrderStatus::Delivered,
        rcommerce_core::models::OrderStatus::Completed => LifecycleOrderStatus::Completed,
        rcommerce_core::models::OrderStatus::Cancelled => LifecycleOrderStatus::Canceled,
        rcommerce_core::models::OrderStatus::Refunded => LifecycleOrderStatus::Refunded,
    }
}

/// Router for order routes
pub fn router() -> Router<AppState> {
    axum::Router::new()
        // Orders are created through the `/checkout/*` flow; this route is read-only.
        .route("/orders", get(list_orders))
        .route("/orders/{id}", get(get_order))
        .route("/orders/{id}/invoice", get(get_invoice))
        .route("/orders/{id}/cancel", post(cancel_order))
        .route("/orders/{id}/refund", post(refund_order))
        .route("/orders/{id}/fulfillments", post(create_fulfillment))
        .route("/orders/{id}/status", put(update_order_status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_change_refuses_cancelled_and_refunded_only() {
        for label in ["cancelled", "canceled", "refunded", "Refunded"] {
            let status = parse_order_status(label).unwrap();
            assert!(status_change_refusal(status).is_some(), "{label}");
        }
        for label in ["pending", "confirmed", "processing", "on_hold", "completed"] {
            let status = parse_order_status(label).unwrap();
            assert!(status_change_refusal(status).is_none(), "{label}");
        }
    }

    #[test]
    fn manual_carriers_generate_official_tracking_links() {
        for (input, carrier, prefix) in [
            (
                "dhl",
                "DHL",
                "https://www.dhl.com/en/express/tracking.html?AWB=",
            ),
            ("UPS", "UPS", "https://www.ups.com/track?tracknum="),
            (
                "fedex",
                "FedEx",
                "https://www.fedex.com/fedextrack/?trknbr=",
            ),
            (
                "sf express",
                "SF Express",
                "https://www.sf-express.com/us/en/dynamic_function/waybill/#search/bill-number/",
            ),
        ] {
            let canonical = canonical_carrier(input).unwrap();
            assert_eq!(canonical, carrier);
            assert_eq!(
                carrier_tracking_url(canonical, "1Z-999"),
                format!("{prefix}1Z-999")
            );
        }
        assert_eq!(canonical_carrier("sf-express"), Some("SF Express"));
        assert_eq!(canonical_carrier("other"), None);
    }

    #[test]
    fn manual_tracking_numbers_are_trimmed_and_bounded() {
        assert_eq!(
            validate_tracking_number("  1Z999AA99999999999  ").unwrap(),
            "1Z999AA99999999999"
        );
        for invalid in ["", "  ", "TRACK/123", "TRACK 123", "轨道123"] {
            assert!(validate_tracking_number(invalid).is_err(), "{invalid}");
        }
        assert!(validate_tracking_number(&"A".repeat(129)).is_err());
    }
}
