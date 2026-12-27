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

//! Payment API Routes - Agnostic Payment System
//!
//! Payment status, admin refunds and provider webhooks, independent of the
//! gateway. Payments themselves are created by the `/checkout/*` flow; there
//! is no endpoint that accepts raw card data or initiates a payment directly.

use axum::{
    extract::{Path, State},
    routing::{get, post},
    Extension, Json, Router,
};
use rcommerce_core::repository::postgres::customer_repository::ADDRESS_COLUMNS;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;

use crate::admin_session::{require_reconfirm, AdminSessionAuth, GuardedError};
use crate::{admin_audit::AuditContext, middleware::JwtAuth, state::AppState};
use rcommerce_core::payment::agnostic::*;
use rcommerce_core::services::admin_audit::{self, AuditAction, AuditEvent};
use rcommerce_core::Error;

/// The order a payment belongs to, as the authority for ownership, amount
/// and currency.
#[derive(Debug, sqlx::FromRow)]
struct OrderAuthority {
    id: Uuid,
    customer_id: Option<Uuid>,
    total: Decimal,
    currency: String,
}

async fn authoritative_order(
    db: &rcommerce_core::repository::Database,
    order_id: Uuid,
    auth: &JwtAuth,
) -> Result<OrderAuthority, Error> {
    let order = sqlx::query_as::<_, OrderAuthority>(
        "SELECT id, customer_id, total, currency::text AS currency FROM orders WHERE id = $1",
    )
    .bind(order_id)
    .fetch_optional(db.pool())
    .await?
    .ok_or_else(|| Error::not_found("Order not found"))?;

    if !auth.is_admin() && order.customer_id != Some(auth.customer_id) {
        return Err(Error::not_found("Order not found"));
    }
    Ok(order)
}

/// Payment status response
#[derive(Debug, Serialize)]
pub struct PaymentStatusResponse {
    pub payment_id: String,
    pub status: PaymentStatus,
    pub amount: String,
    pub currency: String,
    pub gateway_id: String,
    pub transaction_id: Option<String>,
    pub created_at: String,
    pub updated_at: Option<String>,
}

/// A payment row as stored in the `payments` table
#[derive(Debug, sqlx::FromRow)]
struct PaymentRow {
    id: Uuid,
    order_id: Uuid,
    amount: rust_decimal::Decimal,
    currency: String,
    gateway: String,
    gateway_payment_id: Option<String>,
    status: String,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

async fn find_payment_by_gateway_id(
    db: &rcommerce_core::repository::Database,
    gateway_id: &str,
    gateway_payment_id: &str,
) -> Result<Option<PaymentRow>, Error> {
    let rows = sqlx::query_as::<_, PaymentRow>(
        r#"
        SELECT id, order_id, amount, currency::text AS currency, gateway,
               gateway_payment_id, status::text AS status, created_at, updated_at
        FROM payments
        WHERE gateway = $1 AND gateway_payment_id = $2
        ORDER BY created_at DESC
        LIMIT 2
        "#,
    )
    .bind(gateway_id)
    .bind(gateway_payment_id)
    .fetch_all(db.pool())
    .await?;
    if rows.len() > 1 {
        return Err(Error::payment_error(
            "Multiple local payments match the gateway payment identifier",
        ));
    }

    Ok(rows.into_iter().next())
}

async fn find_payment_for_api(
    db: &rcommerce_core::repository::Database,
    payment_reference: &str,
) -> Result<Option<PaymentRow>, Error> {
    if let Ok(id) = Uuid::parse_str(payment_reference) {
        return sqlx::query_as::<_, PaymentRow>(
            r#"
            SELECT id, order_id, amount, currency::text AS currency, gateway,
                   gateway_payment_id, status::text AS status, created_at, updated_at
            FROM payments WHERE id = $1
            "#,
        )
        .bind(id)
        .fetch_optional(db.pool())
        .await
        .map_err(Into::into);
    }
    if let Some((gateway_id, gateway_payment_id)) = payment_reference.split_once(':') {
        if !gateway_id.is_empty() && !gateway_payment_id.is_empty() {
            return find_payment_by_gateway_id(db, gateway_id, gateway_payment_id).await;
        }
    }

    let rows = sqlx::query_as::<_, PaymentRow>(
        r#"
        SELECT id, order_id, amount, currency::text AS currency, gateway,
               gateway_payment_id, status::text AS status, created_at, updated_at
        FROM payments
        WHERE gateway_payment_id = $1
        ORDER BY created_at DESC
        LIMIT 2
        "#,
    )
    .bind(payment_reference)
    .fetch_all(db.pool())
    .await?;
    if rows.len() > 1 {
        return Err(Error::payment_error(
            "Payment identifier is ambiguous; use <gateway>:<payment_id> or the local payment UUID",
        ));
    }
    Ok(rows.into_iter().next())
}

async fn authorized_payment(
    db: &rcommerce_core::repository::Database,
    payment_id: &str,
    auth: &JwtAuth,
) -> Result<(PaymentRow, OrderAuthority), Error> {
    let payment = find_payment_for_api(db, payment_id)
        .await?
        .ok_or_else(|| Error::not_found("Payment not found"))?;
    let order = authoritative_order(db, payment.order_id, auth).await?;
    Ok((payment, order))
}

struct DirectPaymentOutcome {
    payment_id: String,
    status: PaymentStatus,
    payment_method: Option<PaymentMethodInfo>,
    error_message: Option<String>,
}

impl DirectPaymentOutcome {
    fn from_status(payment_id: &str, status: PaymentStatus) -> Self {
        Self {
            payment_id: payment_id.to_string(),
            status,
            payment_method: None,
            error_message: None,
        }
    }
}

fn payment_status_for_db(status: &PaymentStatus) -> &'static str {
    match status {
        PaymentStatus::Pending | PaymentStatus::Processing | PaymentStatus::RequiresAction => {
            "pending"
        }
        PaymentStatus::Succeeded => "paid",
        PaymentStatus::Failed => "failed",
        PaymentStatus::Cancelled => "cancelled",
        PaymentStatus::Refunded => "refunded",
        PaymentStatus::PartiallyRefunded => "paid",
        PaymentStatus::Disputed => "pending",
    }
}

fn payment_method_for_db(method: Option<&PaymentMethodInfo>) -> Option<&'static str> {
    match method.map(|m| &m.method_type) {
        Some(PaymentMethodType::Card) => Some("credit_card"),
        Some(PaymentMethodType::BankTransfer) => Some("bank_transfer"),
        Some(PaymentMethodType::CashOnDelivery) => Some("cash_on_delivery"),
        Some(PaymentMethodType::GooglePay | PaymentMethodType::ApplePay) => Some("digital_wallet"),
        Some(PaymentMethodType::Crypto) => Some("cryptocurrency"),
        _ => None,
    }
}

const PAYMENT_ROW_RETURNING: &str = "id, order_id, amount, currency::text AS currency, gateway, gateway_payment_id, status::text AS status, created_at, updated_at";

async fn cancel_pending_order_for_payment(state: &AppState, order_id: Uuid) -> Result<(), Error> {
    let cancellable = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM orders WHERE id = $1 AND status = 'pending' \
         AND payment_status NOT IN ('paid', 'refunded')",
    )
    .bind(order_id)
    .fetch_optional(state.db.pool())
    .await?;
    if cancellable.is_some() {
        state
            .order_service
            .cancel_order(order_id, "Payment cancelled by payment gateway".to_string())
            .await?;
        sqlx::query(
            "UPDATE orders SET payment_status = 'cancelled', updated_at = NOW() \
             WHERE id = $1 AND status = 'cancelled' AND payment_status NOT IN ('paid', 'refunded')",
        )
        .bind(order_id)
        .execute(state.db.pool())
        .await?;
    }
    Ok(())
}

async fn persist_payment_outcome(
    state: &AppState,
    order: &OrderAuthority,
    gateway_id: &str,
    outcome: DirectPaymentOutcome,
) -> Result<PaymentRow, Error> {
    let status = payment_status_for_db(&outcome.status);
    let method = outcome.payment_method.as_ref();
    let method_type = payment_method_for_db(method);
    let last_four = method.and_then(|m| m.last_four.as_deref());
    let card_brand = method.and_then(|m| m.card_brand.as_deref());
    let existing = find_payment_by_gateway_id(&state.db, gateway_id, &outcome.payment_id).await?;
    let payment = match existing {
        Some(existing) => {
            if existing.order_id != order.id {
                return Err(Error::payment_error(
                    "Gateway payment identifier is already bound to another order",
                ));
            }
            let update_sql = format!(
                "UPDATE payments SET amount = $1, currency = UPPER($2)::currency, \
                 status = CASE \
                       WHEN payments.status = 'refunded' THEN payments.status \
                       WHEN payments.status = 'paid' AND $3 NOT IN ('paid', 'refunded') \
                       THEN payments.status ELSE $3::payment_status END, \
                 payment_method = COALESCE($4::payment_method_type, payment_method), \
                 card_last_four = COALESCE($5, card_last_four), card_brand = COALESCE($6, card_brand), \
                 error_message = $7, \
                 processed_at = CASE WHEN $3 = 'paid' THEN COALESCE(processed_at, NOW()) ELSE processed_at END, \
                 updated_at = NOW() \
                 WHERE id = $8 AND order_id = $9 RETURNING {PAYMENT_ROW_RETURNING}"
            );
            sqlx::query_as::<_, PaymentRow>(sqlx::AssertSqlSafe(update_sql.as_str()))
                .bind(order.total)
                .bind(&order.currency)
                .bind(status)
                .bind(method_type)
                .bind(last_four)
                .bind(card_brand)
                .bind(&outcome.error_message)
                .bind(existing.id)
                .bind(order.id)
                .fetch_one(state.db.pool())
                .await?
        }
        None => {
            let insert_sql = format!(
                "INSERT INTO payments (order_id, amount, currency, status, gateway, gateway_payment_id, \
                 payment_method, card_last_four, card_brand, error_message, processed_at, test) \
                 VALUES ($1, $2, UPPER($3)::currency, $4::payment_status, $5, $6, \
                 $7::payment_method_type, $8, $9, $10, \
                 CASE WHEN $4 = 'paid' THEN NOW() ELSE NULL END, \
                 (SELECT test FROM orders WHERE id = $1)) RETURNING {PAYMENT_ROW_RETURNING}"
            );
            sqlx::query_as::<_, PaymentRow>(sqlx::AssertSqlSafe(insert_sql.as_str()))
                .bind(order.id)
                .bind(order.total)
                .bind(&order.currency)
                .bind(status)
                .bind(gateway_id)
                .bind(&outcome.payment_id)
                .bind(method_type)
                .bind(last_four)
                .bind(card_brand)
                .bind(&outcome.error_message)
                .fetch_one(state.db.pool())
                .await?
        }
    };

    if payment.status == "paid" {
        state
            .order_service
            .confirm_order_after_payment(order.id)
            .await?;
    } else if payment.status == "cancelled" {
        cancel_pending_order_for_payment(state, order.id).await?;
    } else {
        let order_payment_status = match payment.status.as_str() {
            "failed" => "failed",
            "refunded" => "refunded",
            "partially_refunded" => "partially_refunded",
            _ => "pending",
        };
        sqlx::query(
            "UPDATE orders SET payment_status = $1::payment_status, updated_at = NOW() \
             WHERE id = $2 AND status = 'pending' AND payment_status <> 'paid'",
        )
        .bind(order_payment_status)
        .bind(order.id)
        .execute(state.db.pool())
        .await?;
    }

    Ok(payment)
}

/// Get payment status
pub async fn get_payment_status(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(payment_id): Path<String>,
) -> Result<Json<PaymentStatusResponse>, Error> {
    let (payment, order) = authorized_payment(&state.db, &payment_id, &auth).await?;
    let gateway_payment_id = payment
        .gateway_payment_id
        .clone()
        .ok_or_else(|| Error::not_found("Payment not found"))?;
    let gateway = state
        .payment_service
        .get_gateway(Some(&payment.gateway))
        .ok_or_else(|| Error::payment_error("Stored payment gateway is not configured"))?;
    let status = gateway.get_payment_status(&gateway_payment_id).await?;
    let payment = persist_payment_outcome(
        &state,
        &order,
        &payment.gateway,
        DirectPaymentOutcome::from_status(&gateway_payment_id, status.clone()),
    )
    .await?;

    Ok(Json(PaymentStatusResponse {
        payment_id: gateway_payment_id,
        status,
        amount: payment.amount.to_string(),
        currency: payment.currency,
        gateway_id: payment.gateway,
        transaction_id: payment.gateway_payment_id,
        created_at: payment.created_at.to_rfc3339(),
        updated_at: payment.updated_at.map(|t| t.to_rfc3339()),
    }))
}

/// Refund a payment
#[derive(Debug, Deserialize)]
pub struct RefundRequest {
    pub amount: Option<String>,
    pub reason: String,
}

/// POST /payments/:id/refund (admin only). Through a browser admin session
/// it needs a fresh re-confirmation, used up by this call (403
/// `reconfirm_required` otherwise; see `admin_session::require_reconfirm`).
/// Bearer-token and API-key callers are unchanged.
pub async fn refund_payment(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    admin_session: Option<Extension<AdminSessionAuth>>,
    audit: AuditContext,
    Path(payment_id): Path<String>,
    Json(request): Json<RefundRequest>,
) -> Result<Json<RefundResponse>, GuardedError> {
    if !auth.is_admin() {
        return Err(Error::forbidden("Admin access required for refunds").into());
    }
    let payment = find_payment_for_api(&state.db, &payment_id)
        .await?
        .ok_or_else(|| Error::not_found("Payment not found"))?;
    let gateway_payment_id = payment
        .gateway_payment_id
        .clone()
        .ok_or_else(|| Error::not_found("Payment not found"))?;
    let amount = request
        .amount
        .as_deref()
        .map(|amount| {
            amount
                .parse::<Decimal>()
                .map_err(|_| Error::validation("Invalid amount format"))
        })
        .transpose()?;
    if amount.is_some_and(|amount| amount <= Decimal::ZERO) {
        return Err(Error::validation("Refund amount must be positive").into());
    }
    require_reconfirm(&state, admin_session.as_deref()).await?;
    // The remainder check, the gateway call and the refund record run
    // inside ONE transaction that holds a FOR UPDATE lock on the payment
    // row: two concurrent refunds cannot both pass the check and both
    // reach the gateway (up to twice the payment before this). Never ask
    // the gateway for more than is left: a lenient gateway would let real
    // money out. An unbounded ("full") refund means everything left,
    // mirroring the order-refund path.
    let mut tx = state.db.pool().begin().await?;
    let locked = lock_payment_for_update(&mut tx, payment.id)
        .await?
        .ok_or_else(|| Error::not_found("Payment not found"))?;
    if locked.order_id != payment.order_id || locked.gateway != payment.gateway {
        return Err(Error::payment_error("Payment binding changed during refund").into());
    }
    let remaining =
        rcommerce_core::payment::refundable_remainder_for_payment(&mut *tx, payment.id).await?;
    let amount = match (remaining, amount) {
        (Some(remaining), Some(a)) if a > remaining => {
            return Err(Error::validation("Refund amount exceeds the refundable remainder").into());
        }
        (Some(_), Some(a)) => a,
        (Some(remaining), None) if remaining <= Decimal::ZERO => {
            return Err(Error::validation("Nothing left to refund").into());
        }
        (Some(remaining), None) => remaining,
        (None, _) => {
            return Err(Error::validation("Payment is not in a refundable state").into());
        }
    };
    let gateway = state
        .payment_service
        .get_gateway(Some(&payment.gateway))
        .ok_or_else(|| Error::payment_error("Stored payment gateway is not configured"))?;
    let response = gateway
        .refund_payment(&gateway_payment_id, Some(amount), &request.reason)
        .await?;
    if response.payment_id != gateway_payment_id {
        return Err(
            Error::payment_error("Gateway returned a refund for a different payment").into(),
        );
    }
    if !response.currency.eq_ignore_ascii_case(&payment.currency) {
        return Err(
            Error::payment_error("Gateway returned a refund in a different currency").into(),
        );
    }
    if response.amount < Decimal::ZERO {
        return Err(Error::payment_error("Gateway returned a negative refund amount").into());
    }

    let settled_at = (response.status == RefundStatus::Succeeded).then_some(response.created_at);
    let audit_event = audit
        .admin_event(&auth, AuditAction::PaymentRefunded)
        .entity("payment", payment.id)
        .reason(Some(&request.reason));
    let fully_refunded = reconcile_refund_locked(
        &mut tx,
        &locked,
        response.amount,
        &response.currency,
        Some(&response.reason),
        refund_status_for_db(&response.status),
        &response.refund_id,
        settled_at,
        Some(audit_event),
    )
    .await?;
    tx.commit().await?;
    if fully_refunded {
        state
            .order_service
            .reconcile_order_refund(locked.order_id)
            .await?;
    }

    info!(
        "Refund processed for payment {}: refund_id={}, status={:?}",
        gateway_payment_id, response.refund_id, response.status
    );
    Ok(Json(response))
}

/// Map a gateway refund status to the `payment_status` enum used by the
/// refunds table ('pending' covers in-flight async refunds; the webhook
/// transitions the row to 'refunded' once the gateway settles).
fn refund_status_for_db(status: &rcommerce_core::payment::agnostic::RefundStatus) -> &'static str {
    use rcommerce_core::payment::agnostic::RefundStatus;
    match status {
        RefundStatus::Succeeded => "refunded",
        RefundStatus::Failed => "failed",
        RefundStatus::Pending | RefundStatus::Processing => "pending",
    }
}

async fn record_refund_row(
    connection: &mut sqlx::PgConnection,
    payment: &PaymentRow,
    amount: Decimal,
    currency: &str,
    reason: Option<&str>,
    status: &str,
    gateway_refund_id: &str,
    settled_at: Option<chrono::DateTime<chrono::Utc>>,
) -> rcommerce_core::Result<()> {
    let updated = sqlx::query(
        "UPDATE refunds SET amount = $4, currency = UPPER($5)::currency, \
         reason = COALESCE($6, reason), \
         status = CASE WHEN refunds.status = 'refunded' THEN refunds.status ELSE $7::payment_status END, \
         settled_at = CASE WHEN $7 = 'refunded' THEN COALESCE(refunds.settled_at, $9, NOW()) \
                           ELSE refunds.settled_at END, \
         updated_at = NOW() \
         WHERE payment_id = $2 AND gateway_refund_id = $8",
    )
    .bind(Uuid::new_v4())
    .bind(payment.id)
    .bind(payment.order_id)
    .bind(amount)
    .bind(currency)
    .bind(reason)
    .bind(status)
    .bind(gateway_refund_id)
    .bind(settled_at)
    .execute(&mut *connection)
    .await?;
    if updated.rows_affected() > 0 {
        return Ok(());
    }

    sqlx::query(
        r#"
        INSERT INTO refunds (id, payment_id, order_id, amount, currency, reason, status,
                             gateway_refund_id, settled_at, created_at, updated_at)
        SELECT $1, $2, $3, $4, UPPER($5)::currency, $6, $7::payment_status, $8,
               CASE WHEN $7 = 'refunded' THEN COALESCE($9, NOW()) ELSE NULL END, NOW(), NOW()
        WHERE NOT EXISTS (
            SELECT 1 FROM refunds WHERE payment_id = $2 AND gateway_refund_id = $8
        )
        "#,
    )
    .bind(Uuid::new_v4())
    .bind(payment.id)
    .bind(payment.order_id)
    .bind(amount)
    .bind(currency)
    .bind(reason)
    .bind(status)
    .bind(gateway_refund_id)
    .bind(settled_at)
    .execute(&mut *connection)
    .await?;
    Ok(())
}

/// `audit_event` (admin refunds only; webhooks pass None) is recorded in the
/// same transaction as the refund row and payment status, so a committed
/// refund always has its audit row.
#[allow(clippy::too_many_arguments)]
async fn reconcile_refund(
    state: &AppState,
    payment: &PaymentRow,
    amount: Decimal,
    currency: &str,
    reason: Option<&str>,
    status: &str,
    gateway_refund_id: &str,
    settled_at: Option<chrono::DateTime<chrono::Utc>>,
    audit_event: Option<AuditEvent>,
) -> Result<(), Error> {
    if amount < Decimal::ZERO {
        return Err(Error::payment_error("Refund amount cannot be negative"));
    }
    let mut transaction = state.db.pool().begin().await?;
    let locked = lock_payment_for_update(&mut transaction, payment.id)
        .await?
        .ok_or_else(|| Error::not_found("Payment not found"))?;
    if locked.order_id != payment.order_id || locked.gateway != payment.gateway {
        return Err(Error::payment_error(
            "Payment binding changed during refund",
        ));
    }
    if !matches!(locked.status.as_str(), "paid" | "refunded") {
        return Err(Error::validation("Payment is not in a refundable state"));
    }
    let fully_refunded = reconcile_refund_locked(
        &mut transaction,
        &locked,
        amount,
        currency,
        reason,
        status,
        gateway_refund_id,
        settled_at,
        audit_event,
    )
    .await?;
    transaction.commit().await?;
    if fully_refunded {
        state
            .order_service
            .reconcile_order_refund(locked.order_id)
            .await?;
    }
    Ok(())
}

/// SELECT the payment row FOR UPDATE inside `transaction` (blocks
/// concurrent refunders of the same payment until the transaction ends).
async fn lock_payment_for_update(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    payment_id: Uuid,
) -> Result<Option<PaymentRow>, Error> {
    let payment_sql =
        format!("SELECT {PAYMENT_ROW_RETURNING} FROM payments WHERE id = $1 FOR UPDATE");
    Ok(
        sqlx::query_as::<_, PaymentRow>(sqlx::AssertSqlSafe(payment_sql.as_str()))
            .bind(payment_id)
            .fetch_optional(&mut **transaction)
            .await?,
    )
}

/// The body of [`reconcile_refund`] for a caller that already holds the
/// payment's FOR UPDATE lock inside its own transaction (the refund route
/// runs its remainder check, the gateway call and this recording in one
/// transaction so concurrent refunds cannot both pass the check). Returns
/// whether the payment is now fully refunded.
#[allow(clippy::too_many_arguments)]
async fn reconcile_refund_locked(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    locked: &PaymentRow,
    amount: Decimal,
    currency: &str,
    reason: Option<&str>,
    status: &str,
    gateway_refund_id: &str,
    settled_at: Option<chrono::DateTime<chrono::Utc>>,
    audit_event: Option<AuditEvent>,
) -> Result<bool, Error> {
    if !currency.eq_ignore_ascii_case(&locked.currency) {
        return Err(Error::payment_error(
            "Refund currency does not match the payment currency",
        ));
    }

    record_refund_row(
        transaction,
        locked,
        amount,
        currency,
        reason,
        status,
        gateway_refund_id,
        settled_at,
    )
    .await?;
    let settled: Decimal = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount), 0) FROM refunds \
         WHERE payment_id = $1 AND status = 'refunded'",
    )
    .bind(locked.id)
    .fetch_one(&mut **transaction)
    .await?;
    let fully_refunded = settled > Decimal::ZERO && settled >= locked.amount;
    sqlx::query(
        "UPDATE payments SET status = CASE WHEN $2 THEN 'refunded'::payment_status \
                                           ELSE 'paid'::payment_status END, \
         updated_at = NOW() WHERE id = $1",
    )
    .bind(locked.id)
    .bind(fully_refunded)
    .execute(&mut **transaction)
    .await?;
    if !fully_refunded && settled > Decimal::ZERO {
        sqlx::query(
            "UPDATE orders SET payment_status = 'paid', updated_at = NOW() \
             WHERE id = $1 AND status NOT IN ('refunded', 'cancelled') \
             AND payment_status = 'refunded'",
        )
        .bind(locked.order_id)
        .execute(&mut **transaction)
        .await?;
    }
    if let Some(event) = audit_event {
        let event = event.changes(
            &serde_json::json!({ "status": locked.status, "refund": null }),
            &serde_json::json!({
                "status": if fully_refunded { "refunded" } else { "paid" },
                "refund": {
                    "amount": amount.to_string(),
                    "currency": currency.to_ascii_uppercase(),
                    "status": status,
                    "gateway_refund_id": gateway_refund_id,
                },
            }),
        );
        admin_audit::record(&mut **transaction, &event).await?;
    }
    Ok(fully_refunded)
}

/// Extract amount/currency from a refund webhook payload when the gateway
/// includes them (Airwallex puts them on the refund object in `data`).
fn refund_amount_currency_from_payload(
    data: &serde_json::Value,
) -> Option<(rust_decimal::Decimal, String)> {
    let amount = data.get("amount")?;
    // Parse numbers via their shortest string form: serde_json renders the
    // round-trip representation ("112.61"), which parses exactly, whereas an
    // f64 → Decimal conversion retains binary float dust.
    let amount = match amount {
        serde_json::Value::Number(n) => n.to_string().parse::<rust_decimal::Decimal>().ok(),
        serde_json::Value::String(s) => s.parse::<rust_decimal::Decimal>().ok(),
        _ => None,
    }?;
    let currency = data
        .get("currency")
        .and_then(|c| c.as_str())
        .map(|c| c.to_string())?;
    Some((amount, currency))
}

/// Webhook response
#[derive(Debug, Serialize)]
pub struct WebhookResponse {
    pub success: bool,
    pub message: String,
    pub event_type: Option<String>,
}

/// Handle webhooks from payment providers
pub async fn handle_webhook(
    State(state): State<AppState>,
    Path(gateway_id): Path<String>,
    headers: axum::http::HeaderMap,
    body: String,
) -> Result<Json<WebhookResponse>, Error> {
    // Get the gateway
    let gateway = state
        .payment_service
        .get_gateway(Some(&gateway_id))
        .ok_or_else(|| Error::validation(format!("Gateway '{}' not found", gateway_id)))?;

    // Extract headers for signature verification
    let header_vec: Vec<(String, String)> = headers
        .iter()
        .filter_map(|(k, v)| {
            let key = k.to_string();
            let value = v.to_str().ok()?.to_string();
            Some((key, value))
        })
        .collect();

    // Process the webhook
    let event = gateway.handle_webhook(body.as_bytes(), &header_vec).await?;

    info!(
        "Webhook received from {}: event_type={:?}, payment_id={}",
        gateway_id, event.event_type, event.payment_id
    );

    // Handle different event types
    match webhook_action(&event.event_type) {
        WebhookAction::ConfirmPayment => {
            info!("Payment succeeded: {}", event.payment_id);
            handle_payment_succeeded(&state, &gateway_id, &event).await?;
        }
        WebhookAction::FailPayment => {
            warn!("Payment failed: {}", event.payment_id);
            handle_payment_failed(&state, &gateway_id, &event).await?;
        }
        WebhookAction::CancelPayment => {
            warn!("Payment cancelled: {}", event.payment_id);
            handle_payment_cancelled(&state, &gateway_id, &event).await?;
        }
        WebhookAction::MarkRefunded => {
            info!("Payment refunded: {}", event.payment_id);
            handle_payment_refunded(&state, &gateway_id, &event).await?;
        }
        WebhookAction::ConsentVerified => {
            // Stored-card consent verified at the gateway. Consent status is
            // verified synchronously at checkout, so this is informational.
            info!("Payment consent verified at gateway: {}", event.payment_id);
        }
        WebhookAction::Ignore => {
            info!("Unhandled webhook event: {:?}", event.event_type);
        }
    }

    Ok(Json(WebhookResponse {
        success: true,
        message: "Webhook processed successfully".to_string(),
        event_type: Some(format!("{:?}", event.event_type)),
    }))
}

/// What the webhook handler should do with a given event type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WebhookAction {
    /// Mark the payment paid and confirm the order
    ConfirmPayment,
    /// Mark the payment failed; the order stays pending so the customer can retry
    FailPayment,
    /// Mark the payment cancelled and cancel the order
    CancelPayment,
    /// Mark the payment refunded
    MarkRefunded,
    /// A stored-card consent was verified (log only)
    ConsentVerified,
    /// Log only
    Ignore,
}

fn webhook_action(event_type: &WebhookEventType) -> WebhookAction {
    match event_type {
        WebhookEventType::PaymentSucceeded => WebhookAction::ConfirmPayment,
        WebhookEventType::PaymentFailed => WebhookAction::FailPayment,
        WebhookEventType::PaymentCancelled => WebhookAction::CancelPayment,
        WebhookEventType::PaymentRefunded | WebhookEventType::PaymentPartiallyRefunded => {
            WebhookAction::MarkRefunded
        }
        WebhookEventType::SubscriptionPaymentSucceeded => WebhookAction::Ignore,
        WebhookEventType::SubscriptionPaymentFailed => WebhookAction::Ignore,
        WebhookEventType::SubscriptionCreated => WebhookAction::Ignore,
        WebhookEventType::SubscriptionCancelled => WebhookAction::Ignore,
        WebhookEventType::PaymentConsentVerified => WebhookAction::ConsentVerified,
        _ => WebhookAction::Ignore,
    }
}

/// Handle a successful payment webhook:
/// mark the payment paid, confirm the order (committing inventory), and send
/// the order-confirmation email.
async fn handle_payment_succeeded(
    state: &AppState,
    gateway_id: &str,
    event: &WebhookEvent,
) -> Result<(), Error> {
    let payment = find_payment_by_gateway_id(&state.db, gateway_id, &event.payment_id).await?;
    let Some(payment) = payment else {
        warn!(
            "payment_intent.succeeded for unknown payment {}; nothing to update",
            event.payment_id
        );
        return Ok(());
    };

    if payment.status == "refunded" {
        warn!(
            "Received succeeded webhook for refunded payment {}; ignoring",
            event.payment_id
        );
        return Ok(());
    }
    if payment.status == "paid" {
        // The payment row is updated before the order is confirmed, so a
        // previous attempt may have recorded the payment but failed to
        // confirm the order (Airwallex retries webhooks). Fall through and
        // confirm the order below if it is still pending instead of skipping.
        info!(
            "Payment {} already marked paid; checking whether order still needs confirmation",
            event.payment_id
        );
    } else {
        let updated = sqlx::query(
            "UPDATE payments SET status = 'paid', processed_at = NOW(), updated_at = NOW() \
             WHERE id = $1 AND status <> 'refunded'",
        )
        .bind(payment.id)
        .execute(state.db.pool())
        .await?;
        if updated.rows_affected() == 0 {
            warn!(
                "Succeeded webhook arrived after payment {} was refunded; ignoring",
                event.payment_id
            );
            return Ok(());
        }
    }

    // Confirm the order if it is still awaiting payment. Orders already
    // confirmed (e.g. by the checkout confirm endpoint racing the webhook)
    // are left alone; this keeps the handler idempotent.
    let order_status: Option<String> =
        sqlx::query_scalar("SELECT status::text FROM orders WHERE id = $1")
            .bind(payment.order_id)
            .fetch_optional(state.db.pool())
            .await?;

    match order_status.as_deref() {
        Some("pending") => {
            let (detail, transitioned) = state
                .order_service
                .confirm_order_after_payment_transition(payment.order_id)
                .await?;
            if !transitioned {
                return Ok(());
            }

            // A paid subscription-initial order starts the subscription.
            super::checkout::finalize_subscription_for_order(state, payment.order_id).await;

            // Notify the shop operator about the now-paid order
            super::email_helpers::send_admin_order_email(state, payment.order_id).await;

            // Fire-and-forget order confirmation email if SMTP configured
            if let Some(ref svc) = state.notification_service {
                let order_id = payment.order_id;
                let customer_email = detail.order.customer_email.clone();
                let order_service = state.order_service.clone();
                let customer_service = state.customer_service.clone();
                let db = state.db.clone();
                let branding = state.branding.clone();
                let svc = svc.clone();
                tokio::spawn(async move {
                    if let Err(e) = send_order_confirmation_email(
                        &svc,
                        &order_service,
                        &customer_service,
                        &db,
                        &branding,
                        order_id,
                        &customer_email,
                    )
                    .await
                    {
                        tracing::error!("Failed to send order confirmation email: {}", e);
                    }
                });
            }
        }
        Some(other) => {
            // A payment that completes after its order was cancelled is
            // money taken for goods the shop no longer owes: refund it
            // through the same locked path the refund routes use (the
            // remainder check runs under the payment's FOR UPDATE lock, so
            // this cannot race a manual refund into asking the gateway
            // twice). Without this the payment simply stayed paid and
            // nobody was told. The rows above keep their meaning: only the
            // cancelled case owes money back.
            if other == "cancelled" {
                // The order was cancelled while this payment was still in
                // flight, so its payment_status never reached paid — but
                // this webhook is the gateway's word that the money is
                // captured. Record that before refunding: the refund path
                // (rightly) refuses orders that were never paid.
                sqlx::query(
                    "UPDATE orders SET payment_status = 'paid', updated_at = NOW() \
                     WHERE id = $1 AND payment_status = 'pending'",
                )
                .bind(payment.order_id)
                .execute(state.db.pool())
                .await?;
                match state
                    .order_service
                    .refund_order_with_outcome(
                        payment.order_id,
                        None,
                        "order was cancelled before the payment completed".to_string(),
                    )
                    .await
                {
                    Ok(_) => info!(
                        "Order {} was cancelled; refunded payment {} that completed after cancellation",
                        payment.order_id, event.payment_id
                    ),
                    Err(e) => {
                        // The gateway has the money and the refund could not
                        // be issued: surface it loudly rather than swallow it.
                        tracing::error!(
                            "Order {} is cancelled but refunding late payment {} failed: {}",
                            payment.order_id, event.payment_id, e
                        );
                    }
                }
            } else {
                info!(
                    "Order {} is in status '{}'; not re-confirming after payment {}",
                    payment.order_id, other, event.payment_id
                );
            }
        }
        None => warn!(
            "Payment {} references missing order {}",
            event.payment_id, payment.order_id
        ),
    }

    Ok(())
}

/// Handle a failed payment webhook: mark the payment failed and put the
/// order's payment status back to failed while it stays pending.
async fn handle_payment_failed(
    state: &AppState,
    gateway_id: &str,
    event: &WebhookEvent,
) -> Result<(), Error> {
    let payment = find_payment_by_gateway_id(&state.db, gateway_id, &event.payment_id).await?;
    let Some(payment) = payment else {
        warn!(
            "payment_intent.failed for unknown payment {}; nothing to update",
            event.payment_id
        );
        return Ok(());
    };

    if matches!(payment.status.as_str(), "paid" | "refunded") {
        warn!(
            "Received failed webhook for terminal payment {}; ignoring",
            event.payment_id
        );
        return Ok(());
    }

    let updated = sqlx::query(
        "UPDATE payments SET status = 'failed', updated_at = NOW() \
         WHERE id = $1 AND status NOT IN ('paid', 'refunded')",
    )
    .bind(payment.id)
    .execute(state.db.pool())
    .await?;
    if updated.rows_affected() == 0 {
        warn!(
            "Failed webhook arrived after payment {} reached a terminal state; ignoring",
            event.payment_id
        );
        return Ok(());
    }

    // Only touch orders still awaiting payment; a failed webhook must never
    // roll back an order that was already confirmed.
    let update_result = sqlx::query(
        "UPDATE orders SET payment_status = 'failed', updated_at = NOW() WHERE id = $1 AND status = 'pending'",
    )
    .bind(payment.order_id)
    .execute(state.db.pool())
    .await?;

    // Notify the customer only when the order was actually moved to failed
    if update_result.rows_affected() > 0 {
        if let Some(order) =
            sqlx::query_as::<_, rcommerce_core::models::Order>("SELECT * FROM orders WHERE id = $1")
                .bind(payment.order_id)
                .fetch_optional(state.db.pool())
                .await?
        {
            if !order.customer_email.is_empty() {
                let customer_name = order
                    .customer_email
                    .split('@')
                    .next()
                    .unwrap_or("Customer")
                    .to_string();
                let amount = format!("{} {:.2}", payment.currency, payment.amount);
                match rcommerce_core::notification::EmailNotificationFactory::payment_failed(
                    &order.customer_email,
                    &customer_name,
                    &order.order_number,
                    &amount,
                    1,
                    3,
                    None,
                    &state.branding,
                ) {
                    Ok(notification) => {
                        super::email_helpers::spawn_send(
                            state,
                            notification,
                            "payment-failed email",
                        );
                    }
                    Err(e) => warn!(
                        "Failed to build payment-failed email for order {}: {}",
                        order.order_number, e
                    ),
                }
            }
        }
    }

    Ok(())
}

/// Handle a cancelled payment webhook: mark the payment cancelled and cancel
/// the order through the order service so inventory reservations are released.
async fn handle_payment_cancelled(
    state: &AppState,
    gateway_id: &str,
    event: &WebhookEvent,
) -> Result<(), Error> {
    let payment = find_payment_by_gateway_id(&state.db, gateway_id, &event.payment_id).await?;
    let Some(payment) = payment else {
        warn!(
            "payment_intent.cancelled for unknown payment {}; nothing to update",
            event.payment_id
        );
        return Ok(());
    };

    if matches!(payment.status.as_str(), "paid" | "refunded") {
        warn!(
            "Received cancelled webhook for terminal payment {}; ignoring",
            event.payment_id
        );
        return Ok(());
    }

    let updated = sqlx::query(
        "UPDATE payments SET status = 'cancelled', updated_at = NOW() \
         WHERE id = $1 AND status NOT IN ('paid', 'refunded')",
    )
    .bind(payment.id)
    .execute(state.db.pool())
    .await?;
    if updated.rows_affected() == 0 {
        warn!(
            "Cancelled webhook arrived after payment {} reached a terminal state; ignoring",
            event.payment_id
        );
        return Ok(());
    }

    cancel_pending_order_for_payment(state, payment.order_id).await?;

    Ok(())
}

async fn handle_payment_refunded(
    state: &AppState,
    gateway_id: &str,
    event: &WebhookEvent,
) -> Result<(), Error> {
    let payment = match event.transaction_id.as_deref() {
        Some(transaction_id) => {
            find_payment_by_gateway_id(&state.db, gateway_id, transaction_id).await?
        }
        None => None,
    };
    let payment = match payment {
        Some(payment) => Some(payment),
        None => find_payment_by_gateway_id(&state.db, gateway_id, &event.payment_id).await?,
    };

    let Some(payment) = payment else {
        warn!(
            "refund webhook for unknown payment {} (refund {}); nothing to update",
            event.transaction_id.as_deref().unwrap_or(""),
            event.payment_id
        );
        return Ok(());
    };

    let refund_id = event
        .data
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&event.payment_id);
    let existing = sqlx::query_as::<_, (Decimal, String)>(
        "SELECT amount, currency::text FROM refunds \
         WHERE payment_id = $1 AND gateway_refund_id = $2",
    )
    .bind(payment.id)
    .bind(refund_id)
    .fetch_optional(state.db.pool())
    .await?;
    let (amount, currency) = refund_amount_currency_from_payload(&event.data)
        .or(existing)
        .unwrap_or((payment.amount, payment.currency.clone()));
    reconcile_refund(
        state,
        &payment,
        amount,
        &currency,
        None,
        "refunded",
        refund_id,
        Some(event.timestamp),
        None,
    )
    .await?;
    Ok(())
}

/// Send the order-confirmation email, mirroring the checkout confirm flow
async fn send_order_confirmation_email(
    notification_service: &rcommerce_core::notification::NotificationService,
    order_service: &rcommerce_core::services::OrderService,
    customer_service: &rcommerce_core::services::CustomerService,
    db: &rcommerce_core::repository::Database,
    branding: &rcommerce_core::BrandingConfig,
    order_id: Uuid,
    customer_email: &str,
) -> rcommerce_core::Result<()> {
    use rcommerce_core::notification::{
        Address as EmailAddress, EmailNotificationFactory, OrderConfirmationParams, OrderItem,
    };

    let order_detail = match order_service.get_order(order_id).await? {
        Some(d) => d,
        None => return Ok(()),
    };

    let customer = match order_detail.order.customer_id {
        Some(id) => {
            let detail = customer_service.get_customer(id).await?;
            detail.map(|d| d.customer)
        }
        None => None,
    };

    // Load the full order row (JSON address snapshot, payment + shipping
    // method); also used for the invoice PDF attachment below.
    let invoice_order = fetch_invoice_order(db, order_id).await.ok();

    // Greeting name: first name from the customer record, then the order's
    // shipping address JSON (covers guest checkout), then a neutral fallback.
    let json_first_name = invoice_order
        .as_ref()
        .and_then(|(order, _)| {
            order
                .shipping_address
                .as_ref()
                .and_then(|v| v.get("first_name"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .filter(|s| !s.is_empty());
    let customer_name = customer
        .as_ref()
        .filter(|c| !c.first_name.is_empty())
        .map(|c| c.first_name.clone())
        .or(json_first_name)
        .unwrap_or_else(|| "there".to_string());

    // Convert order items to email template format
    let email_items: Vec<OrderItem> = order_detail
        .items
        .iter()
        .map(|item| OrderItem {
            name: item.name.clone(),
            variant_title: item.variant_name.clone(),
            sku: item.sku.clone().unwrap_or_default(),
            quantity: item.quantity,
            price: format!(
                "{:.2}",
                item.price * rust_decimal::Decimal::from(item.quantity)
            ),
            is_bundle_component: item.is_bundle_component == Some(true),
        })
        .collect();

    // Shipping/billing address: prefer the order's JSON snapshot (works for
    // guest orders where customer_id is NULL), fall back to the customer's
    // address book, then to a name-only placeholder.
    let json_shipping = invoice_order.as_ref().and_then(|(order, _)| {
        order
            .shipping_address
            .as_ref()
            .and_then(email_address_from_json)
            .or_else(|| {
                order
                    .billing_address
                    .as_ref()
                    .and_then(email_address_from_json)
            })
    });
    let json_billing = invoice_order.as_ref().and_then(|(order, _)| {
        order
            .billing_address
            .as_ref()
            .and_then(email_address_from_json)
            .or_else(|| {
                order
                    .shipping_address
                    .as_ref()
                    .and_then(email_address_from_json)
            })
    });

    let empty_addr = |name: &str| EmailAddress {
        name: name.to_string(),
        street: String::new(),
        city: String::new(),
        state: String::new(),
        zip: String::new(),
        country: String::new(),
    };

    let full_name = customer
        .as_ref()
        .map(|c| format!("{} {}", c.first_name, c.last_name))
        .filter(|n| !n.trim().is_empty());

    let shipping_addr = match json_shipping {
        Some(addr) => addr,
        None => {
            let from_book = if let (Some(addr_id), Some(cust_id)) = (
                order_detail.order.shipping_address_id,
                order_detail.order.customer_id,
            ) {
                sqlx::query_as::<_, rcommerce_core::common::Address>(sqlx::AssertSqlSafe(format!(
                    "SELECT {ADDRESS_COLUMNS} FROM addresses WHERE id = $1 AND customer_id = $2"
                )))
                .bind(addr_id)
                .bind(cust_id)
                .fetch_optional(db.pool())
                .await?
                .map(|a| EmailAddress {
                    name: format!("{} {}", a.first_name, a.last_name),
                    street: a.address1,
                    city: a.city,
                    state: a.state.unwrap_or_default(),
                    zip: a.zip,
                    country: a.country,
                })
            } else {
                None
            };
            from_book.unwrap_or_else(|| empty_addr(full_name.as_deref().unwrap_or("there")))
        }
    };
    let billing_addr = json_billing.unwrap_or_else(|| shipping_addr.clone());

    let shipping_method = invoice_order
        .as_ref()
        .and_then(|(order, _)| order.shipping_method.clone())
        .map(|m| rcommerce_core::invoice::display_shipping_method(&m))
        .unwrap_or_default();

    let params = OrderConfirmationParams {
        recipient_email: customer_email,
        customer_name: &customer_name,
        order_number: &order_detail.order.order_number,
        order_date: &order_detail
            .order
            .created_at
            .format("%B %d, %Y")
            .to_string(),
        order_total: &format!(
            "{} {:.2}",
            order_detail.order.currency, order_detail.order.total
        ),
        subtotal: &format!("${:.2}", order_detail.order.subtotal),
        discount_total: &format!("${:.2}", order_detail.order.discount_total),
        discount_code: order_detail.order.coupon_code.as_deref(),
        shipping_total: &format!("${:.2}", order_detail.order.shipping_total),
        shipping_method: &shipping_method,
        tax_total: &format!("${:.2}", order_detail.order.tax_total),
        items: &email_items,
        shipping_address: &shipping_addr,
        billing_address: &billing_addr,
        branding,
    };

    let mut notification = EmailNotificationFactory::order_confirmation(params)?;

    // Attach the invoice PDF; never block the confirmation email on PDF failure.
    if let Some((order, items)) = invoice_order {
        let invoice_data = super::invoice::invoice_data_from_order(&order, &items, branding);
        match rcommerce_core::invoice::generate_invoice_pdf(&invoice_data) {
            Ok(pdf) => {
                notification
                    .attachments
                    .push(rcommerce_core::notification::EmailAttachment {
                        filename: format!("invoice-{}.pdf", order.order_number),
                        content_type: "application/pdf".to_string(),
                        content: pdf,
                    });
            }
            Err(e) => {
                tracing::error!(
                    "Failed to generate invoice PDF for order {}: {}",
                    order.order_number,
                    e
                );
            }
        }
    } else {
        tracing::error!(
            "Failed to load order {} for invoice PDF attachment",
            order_id
        );
    }

    notification_service.send(&notification).await?;
    Ok(())
}

/// Build an email address from an order's JSON address snapshot
/// (keys: first_name, last_name, address1|address_1, address2|address_2,
/// city, state, zip|postcode, country)
pub(crate) fn email_address_from_json(
    v: &serde_json::Value,
) -> Option<rcommerce_core::notification::Address> {
    use rcommerce_core::notification::Address as EmailAddress;

    let str_at = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|k| v.get(k))
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    };

    let first_name = str_at(&["first_name"])?;
    let last_name = str_at(&["last_name"]).unwrap_or_default();
    let address1 = str_at(&["address1", "address_1"]).unwrap_or_default();
    if address1.is_empty() {
        return None;
    }
    let street = match str_at(&["address2", "address_2"]) {
        Some(address2) => format!("{}, {}", address1, address2),
        None => address1,
    };

    Some(EmailAddress {
        name: format!("{} {}", first_name, last_name).trim().to_string(),
        street,
        city: str_at(&["city"]).unwrap_or_default(),
        state: str_at(&["state"]).unwrap_or_default(),
        zip: str_at(&["zip", "postcode"]).unwrap_or_default(),
        country: str_at(&["country"]).unwrap_or_default(),
    })
}

/// Load the full order row and items needed to build an invoice
pub(crate) async fn fetch_invoice_order(
    db: &rcommerce_core::repository::Database,
    order_id: Uuid,
) -> rcommerce_core::Result<(
    rcommerce_core::models::Order,
    Vec<rcommerce_core::order::OrderItem>,
)> {
    let order = sqlx::query_as::<_, rcommerce_core::models::Order>(
        "SELECT id, order_number, customer_id, customer_email, currency::text AS currency_text, order_type, subtotal, tax_total, shipping_total, discount_total, total, status, payment_status, fulfillment_status, billing_address_id, shipping_address_id, payment_method, shipping_method, notes, tags, draft, subscription_id, billing_cycle, coupon_code, coupon_id, ip_address, user_agent, metadata, shipping_address, billing_address, created_at, updated_at, completed_at, cancelled_at FROM orders WHERE id = $1"
    )
    .bind(order_id)
    .fetch_optional(db.pool())
    .await?
    .ok_or_else(|| rcommerce_core::Error::not_found("Order not found"))?;

    let items = sqlx::query_as::<_, rcommerce_core::order::OrderItem>(
        "SELECT * FROM order_items WHERE order_id = $1",
    )
    .bind(order_id)
    .fetch_all(db.pool())
    .await?;

    Ok((order, items))
}

/// Router for payment routes (mounted at /api/v1) - excludes webhooks
pub fn router() -> Router<AppState> {
    payment_routes()
}

/// Payment routes that require authentication.
///
/// Payments are created only through the `/checkout/*` flow; this router
/// exposes read access to a payment and the admin-only refund action.
pub fn payment_routes() -> Router<AppState> {
    Router::new()
        // Get payment status
        .route("/payments/{payment_id}", get(get_payment_status))
        // Refund a payment (admin only)
        .route("/payments/{payment_id}/refund", post(refund_payment))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_webhook_action_mapping() {
        use WebhookEventType::*;

        assert_eq!(
            webhook_action(&PaymentSucceeded),
            WebhookAction::ConfirmPayment
        );
        assert_eq!(webhook_action(&PaymentFailed), WebhookAction::FailPayment);
        assert_eq!(
            webhook_action(&PaymentCancelled),
            WebhookAction::CancelPayment
        );
        assert_eq!(
            webhook_action(&PaymentRefunded),
            WebhookAction::MarkRefunded
        );
        assert_eq!(
            webhook_action(&PaymentPartiallyRefunded),
            WebhookAction::MarkRefunded
        );

        // Everything else is logged and ignored
        for event in [
            PaymentPending,
            PaymentProcessing,
            DisputeCreated,
            DisputeResolved,
            SubscriptionCreated,
            SubscriptionCancelled,
            SubscriptionPaymentSucceeded,
            SubscriptionPaymentFailed,
        ] {
            assert_eq!(webhook_action(&event), WebhookAction::Ignore);
        }
    }

    #[test]
    fn test_refund_status_for_db_mapping() {
        use rcommerce_core::payment::agnostic::RefundStatus;
        assert_eq!(refund_status_for_db(&RefundStatus::Succeeded), "refunded");
        assert_eq!(refund_status_for_db(&RefundStatus::Failed), "failed");
        assert_eq!(refund_status_for_db(&RefundStatus::Pending), "pending");
        assert_eq!(refund_status_for_db(&RefundStatus::Processing), "pending");
    }

    #[test]
    fn test_refund_amount_currency_from_payload() {
        // Airwallex-style numeric amount with currency.
        let data = serde_json::json!({
            "id": "re_123",
            "amount": 112.61,
            "currency": "USD",
        });
        let (amount, currency) = refund_amount_currency_from_payload(&data).unwrap();
        assert_eq!(amount, rust_decimal::Decimal::new(11261, 2));
        assert_eq!(currency, "USD");

        // String amount also accepted.
        let data = serde_json::json!({"amount": "13.45", "currency": "hkd"});
        let (amount, currency) = refund_amount_currency_from_payload(&data).unwrap();
        assert_eq!(amount, rust_decimal::Decimal::new(1345, 2));
        assert_eq!(currency, "hkd");

        // Missing fields → None (caller falls back to the original payment).
        assert_eq!(
            refund_amount_currency_from_payload(&serde_json::json!({})),
            None
        );
        assert_eq!(
            refund_amount_currency_from_payload(&serde_json::json!({"amount": 5})),
            None
        );
        assert_eq!(
            refund_amount_currency_from_payload(
                &serde_json::json!({"amount": "not-a-number", "currency": "USD"})
            ),
            None
        );
    }

    #[test]
    fn direct_payment_statuses_map_to_paid_only_on_success() {
        for status in [
            PaymentStatus::Pending,
            PaymentStatus::Processing,
            PaymentStatus::RequiresAction,
        ] {
            assert_eq!(payment_status_for_db(&status), "pending");
        }
        assert_eq!(payment_status_for_db(&PaymentStatus::Succeeded), "paid");
        assert_eq!(payment_status_for_db(&PaymentStatus::Failed), "failed");
        assert_eq!(
            payment_status_for_db(&PaymentStatus::PartiallyRefunded),
            "paid"
        );
        assert_eq!(payment_status_for_db(&PaymentStatus::Refunded), "refunded");
    }
}
