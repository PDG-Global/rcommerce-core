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

//! PostgreSQL repository for product reviews

use sqlx::Row;
use uuid::Uuid;

use super::PostgresDb;
use crate::{
    models::{ProductReview, ProductReviewSummary},
    Error, Result,
};

/// An order the customer may still review a product from, with the display
/// fields the storefront's order picker shows
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct ReviewableOrder {
    pub id: Uuid,
    pub order_number: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Fields for a new review row (groups `create`'s parameters)
pub struct NewProductReview<'a> {
    pub product_id: Uuid,
    pub customer_id: Option<Uuid>,
    pub order_id: Option<Uuid>,
    pub author_name: &'a str,
    pub rating: i32,
    pub title: Option<&'a str>,
    pub content: &'a str,
    pub status: &'a str,
}

/// Order facts needed for verified-buyer eligibility checks
#[derive(Debug, Clone)]
pub struct ReviewOrderFacts {
    /// NULL for guest orders, which no account may review
    pub customer_id: Option<Uuid>,
    pub payment_status: String,
    /// NULL until the order reaches a fulfilment state
    pub fulfillment_status: Option<String>,
}

/// PostgreSQL product review repository
#[derive(Clone)]
pub struct PostgresProductReviewRepository {
    db: PostgresDb,
}

impl PostgresProductReviewRepository {
    pub fn new(db: PostgresDb) -> Self {
        Self { db }
    }

    /// List approved reviews for a product, newest first
    pub async fn list_approved(&self, product_id: Uuid) -> Result<Vec<ProductReview>> {
        let reviews = sqlx::query_as::<_, ProductReview>(
            r#"
            SELECT * FROM product_reviews
            WHERE product_id = $1 AND status = 'approved'
            ORDER BY created_at DESC
            "#,
        )
        .bind(product_id)
        .fetch_all(self.db.pool())
        .await?;

        Ok(reviews)
    }

    /// Aggregate stats for a product's approved reviews: (average_rating, total_reviews)
    pub async fn approved_stats(&self, product_id: Uuid) -> Result<(f64, i64)> {
        let row = sqlx::query(
            r#"
            SELECT AVG(rating)::float8 AS average_rating, COUNT(*)::int8 AS total_reviews
            FROM product_reviews
            WHERE product_id = $1 AND status = 'approved'
            "#,
        )
        .bind(product_id)
        .fetch_one(self.db.pool())
        .await?;

        let average_rating: Option<f64> = row.get("average_rating");
        let total_reviews: i64 = row.get("total_reviews");

        Ok((average_rating.unwrap_or(0.0), total_reviews))
    }

    /// Find an existing review for a (order, product) pair (one review per
    /// product per order)
    pub async fn find_by_order_and_product(
        &self,
        order_id: Uuid,
        product_id: Uuid,
    ) -> Result<Option<ProductReview>> {
        let review = sqlx::query_as::<_, ProductReview>(
            r#"
            SELECT * FROM product_reviews
            WHERE order_id = $1 AND product_id = $2
            ORDER BY created_at DESC
            LIMIT 1
            "#,
        )
        .bind(order_id)
        .bind(product_id)
        .fetch_optional(self.db.pool())
        .await?;

        Ok(review)
    }

    /// Count a customer's reviews created within the last `hours` hours
    /// (submission rate limit)
    pub async fn count_recent_by_customer(&self, customer_id: Uuid, hours: i32) -> Result<i64> {
        let count: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)::int8 FROM product_reviews
            WHERE customer_id = $1 AND created_at > NOW() - ($2 * INTERVAL '1 hour')
            "#,
        )
        .bind(customer_id)
        .bind(hours)
        .fetch_one(self.db.pool())
        .await?;

        Ok(count)
    }

    /// Order facts for the verified-buyer eligibility check
    pub async fn find_review_order(&self, order_id: Uuid) -> Result<Option<ReviewOrderFacts>> {
        let row = sqlx::query(
            r#"
            SELECT customer_id, payment_status::text AS payment_status,
                   fulfillment_status::text AS fulfillment_status
            FROM orders
            WHERE id = $1
            "#,
        )
        .bind(order_id)
        .fetch_optional(self.db.pool())
        .await?;

        // try_get: guest orders carry NULL customer_id, and
        // fulfillment_status is nullable — a plain `get` would panic
        match row {
            None => Ok(None),
            Some(r) => Ok(Some(ReviewOrderFacts {
                customer_id: r.try_get("customer_id")?,
                payment_status: r.get("payment_status"),
                fulfillment_status: r.try_get("fulfillment_status")?,
            })),
        }
    }

    /// Orders of `customer_id` eligible to review `product_id`: paid, shipped
    /// or delivered, containing the product, with no review yet for that
    /// pair. Returns the display fields the storefront's order picker needs.
    pub async fn find_reviewable_orders(
        &self,
        customer_id: Uuid,
        product_id: Uuid,
    ) -> Result<Vec<ReviewableOrder>> {
        let orders = sqlx::query_as::<_, ReviewableOrder>(
            r#"
            SELECT o.id, o.order_number, o.created_at FROM orders o
            WHERE o.customer_id = $1
              AND o.payment_status = 'paid'
              AND o.fulfillment_status IN ('shipped', 'delivered')
              AND EXISTS (
                  SELECT 1 FROM order_items oi
                  WHERE oi.order_id = o.id AND oi.product_id = $2
              )
              AND NOT EXISTS (
                  SELECT 1 FROM product_reviews pr
                  WHERE pr.order_id = o.id AND pr.product_id = $2
              )
            ORDER BY o.created_at DESC
            "#,
        )
        .bind(customer_id)
        .bind(product_id)
        .fetch_all(self.db.pool())
        .await?;
        Ok(orders)
    }

    /// Whether the order contains the product among its items
    pub async fn order_contains_product(&self, order_id: Uuid, product_id: Uuid) -> Result<bool> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM order_items WHERE order_id = $1 AND product_id = $2)",
        )
        .bind(order_id)
        .bind(product_id)
        .fetch_one(self.db.pool())
        .await?;

        Ok(exists)
    }

    /// Create a new review. `status` is explicit: storefront submissions pass
    /// 'pending' (moderation default-on); importers pass their own semantics.
    pub async fn create(&self, review: NewProductReview<'_>) -> Result<ProductReview> {
        let review = sqlx::query_as::<_, ProductReview>(
            r#"
            INSERT INTO product_reviews (
                id, product_id, customer_id, order_id, author_name, rating,
                title, content, status, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW(), NOW())
            RETURNING *
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(review.product_id)
        .bind(review.customer_id)
        .bind(review.order_id)
        .bind(review.author_name)
        .bind(review.rating)
        .bind(review.title)
        .bind(review.content)
        .bind(review.status)
        .fetch_one(self.db.pool())
        .await
        .map_err(|e| {
            // A submission that races the application-level check lands on the
            // unique index on (product_id, order_id): answer it with the same
            // refusal as the check, not a 500.
            if let sqlx::Error::Database(db_err) = &e {
                if db_err.code().as_deref() == Some("23505") {
                    return Error::validation("Review already submitted for this order");
                }
            }
            Error::Database(e)
        })?;

        Ok(review)
    }

    /// Set a review's moderation status ('approved' | 'rejected' | 'pending');
    /// returns false when no review exists for the (product, review) pair
    pub async fn set_status(
        &self,
        product_id: Uuid,
        review_id: Uuid,
        status: &str,
    ) -> Result<Option<ProductReview>> {
        let review = sqlx::query_as::<_, ProductReview>(
            r#"
            UPDATE product_reviews
            SET status = $3, updated_at = NOW()
            WHERE id = $1 AND product_id = $2
            RETURNING *
            "#,
        )
        .bind(review_id)
        .bind(product_id)
        .bind(status)
        .fetch_optional(self.db.pool())
        .await?;

        Ok(review)
    }

    /// Delete a review belonging to a product; returns true when a row was removed
    pub async fn delete(&self, product_id: Uuid, review_id: Uuid) -> Result<bool> {
        let result = sqlx::query("DELETE FROM product_reviews WHERE id = $1 AND product_id = $2")
            .bind(review_id)
            .bind(product_id)
            .execute(self.db.pool())
            .await?;

        Ok(result.rows_affected() > 0)
    }
}

impl From<ProductReview> for ProductReviewSummary {
    fn from(review: ProductReview) -> Self {
        ProductReviewSummary {
            id: review.id,
            author_name: review.author_name,
            rating: review.rating,
            title: review.title,
            content: review.content,
            created_at: review.created_at,
        }
    }
}
