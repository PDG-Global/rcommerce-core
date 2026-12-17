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
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;
use validator::Validate;

use super::{Currency, InventoryPolicy, WeightUnit};

/// Product type - determines how the product is sold
#[derive(Debug, Clone, Copy, Serialize, Deserialize, sqlx::Type, PartialEq, Eq, Default)]
#[sqlx(type_name = "product_type", rename_all = "snake_case")]
pub enum ProductType {
    /// Simple product - single SKU, no variants
    #[default]
    Simple,
    /// Variable product - has multiple variants (sizes, colors)
    Variable,
    /// Subscription product - recurring billing
    Subscription,
    /// Digital product - downloadable, no shipping
    Digital,
    /// Bundle product - collection of other products
    Bundle,
}

/// Subscription interval (billing period)
#[derive(Debug, Clone, Copy, Serialize, Deserialize, sqlx::Type, PartialEq, Eq, Default)]
#[sqlx(type_name = "subscription_interval", rename_all = "snake_case")]
pub enum SubscriptionInterval {
    Daily,
    Weekly,
    BiWeekly,
    #[default]
    Monthly,
    Quarterly,
    BiAnnually,
    Annually,
}

/// Bundle pricing strategy
#[derive(Debug, Clone, Copy, Serialize, Deserialize, sqlx::Type, PartialEq, Eq, Default)]
#[sqlx(type_name = "bundle_pricing_strategy", rename_all = "snake_case")]
pub enum BundlePricingStrategy {
    /// Fixed price for the bundle
    #[default]
    Fixed,
    /// Sum of component prices
    Sum,
    /// Percentage discount from sum of components
    PercentageDiscount,
}

/// Product entity
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Product {
    pub id: Uuid,
    pub title: String,
    pub slug: String,
    pub description: Option<String>,
    pub sku: Option<String>,
    pub product_type: ProductType,
    pub price: Decimal,
    pub compare_at_price: Option<Decimal>,
    pub cost_price: Option<Decimal>,
    pub currency: Currency,
    pub inventory_quantity: i32,
    pub inventory_policy: InventoryPolicy,
    pub inventory_management: bool,
    pub continues_selling_when_out_of_stock: bool,
    pub weight: Option<Decimal>,
    pub weight_unit: Option<WeightUnit>,
    pub requires_shipping: bool,
    pub is_active: bool,
    pub is_featured: bool,
    pub seo_title: Option<String>,
    pub seo_description: Option<String>,
    /// GTIN/UPC/EAN identifier (digits only, 8–14 chars); feeds product
    /// structured data and the Merchant Center feed.
    #[serde(default)]
    #[sqlx(default)]
    pub gtin: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub published_at: Option<DateTime<Utc>>,
    // Subscription fields (for subscription products)
    pub subscription_interval: Option<SubscriptionInterval>,
    pub subscription_interval_count: Option<i32>, // e.g., every 3 months
    pub subscription_trial_days: Option<i32>,
    pub subscription_setup_fee: Option<Decimal>,
    pub subscription_min_cycles: Option<i32>,
    pub subscription_max_cycles: Option<i32>,
    // Digital product fields
    pub file_url: Option<String>,
    pub file_size: Option<i64>,
    pub file_hash: Option<String>,
    pub download_limit: Option<i32>,
    pub license_key_enabled: Option<bool>,
    pub download_expiry_days: Option<i32>,
    // Bundle product fields
    pub bundle_pricing_strategy: Option<BundlePricingStrategy>,
    pub bundle_discount_percentage: Option<Decimal>,
    /// Units per pack (1..=1000). `quantity` in carts/orders counts packs;
    /// line total = price * pack_size * quantity. Default 1 = single units.
    #[serde(default = "default_pack_size")]
    pub pack_size: i32,
}

fn default_pack_size() -> i32 {
    1
}

/// Maximum allowed pack size (server-enforced on every write path).
pub const MAX_PACK_SIZE: i32 = 1000;

/// Effective pack size for a cart/order line: the variant's value when set,
/// otherwise the product's. NULL variant pack_size means "inherit".
pub fn effective_pack_size(product_pack_size: i32, variant_pack_size: Option<i32>) -> i32 {
    variant_pack_size.unwrap_or(product_pack_size)
}

/// Product variant
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProductVariant {
    pub id: Uuid,
    pub product_id: Uuid,
    pub title: String,
    pub sku: Option<String>,
    pub price: Decimal,
    pub compare_at_price: Option<Decimal>,
    pub cost_price: Option<Decimal>,
    pub currency: Currency,
    pub inventory_quantity: i32,
    pub inventory_policy: InventoryPolicy,
    pub weight: Option<Decimal>,
    pub weight_unit: Option<WeightUnit>,
    pub requires_shipping: bool,
    pub is_active: bool,
    /// GTIN/UPC/EAN identifier for this variant's SKU (digits only, 8–14 chars).
    #[serde(default)]
    #[sqlx(default)]
    pub gtin: Option<String>,
    /// Units per pack; NULL inherits the product's pack_size.
    #[serde(default)]
    #[sqlx(default)]
    pub pack_size: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Product image
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProductImage {
    pub id: Uuid,
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub position: i32,
    pub src: String,
    pub alt_text: Option<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Product option (e.g., Color, Size)
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProductOption {
    pub id: Uuid,
    pub product_id: Uuid,
    pub name: String,
    pub position: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Product option value
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProductOptionValue {
    pub id: Uuid,
    pub option_id: Uuid,
    pub variant_id: Uuid,
    pub value: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Product attribute definition (for variable products)
/// e.g., "Color" with values ["Red", "Blue", "Green"]
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProductAttribute {
    pub id: Uuid,
    pub product_id: Uuid,
    pub name: String,    // e.g., "Color", "Size"
    pub slug: String,    // e.g., "color", "size"
    pub position: i32,   // Display order
    pub visible: bool,   // Show on product page
    pub variation: bool, // Used for variations
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Product attribute value
/// e.g., Color="Red"
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProductAttributeValue {
    pub id: Uuid,
    pub attribute_id: Uuid,
    pub value: String,              // e.g., "Red", "XL"
    pub color_code: Option<String>, // Hex color code for color attributes
    pub image_url: Option<String>,  // Swatch image
    pub position: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Links variants to their attribute values
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProductVariantAttribute {
    pub id: Uuid,
    pub variant_id: Uuid,
    pub attribute_value_id: Uuid,
    pub value: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Bundle component - links a bundle product to its component products
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct BundleComponent {
    pub id: Uuid,
    pub bundle_product_id: Uuid,
    pub component_product_id: Uuid,
    pub quantity: i32,
    pub is_optional: bool,
    pub sort_order: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    // Joined fields (not in table)
    #[sqlx(skip)]
    pub component_product: Option<Product>,
}

/// Create product request
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct CreateProductRequest {
    #[validate(length(min = 1, max = 255))]
    pub title: String,

    #[validate(length(min = 1, max = 255))]
    pub slug: String,

    pub description: Option<String>,

    #[validate(length(max = 100))]
    pub sku: Option<String>,

    pub product_type: ProductType,

    pub price: Decimal,

    pub compare_at_price: Option<Decimal>,

    pub cost_price: Option<Decimal>,

    pub currency: Currency,

    #[validate(range(min = 0))]
    pub inventory_quantity: i32,

    pub inventory_policy: InventoryPolicy,

    pub inventory_management: bool,

    pub continues_selling_when_out_of_stock: bool,

    pub weight: Option<Decimal>,

    pub weight_unit: Option<WeightUnit>,

    pub requires_shipping: bool,

    pub is_active: bool,

    pub is_featured: bool,

    pub seo_title: Option<String>,

    pub seo_description: Option<String>,

    /// GTIN/UPC/EAN (digits only, 8–14 chars); pass-through, storefront validates.
    #[validate(length(max = 14))]
    pub gtin: Option<String>,

    // Subscription fields (required when product_type is Subscription)
    pub subscription_interval: Option<SubscriptionInterval>,
    pub subscription_interval_count: Option<i32>,
    pub subscription_trial_days: Option<i32>,
    pub subscription_setup_fee: Option<Decimal>,
    pub subscription_min_cycles: Option<i32>,
    pub subscription_max_cycles: Option<i32>,

    // For variable products - attributes like Size, Color
    pub attributes: Option<Vec<CreateAttributeRequest>>,

    // Digital product fields
    pub file_url: Option<String>,
    pub file_size: Option<i64>,
    pub file_hash: Option<String>,
    pub download_limit: Option<i32>,
    pub license_key_enabled: Option<bool>,
    pub download_expiry_days: Option<i32>,

    // Bundle product fields
    pub bundle_pricing_strategy: Option<BundlePricingStrategy>,
    pub bundle_discount_percentage: Option<Decimal>,
    pub bundle_components: Option<Vec<CreateBundleComponentRequest>>,

    /// Units per pack (1..=1000); None = 1. Refused > 1 on bundle and subscription products.
    #[serde(default)]
    pub pack_size: Option<i32>,
}

/// Update product request
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct UpdateProductRequest {
    #[validate(length(min = 1, max = 255))]
    pub title: Option<String>,

    #[validate(length(min = 1, max = 255))]
    pub slug: Option<String>,

    pub description: Option<Option<String>>,

    #[validate(length(max = 100))]
    pub sku: Option<Option<String>>,

    pub price: Option<Decimal>,

    pub compare_at_price: Option<Option<Decimal>>,

    pub cost_price: Option<Option<Decimal>>,

    pub currency: Option<Currency>,

    #[validate(range(min = 0))]
    pub inventory_quantity: Option<i32>,

    pub inventory_policy: Option<InventoryPolicy>,

    pub inventory_management: Option<bool>,

    pub continues_selling_when_out_of_stock: Option<bool>,

    pub weight: Option<Option<Decimal>>,

    pub weight_unit: Option<Option<WeightUnit>>,

    pub requires_shipping: Option<bool>,

    pub is_active: Option<bool>,

    pub is_featured: Option<bool>,

    pub seo_title: Option<Option<String>>,

    pub seo_description: Option<Option<String>>,

    pub gtin: Option<Option<String>>,

    pub product_type: Option<ProductType>,

    pub subscription_interval: Option<Option<SubscriptionInterval>>,
    pub subscription_interval_count: Option<Option<i32>>,
    pub subscription_trial_days: Option<Option<i32>>,
    pub subscription_setup_fee: Option<Option<Decimal>>,
    pub subscription_min_cycles: Option<Option<i32>>,
    pub subscription_max_cycles: Option<Option<i32>>,

    // Digital product fields
    pub file_url: Option<Option<String>>,
    pub file_size: Option<Option<i64>>,
    pub file_hash: Option<Option<String>>,
    pub download_limit: Option<Option<i32>>,
    pub license_key_enabled: Option<Option<bool>>,
    pub download_expiry_days: Option<Option<i32>>,

    // Bundle product fields
    pub bundle_pricing_strategy: Option<Option<BundlePricingStrategy>>,
    pub bundle_discount_percentage: Option<Option<Decimal>>,

    /// Units per pack (1..=1000); None = leave unchanged. Refused > 1 on bundles and subscriptions.
    #[serde(default)]
    pub pack_size: Option<i32>,
}

/// Create attribute request (for variable products)
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct CreateAttributeRequest {
    #[validate(length(min = 1, max = 100))]
    pub name: String, // e.g., "Color", "Size"

    #[validate(length(min = 1, max = 100))]
    pub slug: String, // e.g., "color", "size"

    pub position: i32,

    pub visible: bool,

    pub variation: bool, // Used for creating variations

    pub values: Vec<CreateAttributeValueRequest>,
}

/// Create attribute value request
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct CreateAttributeValueRequest {
    #[validate(length(min = 1, max = 100))]
    pub value: String, // e.g., "Red", "XL"

    pub color_code: Option<String>, // Hex code for colors

    pub image_url: Option<String>, // Swatch image

    pub position: i32,
}

/// Create variant request
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct CreateVariantRequest {
    pub product_id: Uuid,

    #[validate(length(min = 1, max = 255))]
    pub title: String,

    #[validate(length(max = 100))]
    pub sku: Option<String>,

    /// GTIN/UPC/EAN (digits only, 8–14 chars); pass-through, storefront validates.
    #[validate(length(max = 14))]
    pub gtin: Option<String>,

    pub price: Decimal,

    pub compare_at_price: Option<Decimal>,

    pub cost_price: Option<Decimal>,

    pub currency: Currency,

    #[validate(range(min = 0))]
    pub inventory_quantity: i32,

    pub inventory_policy: InventoryPolicy,

    pub weight: Option<Decimal>,

    pub weight_unit: Option<WeightUnit>,

    pub requires_shipping: bool,

    pub is_active: bool,

    /// Units per pack; None inherits the product's pack_size. 1..=1000 when set.
    #[serde(default)]
    pub pack_size: Option<i32>,
}

/// Create bundle component request
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct CreateBundleComponentRequest {
    pub component_product_id: Uuid,

    #[validate(range(min = 1))]
    pub quantity: i32,

    pub is_optional: bool,

    pub sort_order: i32,
}

/// Update bundle component request
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct UpdateBundleComponentRequest {
    #[validate(range(min = 1))]
    pub quantity: Option<i32>,

    pub is_optional: Option<bool>,

    pub sort_order: Option<i32>,
}

/// Product status filter
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum ProductStatus {
    Active,
    Draft,
    Archived,
}

/// Product filter for queries
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProductFilter {
    pub status: Option<ProductStatus>,
    pub category_id: Option<Uuid>,
    pub collection_id: Option<Uuid>,
    pub vendor: Option<String>,
    pub product_type: Option<String>,
    pub tags: Vec<String>,
    pub price_min: Option<Decimal>,
    pub price_max: Option<Decimal>,
    pub inventory_status: Option<InventoryStatus>,
    pub created_after: Option<DateTime<Utc>>,
    pub updated_after: Option<DateTime<Utc>>,
    /// Case-insensitive substring search across title and description
    pub query: Option<String>,
}

/// Inventory status filter
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum InventoryStatus {
    InStock,
    LowStock,
    OutOfStock,
    OnBackorder,
}

/// Product collection
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Collection {
    pub id: Uuid,
    pub title: String,
    pub handle: String,
    pub description: Option<String>,
    pub seo_title: Option<String>,
    pub seo_description: Option<String>,
    pub sort_order: String, // manual, best-selling, created, etc.
    pub published_at: Option<DateTime<Utc>>,
    pub template_suffix: Option<String>,
    pub disjunctive: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub published_scope: String, // web, global
}

/// Order item download tracking
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct OrderItemDownload {
    pub id: Uuid,
    pub order_item_id: Uuid,
    pub customer_id: Option<Uuid>,
    pub download_token: String,
    pub download_count: i32,
    pub download_limit: Option<i32>,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// License key for digital products
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct LicenseKey {
    pub id: Uuid,
    pub product_id: Uuid,
    pub order_item_id: Option<Uuid>,
    pub customer_id: Option<Uuid>,
    pub license_key: String,
    pub is_used: bool,
    pub used_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Download response with URL and metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadResponse {
    /// The token download route, relative to the API root. The token is the
    /// credential; there is no separate signed URL.
    pub download_url: String,
    /// Storage path of the file, for the server to stream it. Internal:
    /// clients use the token route above, never a filesystem path.
    #[serde(skip)]
    pub storage_path: String,
    pub file_name: String,
    pub file_size: i64,
    /// The link's own expiry (None = no expiry), not a URL lifetime.
    pub expires_at: Option<DateTime<Utc>>,
    pub download_count: i32,
    pub download_limit: Option<i32>,
}

/// Product with bundle details
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductWithBundle {
    #[serde(flatten)]
    pub product: Product,
    pub components: Vec<BundleComponentWithProduct>,
}

/// Bundle component with full product details
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleComponentWithProduct {
    #[serde(flatten)]
    pub component: BundleComponent,
    pub product: Option<Product>,
}
