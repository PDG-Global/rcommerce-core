use uuid::Uuid;
use validator::Validate;

use crate::{
    middleware::rate_limit::RateLimitError,
    models::{CreateProductReviewRequest, ProductReview, ProductReviewSummary},
    repository::PostgresProductReviewRepository,
    Error, Result,
};

/// Product review service
///
/// Storefront review submissions are verified-buyer only: the caller must
/// supply an order they own that is paid, delivered and contains the product.
/// New submissions are held for moderation (`status = 'pending'`) and are
/// subject to a per-customer submission rate limit. Public read access is
/// limited to approved reviews.
#[derive(Clone)]
pub struct ReviewService {
    repository: PostgresProductReviewRepository,
}

/// Maximum review submissions per customer per hour
const REVIEW_RATE_LIMIT_PER_HOUR: u32 = 5;

impl ReviewService {
    pub fn new(repository: PostgresProductReviewRepository) -> Self {
        Self { repository }
    }

    /// List approved reviews for a product (newest first) with aggregate stats
    pub async fn list_for_product(&self, product_id: Uuid) -> Result<ProductReviewsListing> {
        let reviews = self.repository.list_approved(product_id).await?;
        let (average_rating, total_reviews) = self.repository.approved_stats(product_id).await?;

        Ok(ProductReviewsListing {
            reviews: reviews
                .into_iter()
                .map(ProductReviewSummary::from)
                .collect(),
            average_rating,
            total_reviews,
        })
    }

    /// Create a verified-buyer review.
    ///
    /// Eligibility: the order must belong to `customer_id`, be paid and
    /// delivered, and contain `product_id`. One review per product per order;
    /// a second submission for the same (order, product) pair is refused.
    /// New reviews are inserted as 'pending' (held for moderation).
    pub async fn create_for_order(
        &self,
        product_id: Uuid,
        customer_id: Uuid,
        author_name: &str,
        request: CreateProductReviewRequest,
    ) -> Result<ProductReview> {
        request
            .validate()
            .map_err(|e| Error::validation(format!("Invalid review: {}", e)))?;

        if request.content.trim().is_empty() {
            return Err(Error::validation("Review content cannot be empty"));
        }

        // Per-customer submission rate limit
        let recent = self
            .repository
            .count_recent_by_customer(customer_id, 1)
            .await?;
        if recent >= REVIEW_RATE_LIMIT_PER_HOUR as i64 {
            return Err(Error::RateLimit(RateLimitError::RateLimited {
                retry_after: 3600,
            }));
        }

        // Order ownership. The same 404 covers unknown and foreign orders so
        // the endpoint does not confirm an order id exists.
        let order = self
            .repository
            .find_review_order(request.order_id)
            .await?
            .ok_or_else(|| Error::not_found("Order not found"))?;
        if order.customer_id != customer_id {
            return Err(Error::not_found("Order not found"));
        }

        // Verified purchase: paid + delivered, and the order contains the product
        if order.payment_status != "paid" || order.fulfillment_status != "delivered" {
            return Err(Error::forbidden("Order is not eligible for review"));
        }
        if !self
            .repository
            .order_contains_product(request.order_id, product_id)
            .await?
        {
            return Err(Error::forbidden("Order is not eligible for review"));
        }

        // One review per product per order
        if self
            .repository
            .find_by_order_and_product(request.order_id, product_id)
            .await?
            .is_some()
        {
            return Err(Error::validation(
                "Review already submitted for this order",
            ));
        }

        let rating = request.rating.clamp(1, 5);
        let title = request
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty());

        self.repository
            .create(
                product_id,
                Some(customer_id),
                Some(request.order_id),
                author_name,
                rating,
                title,
                request.content.trim(),
                "pending",
            )
            .await
    }

    /// Set a review's moderation status to 'approved' (admin)
    pub async fn approve_review(
        &self,
        product_id: Uuid,
        review_id: Uuid,
    ) -> Result<ProductReview> {
        self.set_status(product_id, review_id, "approved").await
    }

    /// Set a review's moderation status to 'rejected' (admin)
    pub async fn reject_review(&self, product_id: Uuid, review_id: Uuid) -> Result<ProductReview> {
        self.set_status(product_id, review_id, "rejected").await
    }

    async fn set_status(
        &self,
        product_id: Uuid,
        review_id: Uuid,
        status: &str,
    ) -> Result<ProductReview> {
        self.repository
            .set_status(product_id, review_id, status)
            .await?
            .ok_or_else(|| Error::not_found("Review not found"))
    }

    /// Delete a review belonging to a product (admin)
    pub async fn delete_review(&self, product_id: Uuid, review_id: Uuid) -> Result<()> {
        let deleted = self.repository.delete(product_id, review_id).await?;
        if !deleted {
            return Err(Error::not_found("Review not found"));
        }
        Ok(())
    }
}

/// Public reviews listing with aggregate stats
#[derive(Debug, Clone)]
pub struct ProductReviewsListing {
    pub reviews: Vec<ProductReviewSummary>,
    pub average_rating: f64,
    pub total_reviews: i64,
}
