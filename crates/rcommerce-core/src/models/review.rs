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

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;
use validator::Validate;

/// Product review entity
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProductReview {
    pub id: Uuid,
    pub product_id: Uuid,
    /// Nullable: imported reviews may not map to a local customer account
    pub customer_id: Option<Uuid>,
    /// The order that qualifies this review (verified purchase). NULL for
    /// imported reviews and storefront reviews that predate verified-buyer.
    pub order_id: Option<Uuid>,
    /// Denormalized display name (customer first + last name at submit time)
    pub author_name: String,
    pub rating: i32,
    pub title: Option<String>,
    pub content: String,
    /// 'pending' | 'approved' | 'rejected'
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Create product review request (storefront submission)
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct CreateProductReviewRequest {
    /// The order this review is attached to. It must belong to the caller,
    /// be paid and delivered, and contain the product being reviewed.
    pub order_id: Uuid,

    #[validate(range(min = 1, max = 5))]
    pub rating: i32,

    #[validate(length(max = 500))]
    pub title: Option<String>,

    #[validate(length(min = 1, max = 5000))]
    pub content: String,
}

/// Public review payload returned by the reviews API
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductReviewSummary {
    pub id: Uuid,
    pub author_name: String,
    pub rating: i32,
    pub title: Option<String>,
    pub content: String,
    pub created_at: DateTime<Utc>,
}
