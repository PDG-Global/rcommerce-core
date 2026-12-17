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

pub mod calculation;
pub mod fulfillment;
pub mod lifecycle;
pub mod service;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use uuid::Uuid;

pub use calculation::{OrderCalculator, OrderTotals};
pub use fulfillment::{Fulfillment, FulfillmentStatus, TrackingInfo};
pub use lifecycle::{OrderEvent, OrderStatus, OrderTransition};
pub use service::{CancelOutcome, OrderService, RefundOutcome};

/// Core order struct
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Order {
    pub id: Uuid,
    pub order_number: String,
    pub customer_id: Option<Uuid>,
    pub customer_email: String,
    pub billing_address_id: Option<Uuid>,
    pub shipping_address_id: Option<Uuid>,
    pub status: OrderStatus,
    pub fulfillment_status: FulfillmentStatus,
    pub payment_status: PaymentStatus,
    /// `sqlx(default)`: queries with explicit column lists predating these
    /// fields decode them as NULL/false.
    #[sqlx(default)]
    pub invoice_number: Option<String>,
    #[sqlx(default)]
    pub test: bool,
    /// Coupon code applied to the order (NULL = no coupon); queries with
    /// explicit column lists predating the column decode it as NULL.
    #[sqlx(default)]
    pub coupon_code: Option<String>,
    #[sqlx(default)]
    pub coupon_id: Option<Uuid>,
    pub currency: String,
    pub subtotal: Decimal,
    pub tax_total: Decimal,
    pub shipping_total: Decimal,
    pub discount_total: Decimal,
    pub total: Decimal,
    pub notes: Option<String>,
    // Older rows may have NULL tags; newer code always writes an array.
    pub tags: Option<Vec<String>>,
    pub metadata: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// Order item
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OrderItem {
    pub id: Uuid,
    pub order_id: Uuid,
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub quantity: i32,
    pub price: Decimal,
    pub subtotal: Decimal,
    pub tax_amount: Decimal,
    pub total: Decimal,
    pub sku: Option<String>,
    #[sqlx(rename = "title")]
    pub name: String,
    #[sqlx(rename = "variant_title")]
    pub variant_name: Option<String>,
    pub weight: Option<Decimal>,
    pub weight_unit: Option<crate::models::WeightUnit>,
    /// $0 fulfillment line of a bundle parent; hidden from customer/admin
    /// displays (stock reservation only)
    pub is_bundle_component: Option<bool>,
    /// Snapshot of the effective pack size at order time (units per pack).
    /// Refund restock and invoices use this, never current product values.
    pub pack_size: i32,
    pub metadata: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

/// Payment status for orders
///
/// Every label of the `payment_status` Postgres enum must be decodable
/// here: the API writes `cancelled` (payment cancellation route), and
/// rows written through `models::PaymentStatus` are read back through
/// this one on the repository surface (#106).
#[derive(Debug, Clone, Copy, PartialEq, sqlx::Type)]
#[sqlx(type_name = "payment_status", rename_all = "snake_case")]
pub enum PaymentStatus {
    Pending,
    Authorized,
    Paid,
    Failed,
    Cancelled,
    Refunded,
    PartiallyRefunded,
}

impl PaymentStatus {
    /// The exact `payment_status` label this variant binds through sqlx;
    /// see [`super::lifecycle::OrderStatus::as_label`].
    /// `partially_refunded` keeps its underscore (#137).
    pub fn as_label(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Authorized => "authorized",
            Self::Paid => "paid",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Refunded => "refunded",
            Self::PartiallyRefunded => "partially_refunded",
        }
    }
}

/// Order query filter
#[derive(Debug, Clone, Default)]
pub struct OrderFilter {
    pub status: Option<OrderStatus>,
    pub fulfillment_status: Option<FulfillmentStatus>,
    pub payment_status: Option<PaymentStatus>,
    pub customer_id: Option<Uuid>,
    pub created_after: Option<DateTime<Utc>>,
    pub created_before: Option<DateTime<Utc>>,
    pub order_number: Option<String>,
}

/// Create order request
#[derive(Debug, Clone)]
pub struct CreateOrderRequest {
    pub customer_id: Option<Uuid>,
    pub customer_email: String,
    pub billing_address_id: Option<Uuid>,
    pub shipping_address_id: Option<Uuid>,
    pub billing_address: Option<serde_json::Value>,
    pub shipping_address: Option<serde_json::Value>,
    pub items: Vec<CreateOrderItem>,
    pub currency: String,
    pub subtotal: Decimal,
    pub tax_total: Decimal,
    pub shipping_total: Decimal,
    pub discount_total: Decimal,
    pub total: Decimal,
    pub notes: Option<String>,
    pub tags: Option<Vec<String>>,
    pub metadata: serde_json::Value,
    /// Coupon code applied to the order (copied from the cart at creation)
    pub coupon_code: Option<String>,
    /// Resolved coupon id for `coupon_code`
    pub coupon_id: Option<Uuid>,
    /// Test-mode order (spec 2.2): sandbox gateway runs, admin test-order
    /// actions, or flagged test payment methods set this.
    pub test: bool,
}

#[derive(Debug, Clone)]
pub struct CreateOrderItem {
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub quantity: i32,
    pub price: Decimal,
    pub tax_amount: Decimal,
    pub skip_inventory_reservation: bool,
    /// Effective pack size (units per pack) for this line; quantity counts
    /// packs, inventory reservation converts to units (quantity * pack_size).
    pub pack_size: i32,
}

impl CreateOrderItem {
    pub fn new(
        product_id: Uuid,
        variant_id: Option<Uuid>,
        quantity: i32,
        price: Decimal,
        tax_amount: Decimal,
    ) -> Self {
        Self {
            product_id,
            variant_id,
            quantity,
            price,
            tax_amount,
            skip_inventory_reservation: false,
            pack_size: 1,
        }
    }
}
