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

//! Product review routes
//!
//! - GET  /api/v1/products/:id/reviews              (public, approved only)
//! - POST /api/v1/products/:id/reviews              (JWT required, verified buyer)
//! - POST /api/v1/admin/products/:id/reviews/:review_id/approve (admin)
//! - POST /api/v1/admin/products/:id/reviews/:review_id/reject  (admin)
//! - DELETE /api/v1/admin/products/:id/reviews/:review_id (admin)

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{delete, get, post},
    Extension, Json, Router,
};
use uuid::Uuid;

use crate::middleware::JwtAuth;
use crate::state::AppState;
use rcommerce_core::models::{CreateProductReviewRequest, ProductReview};
use rcommerce_core::repository::postgres::customer_repository::CUSTOMER_COLUMNS;
use rcommerce_core::repository::{Database, PostgresProductReviewRepository};
use rcommerce_core::services::ReviewService;
use rcommerce_core::Error;

fn review_service(state: &AppState) -> ReviewService {
    ReviewService::new(PostgresProductReviewRepository::new(Database::new(
        state.db.pool().clone(),
    )))
}

fn review_json(review: &ProductReview) -> serde_json::Value {
    serde_json::json!({
        "id": review.id,
        "order_id": review.order_id,
        "author_name": review.author_name,
        "rating": review.rating,
        "title": review.title,
        "content": review.content,
        "status": review.status,
        "created_at": review.created_at,
    })
}

/// GET /api/v1/products/:id/reviews - List approved reviews for a product
pub async fn list_product_reviews(
    State(state): State<AppState>,
    Path(product_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, Error> {
    // Ensure the product exists
    let product_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM products WHERE id = $1)")
            .bind(product_id)
            .fetch_one(state.db.pool())
            .await?;
    if !product_exists {
        return Err(Error::not_found("Product not found"));
    }

    let listing = review_service(&state).list_for_product(product_id).await?;

    Ok(Json(serde_json::json!({
        "reviews": listing.reviews,
        "average_rating": listing.average_rating,
        "total_reviews": listing.total_reviews,
    })))
}

/// POST /api/v1/products/:id/reviews - Submit a verified-buyer review
///
/// The request names the qualifying order: it must belong to the caller, be
/// paid and delivered, and contain the product. One review per product per
/// order; a second submission for the same pair is refused. New reviews are
/// held for moderation (`status: "pending"`).
pub async fn create_product_review(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(product_id): Path<Uuid>,
    Json(request): Json<CreateProductReviewRequest>,
) -> Result<Json<serde_json::Value>, Error> {
    // Validate and persist
    let service = review_service(&state);
    // Pre-validate before touching the DB so bad payloads get a clean 400
    use validator::Validate;
    request
        .validate()
        .map_err(|e| Error::validation(format!("Invalid review: {}", e)))?;

    // Ensure the product exists
    let product_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM products WHERE id = $1)")
            .bind(product_id)
            .fetch_one(state.db.pool())
            .await?;
    if !product_exists {
        return Err(Error::not_found("Product not found"));
    }

    // Resolve the display name from the customer's record
    let customer = sqlx::query_as::<_, rcommerce_core::models::Customer>(sqlx::AssertSqlSafe(
        format!("SELECT {CUSTOMER_COLUMNS} FROM customers WHERE id = $1"),
    ))
    .bind(auth.customer_id)
    .fetch_optional(state.db.pool())
    .await?
    .ok_or_else(|| Error::not_found("Customer not found"))?;

    // Public display name: "First L." — the surname is abbreviated to its
    // initial. When the customer has no name at all, a neutral label is used
    // instead of falling back to their email address.
    let first = customer.first_name.trim();
    let last_initial = customer
        .last_name
        .trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().next().unwrap_or(c));
    let author_name = match (first.is_empty(), last_initial) {
        (true, None) => "Verified buyer".to_string(),
        (true, Some(initial)) => format!("{}.", initial),
        (false, None) => first.to_string(),
        (false, Some(initial)) => format!("{} {}.", first, initial),
    };

    let review = service
        .create_for_order(product_id, auth.customer_id, &author_name, request)
        .await?;

    Ok(Json(serde_json::json!({
        "review": review_json(&review)
    })))
}

/// GET /api/v1/products/:id/reviewable-orders - The caller's orders eligible
/// to review this product (paid, shipped or delivered, containing the
/// product, not already reviewed). The storefront uses this to offer the
/// order picker on the review form.
pub async fn list_reviewable_orders(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(product_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, Error> {
    let product_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM products WHERE id = $1)")
            .bind(product_id)
            .fetch_one(state.db.pool())
            .await?;
    if !product_exists {
        return Err(Error::not_found("Product not found"));
    }

    let orders = review_service(&state)
        .list_reviewable_orders(product_id, auth.customer_id)
        .await?;

    Ok(Json(serde_json::json!({ "orders": orders })))
}

/// POST /api/v1/admin/products/:id/reviews/:review_id/approve - Approve a review
pub async fn approve_product_review(
    State(state): State<AppState>,
    Path((product_id, review_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, Error> {
    let review = review_service(&state)
        .approve_review(product_id, review_id)
        .await?;
    Ok(Json(serde_json::json!({
        "review": review_json(&review)
    })))
}

/// POST /api/v1/admin/products/:id/reviews/:review_id/reject - Reject a review
pub async fn reject_product_review(
    State(state): State<AppState>,
    Path((product_id, review_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, Error> {
    let review = review_service(&state)
        .reject_review(product_id, review_id)
        .await?;
    Ok(Json(serde_json::json!({
        "review": review_json(&review)
    })))
}

/// DELETE /api/v1/admin/products/:id/reviews/:review_id - Delete a review (admin)
///
/// Admin authorization is enforced by the admin_middleware route layer.
pub async fn delete_product_review(
    State(state): State<AppState>,
    Path((product_id, review_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, Error> {
    review_service(&state)
        .delete_review(product_id, review_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Router for public review routes
pub fn public_router() -> Router<AppState> {
    Router::new().route("/products/{id}/reviews", get(list_product_reviews))
}

/// Router for review routes requiring JWT authentication
pub fn protected_router() -> Router<AppState> {
    Router::new()
        .route("/products/{id}/reviews", post(create_product_review))
        .route(
            "/products/{id}/reviewable-orders",
            get(list_reviewable_orders),
        )
}

/// Router for admin review routes (mounted under the admin middleware layer)
pub fn admin_router() -> Router<AppState> {
    Router::new()
        .route(
            "/admin/products/{id}/reviews/{review_id}",
            delete(delete_product_review),
        )
        .route(
            "/admin/products/{id}/reviews/{review_id}/approve",
            post(approve_product_review),
        )
        .route(
            "/admin/products/{id}/reviews/{review_id}/reject",
            post(reject_product_review),
        )
}
