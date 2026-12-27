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

//! Subscription API Routes
//!
//! Provides endpoints for:
//! - Viewing and managing the authenticated customer's subscriptions
//! - Creating stored-card payment consents (for subscription checkout)
//! - Cancelling and pausing subscriptions
//! - Admin subscription management (mounted under the admin middleware group)

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    routing::{get, post, put},
    Json, Router,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::middleware::JwtAuth;
use crate::state::AppState;
use rcommerce_core::db::{job_names, run_exclusive};
use rcommerce_core::models::{
    CancelSubscriptionRequest, CreateSubscriptionRequest, CustomerSubscriptionUpdate,
    SubscriptionFilter, SubscriptionStatus, UpdateSubscriptionRequest,
};
use rcommerce_core::repository::SubscriptionRepository;
use rcommerce_core::Error;

/// Query parameters for listing subscriptions
#[derive(Debug, Deserialize)]
pub struct ListSubscriptionsQuery {
    pub status: Option<SubscriptionStatus>,
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

/// 404 for subscriptions that don't exist OR aren't the caller's, so foreign
/// ids can't be distinguished from missing ones (no id enumeration).
fn forbidden_or_missing() -> StatusCode {
    StatusCode::NOT_FOUND
}

/// Load a subscription only when it belongs to the caller (or the caller is
/// an admin).
async fn owned_subscription(
    state: &AppState,
    auth: &JwtAuth,
    id: Uuid,
) -> Result<rcommerce_core::models::Subscription, StatusCode> {
    let subscription = state
        .subscription_service
        .get_subscription(id)
        .await
        .map_err(|_| forbidden_or_missing())?;
    if !auth.is_admin() && subscription.customer_id != auth.customer_id {
        return Err(forbidden_or_missing());
    }
    Ok(subscription)
}

/// Create subscription handler (admin only)
///
/// The raw create path bypasses the checkout flow, so it is restricted to
/// admins and the order must belong to the requested customer.
async fn create_subscription(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Json(mut request): Json<CreateSubscriptionRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if !auth.is_admin() {
        return Err(StatusCode::FORBIDDEN);
    }

    // The order being subscribed must belong to the customer.
    let order_owner: Option<Uuid> =
        sqlx::query_scalar("SELECT customer_id FROM orders WHERE id = $1")
            .bind(request.order_id)
            .fetch_optional(state.db.pool())
            .await
            .map_err(|e| {
                tracing::error!("Failed to look up order ownership: {}", e);
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
    match order_owner {
        Some(owner) if owner == request.customer_id => {}
        None => {
            return Err(StatusCode::BAD_REQUEST);
        }
        Some(_) => {
            // Order belongs to a different customer.
            return Err(StatusCode::BAD_REQUEST);
        }
    }

    match state
        .subscription_service
        .create_subscription(request)
        .await
    {
        Ok(subscription) => Ok(Json(serde_json::json!({
            "success": true,
            "subscription": subscription
        }))),
        Err(e) => {
            tracing::error!("Failed to create subscription: {}", e);
            Err(StatusCode::BAD_REQUEST)
        }
    }
}

/// List subscriptions for authenticated customer
async fn list_my_subscriptions(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Query(query): Query<ListSubscriptionsQuery>,
) -> Result<Json<serde_json::Value>, Error> {
    // Get customer_id from authenticated user
    let customer_id = auth.customer_id;

    let filter = SubscriptionFilter {
        customer_id: Some(customer_id),
        status: query.status,
        ..Default::default()
    };

    let (page, per_page, _offset) =
        crate::routes::checked_pagination(query.page, query.per_page, 20, 100)?;

    match state
        .subscription_service
        .list_subscriptions(filter, page, per_page)
        .await
    {
        Ok((subscriptions, total)) => Ok(Json(serde_json::json!({
            "subscriptions": subscriptions,
            "pagination": {
                "page": page,
                "per_page": per_page,
                "total": total,
                "total_pages": (total as f64 / per_page as f64).ceil() as i64
            }
        }))),
        Err(e) => {
            tracing::error!("Failed to list subscriptions: {}", e);
            Err(Error::internal("Failed to list subscriptions"))
        }
    }
}

/// The caller's subscriptions with product titles and recent invoices.
///
/// GET /api/v1/subscriptions/mine
async fn my_subscriptions(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let subscriptions = state
        .subscription_service
        .get_customer_subscriptions(auth.customer_id, false)
        .await
        .map_err(|e| {
            tracing::error!("Failed to list customer subscriptions: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    let mut out = Vec::with_capacity(subscriptions.len());
    for sub in subscriptions {
        let product_title: Option<String> =
            sqlx::query_scalar("SELECT title FROM products WHERE id = $1")
                .bind(sub.product_id)
                .fetch_optional(state.db.pool())
                .await
                .unwrap_or(None);

        let invoices = state
            .subscription_repository
            .list_invoices(sub.id)
            .await
            .map_err(|e| {
                tracing::error!("Failed to list invoices: {}", e);
                StatusCode::INTERNAL_SERVER_ERROR
            })?
            .into_iter()
            .take(12)
            .collect::<Vec<_>>();

        out.push(serde_json::json!({
            "id": sub.id,
            "status": sub.status,
            "product_id": sub.product_id,
            "product_title": product_title,
            "variant_id": sub.variant_id,
            "quantity": sub.quantity,
            "amount": sub.amount,
            "currency": sub.currency,
            "interval": sub.interval,
            "interval_count": sub.interval_count,
            "next_billing_at": sub.next_billing_at,
            "current_cycle": sub.current_cycle,
            "created_at": sub.created_at,
            "invoices": invoices,
        }));
    }

    Ok(Json(serde_json::json!({ "subscriptions": out })))
}

/// Create a stored-card payment consent for subscription checkout.
///
/// POST /api/v1/subscriptions/consents
///
/// Finds (or creates) the customer's Airwallex customer and creates a
/// payment consent. The storefront verifies the consent client-side with the
/// returned client_secret, then passes `consent_id` as `payment_consent_id`
/// to /checkout/complete.
#[derive(Debug, Deserialize)]
pub struct CreateConsentRequest {
    pub card: ConsentCardRequest,
    /// Airwallex merchant_trigger_reason (e.g. "scheduled" for regular
    /// subscription billing, "unscheduled" for ad-hoc top-ups)
    #[serde(default = "default_trigger_reason")]
    pub merchant_trigger_reason: String,
}

#[derive(Debug, Deserialize)]
pub struct ConsentCardRequest {
    pub number: String,
    pub exp_month: u32,
    pub exp_year: u32,
    pub cvc: String,
    pub name: String,
}

fn default_trigger_reason() -> String {
    "scheduled".to_string()
}

async fn create_consent(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Json(request): Json<CreateConsentRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let gateway = state.subscription_gateway.clone().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "No payment gateway available for consents"})),
        )
    })?;

    let customer = state
        .customer_service
        .find_by_id(auth.customer_id)
        .await
        .map_err(|e| super::error_json(e.into()))?
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "Customer not found"})),
            )
        })?;

    // Find or create the customer's gateway (Airwallex) customer.
    let existing: Option<String> =
        sqlx::query_scalar("SELECT airwallex_customer_id FROM customers WHERE id = $1")
            .bind(auth.customer_id)
            .fetch_optional(state.db.pool())
            .await
            .map_err(|e| super::error_json(e.into()))?
            .flatten();

    let gateway_customer_id = match existing {
        Some(id) if !id.is_empty() => id,
        _ => {
            let name = format!("{} {}", customer.first_name, customer.last_name);
            let id = gateway
                .create_customer(&customer.email, &name)
                .await
                .map_err(super::error_json)?;
            sqlx::query("UPDATE customers SET airwallex_customer_id = $1 WHERE id = $2")
                .bind(&id)
                .bind(auth.customer_id)
                .execute(state.db.pool())
                .await
                .map_err(|e| super::error_json(e.into()))?;
            id
        }
    };

    let consent = gateway
        .create_payment_consent(
            &gateway_customer_id,
            rcommerce_core::payment::CardDetails {
                number: request.card.number,
                exp_month: request.card.exp_month,
                exp_year: request.card.exp_year,
                cvc: request.card.cvc,
                name: request.card.name,
            },
            &request.merchant_trigger_reason,
        )
        .await
        .map_err(super::error_json)?;

    // Record who owns the consent (hashed, never the raw id) so checkout
    // can refuse a consent that is not the customer's own — a submitted
    // consent id must never reach the gateway without this.
    sqlx::query(
        "INSERT INTO saved_payment_methods (customer_id, gateway, token_hash, method_type) \
         VALUES ($1, $2, $3, 'consent') \
         ON CONFLICT (token_hash) DO NOTHING",
    )
    .bind(auth.customer_id)
    .bind(gateway.id())
    .bind(rcommerce_core::payment::payment_token_hash(
        &consent.consent_id,
    ))
    .execute(state.db.pool())
    .await
    .map_err(|e| super::error_json(e.into()))?;

    Ok(Json(serde_json::json!({
        "success": true,
        "consent": {
            "consent_id": consent.consent_id,
            "client_secret": consent.client_secret,
        }
    })))
}

/// Get subscription by ID (owner or admin only)
async fn get_subscription(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let subscription = owned_subscription(&state, &auth, id).await?;
    Ok(Json(serde_json::json!({
        "subscription": subscription
    })))
}

/// Update subscription (owner or admin only, field-split by role)
///
/// The full update DTO is admin-only: status, amount, next_billing_at and
/// payment_method_id all change what the billing loop does, so a customer
/// must not rewrite them. The owner's path carries `notes` and nothing
/// else; any other key is refused 403.
async fn update_subscription(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    owned_subscription(&state, &auth, id).await?;
    let request = if auth.is_admin() {
        serde_json::from_value(body).map_err(|_| StatusCode::BAD_REQUEST)?
    } else {
        customer_update(&body)?
    };
    match state
        .subscription_service
        .update_subscription(id, request)
        .await
    {
        Ok(subscription) => Ok(Json(serde_json::json!({
            "success": true,
            "subscription": subscription
        }))),
        Err(e) => {
            tracing::error!("Failed to update subscription: {}", e);
            Err(StatusCode::BAD_REQUEST)
        }
    }
}

/// The owner's share of the update: `notes`, refused 403 for any other
/// key (it would be an admin-only field), 400 for a malformed body.
fn customer_update(body: &serde_json::Value) -> Result<UpdateSubscriptionRequest, StatusCode> {
    let obj = body.as_object().ok_or(StatusCode::BAD_REQUEST)?;
    if obj.keys().any(|k| k != "notes") {
        return Err(StatusCode::FORBIDDEN);
    }
    // deny_unknown_fields: the key check above and the parser agree the
    // customer body is exactly {notes}.
    let update: CustomerSubscriptionUpdate =
        serde_json::from_value(body.clone()).map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(UpdateSubscriptionRequest {
        notes: update.notes,
        ..Default::default()
    })
}

/// Cancel subscription (owner or admin only)
async fn cancel_subscription(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
    Json(request): Json<CancelSubscriptionRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    owned_subscription(&state, &auth, id).await?;
    match state
        .subscription_service
        .cancel_subscription(id, request)
        .await
    {
        Ok(subscription) => Ok(Json(serde_json::json!({
            "success": true,
            "message": "Subscription cancelled successfully",
            "subscription": subscription
        }))),
        Err(e) => {
            tracing::error!("Failed to cancel subscription: {}", e);
            Err(StatusCode::BAD_REQUEST)
        }
    }
}

/// Pause subscription (owner or admin only)
async fn pause_subscription(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    owned_subscription(&state, &auth, id).await?;
    match state.subscription_service.pause_subscription(id).await {
        Ok(subscription) => Ok(Json(serde_json::json!({
            "success": true,
            "message": "Subscription paused successfully",
            "subscription": subscription
        }))),
        Err(e) => {
            tracing::error!("Failed to pause subscription: {}", e);
            Err(StatusCode::BAD_REQUEST)
        }
    }
}

/// Resume subscription (owner or admin only)
async fn resume_subscription(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    owned_subscription(&state, &auth, id).await?;
    match state.subscription_service.resume_subscription(id).await {
        Ok(subscription) => Ok(Json(serde_json::json!({
            "success": true,
            "message": "Subscription resumed successfully",
            "subscription": subscription
        }))),
        Err(e) => {
            tracing::error!("Failed to resume subscription: {}", e);
            Err(StatusCode::BAD_REQUEST)
        }
    }
}

/// Get subscription invoices (owner or admin only)
async fn get_subscription_invoices(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    owned_subscription(&state, &auth, id).await?;
    match state.subscription_repository.list_invoices(id).await {
        Ok(invoices) => Ok(Json(serde_json::json!({
            "invoices": invoices
        }))),
        Err(e) => {
            tracing::error!("Failed to get invoices: {}", e);
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Admin: List all subscriptions
async fn admin_list_subscriptions(
    State(state): State<AppState>,
    Query(query): Query<ListSubscriptionsQuery>,
) -> Result<Json<serde_json::Value>, Error> {
    let filter = SubscriptionFilter {
        status: query.status,
        ..Default::default()
    };

    let (page, per_page, _offset) =
        crate::routes::checked_pagination(query.page, query.per_page, 20, 100)?;

    match state
        .subscription_service
        .list_subscriptions(filter, page, per_page)
        .await
    {
        Ok((subscriptions, total)) => Ok(Json(serde_json::json!({
            "subscriptions": subscriptions,
            "pagination": {
                "page": page,
                "per_page": per_page,
                "total": total,
                "total_pages": (total as f64 / per_page as f64).ceil() as i64
            }
        }))),
        Err(e) => {
            tracing::error!("Failed to list subscriptions: {}", e);
            Err(Error::internal("Failed to list subscriptions"))
        }
    }
}

/// Admin: Get subscription summary statistics
async fn admin_get_summary(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    match state.subscription_service.get_summary().await {
        Ok(summary) => Ok(Json(serde_json::json!({
            "summary": summary
        }))),
        Err(e) => {
            tracing::error!("Failed to get subscription summary: {}", e);
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Admin: Process due subscriptions (billing run with charging)
///
/// 409 while another run (the background loop, another instance or admin) is
/// in progress, so a subscription is never charged twice for a cycle.
async fn admin_process_billing(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let Some(gateway) = state.subscription_gateway.clone() else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let run = state
        .subscription_service
        .process_due_subscriptions_with_charging(&gateway, &state.order_service);
    match run_exclusive(state.db.pool(), job_names::SUBSCRIPTION_BILLING, run).await {
        Ok(None) => Err(StatusCode::CONFLICT),
        Ok(Some(report)) => Ok(Json(serde_json::json!({
            "success": true,
            "message": format!(
                "Processed {} subscriptions: {} charged, {} failed",
                report.processed, report.charged, report.failed
            ),
            "processed": report.processed,
            "charged": report.charged,
            "failed": report.failed,
        }))),
        Err(e) => {
            tracing::error!("Failed to process billing: {}", e);
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Router for customer-facing subscription routes (JWT auth required)
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/subscriptions", get(list_my_subscriptions))
        .route("/subscriptions", post(create_subscription))
        .route("/subscriptions/mine", get(my_subscriptions))
        .route("/subscriptions/consents", post(create_consent))
        .route("/subscriptions/{id}", get(get_subscription))
        .route("/subscriptions/{id}", put(update_subscription))
        .route("/subscriptions/{id}/cancel", post(cancel_subscription))
        .route("/subscriptions/{id}/pause", post(pause_subscription))
        .route("/subscriptions/{id}/resume", post(resume_subscription))
        .route(
            "/subscriptions/{id}/invoices",
            get(get_subscription_invoices),
        )
}

/// Router for admin subscription routes (mounted under admin_middleware)
pub fn admin_router() -> Router<AppState> {
    Router::new()
        .route("/admin/subscriptions", get(admin_list_subscriptions))
        .route("/admin/subscriptions/summary", get(admin_get_summary))
        .route(
            "/admin/subscriptions/process-billing",
            post(admin_process_billing),
        )
}
