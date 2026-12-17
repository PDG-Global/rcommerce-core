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

//! Cart Service
//!
//! Handles all cart-related business logic including bundle product expansion,
//! tax calculation, and checkout preparation.

use std::sync::Arc;

use chrono::{Duration, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::{
    models::{
        AddToCartInput, Address, ApplyCouponInput, Cart, CartIdentifier, CartItem, CartWithItems,
        UpdateCartItemInput, MAX_CART_LINE_QUANTITY,
    },
    repository::{CartRepository, CouponRepository, Database},
    services::{BundleService, CouponService},
    tax::{
        CustomerTaxInfo, TaxAddress, TaxContext, TaxService, TaxableItem, TransactionType, VatId,
    },
    Error, Result,
};

/// Cart service for managing shopping carts
pub struct CartService {
    cart_repo: Arc<dyn CartRepository>,
    coupon_repo: Arc<dyn CouponRepository>,
    coupon_service: Arc<CouponService>,
    tax_service: Option<Arc<dyn TaxService>>,
    bundle_service: Option<Arc<BundleService>>,
    db: Option<Database>,
}

impl CartService {
    /// Create a new cart service
    pub fn new(
        cart_repo: Arc<dyn CartRepository>,
        coupon_repo: Arc<dyn CouponRepository>,
        coupon_service: Arc<CouponService>,
    ) -> Self {
        Self {
            cart_repo,
            coupon_repo,
            coupon_service,
            tax_service: None,
            bundle_service: None,
            db: None,
        }
    }

    /// Create a new cart service with tax support
    pub fn with_tax_service(mut self, tax_service: Arc<dyn TaxService>) -> Self {
        self.tax_service = Some(tax_service);
        self
    }

    /// Create a new cart service with bundle support
    pub fn with_bundle_service(mut self, bundle_service: Arc<BundleService>) -> Self {
        self.bundle_service = Some(bundle_service);
        self
    }

    /// Create a new cart service with database access for transactional mutations
    pub fn with_database(mut self, db: Database) -> Self {
        self.db = Some(db);
        self
    }

    fn postgres_mutation(&self) -> Option<crate::services::cart_mutation::PostgresCartMutation> {
        self.db.clone().map(|db| {
            crate::services::cart_mutation::PostgresCartMutation::new(
                db,
                self.coupon_repo.clone(),
                self.coupon_service.clone(),
            )
        })
    }

    /// Get or create a cart for a customer or session
    pub async fn get_or_create_cart(
        &self,
        identifier: CartIdentifier,
        currency: &str,
    ) -> Result<Cart> {
        // Try to find existing cart
        let existing_cart = match &identifier {
            CartIdentifier::Customer(customer_id) => {
                self.cart_repo.find_active_by_customer(*customer_id).await?
            }
            CartIdentifier::Session(session_token) => {
                self.cart_repo.find_active_by_session(session_token).await?
            }
            CartIdentifier::CartId(cart_id) => self.cart_repo.find_by_id(*cart_id).await?,
        };

        if let Some(cart) = existing_cart {
            // Update expiration
            self.cart_repo
                .update_expiration(cart.id, Utc::now() + Duration::days(30))
                .await?;
            return Ok(cart);
        }

        // Create new cart
        let cart = self.create_cart(identifier, currency).await?;
        Ok(cart)
    }

    /// Create a new cart
    async fn create_cart(&self, identifier: CartIdentifier, currency: &str) -> Result<Cart> {
        let (customer_id, session_token) = match identifier {
            CartIdentifier::Customer(id) => (Some(id), None),
            CartIdentifier::Session(token) => (None, Some(token)),
            CartIdentifier::CartId(_) => (None, None),
        };

        let cart = Cart {
            id: Uuid::new_v4(),
            customer_id,
            session_token,
            currency: currency.parse().unwrap_or(crate::models::Currency::USD),
            subtotal: Decimal::ZERO,
            discount_total: Decimal::ZERO,
            tax_total: Decimal::ZERO,
            shipping_total: Decimal::ZERO,
            total: Decimal::ZERO,
            coupon_code: None,
            email: None,
            shipping_address_id: None,
            billing_address_id: None,
            shipping_method: None,
            notes: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            expires_at: Some(Utc::now() + Duration::days(30)),
            converted_to_order: false,
            order_id: None,
        };

        self.cart_repo.create(&cart).await?;
        Ok(cart)
    }

    /// Get cart with items
    pub async fn get_cart_with_items(&self, cart_id: Uuid) -> Result<CartWithItems> {
        let cart = self
            .cart_repo
            .find_by_id(cart_id)
            .await?
            .ok_or_else(|| Error::not_found("Cart not found"))?;

        let items = self.cart_repo.get_items(cart_id).await?;

        Ok(CartWithItems { cart, items })
    }

    /// Reprice every sellable cart line from CURRENT server-stored values
    /// (issue #49): per-pack price = stored unit price × effective pack size
    /// (variant's pack_size when set, else the product's; NULL inherits).
    /// Returns item_id -> effective pack size for the order-item snapshot.
    ///
    /// Never charge a different total silently: if any line's per-pack price
    /// differs from what the cart shows, the cart is refreshed to the current
    /// prices and a "prices changed" validation error is returned so the
    /// customer confirms the new total before paying. Bundle parents reprice
    /// at the bundle's stored price (pack size 1); $0 bundle component lines
    /// are untouched.
    pub async fn reprice_from_current_prices(
        &self,
        cart_id: Uuid,
    ) -> Result<std::collections::HashMap<Uuid, i32>> {
        let items = self.cart_repo.get_items(cart_id).await?;
        let Some(db) = &self.db else {
            // Mock-repository mode has no product store to reprice from;
            // legacy behavior (prices as added, pack size 1).
            return Ok(items.into_iter().map(|i| (i.id, 1)).collect());
        };

        let sellable: Vec<&CartItem> = items
            .iter()
            .filter(|i| {
                !i.custom_attributes
                    .as_ref()
                    .and_then(|a| a.get("is_bundle_component"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            })
            .collect();
        let product_ids: Vec<Uuid> = sellable.iter().map(|i| i.product_id).collect();
        let variant_ids: Vec<Uuid> = sellable.iter().filter_map(|i| i.variant_id).collect();

        // One query per table, not per line.
        let product_rows: Vec<(Uuid, Decimal, i32, String)> = sqlx::query_as(
            "SELECT id, price, pack_size, product_type::text FROM products WHERE id = ANY($1)",
        )
        .bind(&product_ids)
        .fetch_all(db.pool())
        .await?;
        let products: std::collections::HashMap<Uuid, (Decimal, i32, String)> = product_rows
            .into_iter()
            .map(|(id, price, pack, kind)| (id, (price, pack, kind)))
            .collect();
        let variant_rows: Vec<(Uuid, Uuid, Decimal, Option<i32>)> = sqlx::query_as(
            "SELECT id, product_id, price, pack_size FROM product_variants WHERE id = ANY($1)",
        )
        .bind(&variant_ids)
        .fetch_all(db.pool())
        .await?;
        let variants: std::collections::HashMap<Uuid, (Uuid, Decimal, Option<i32>)> = variant_rows
            .into_iter()
            .map(|(id, pid, price, pack)| (id, (pid, price, pack)))
            .collect();

        let mut pack_sizes = std::collections::HashMap::new();
        let mut changed = false;
        for item in &items {
            if item
                .custom_attributes
                .as_ref()
                .and_then(|a| a.get("is_bundle_component"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                pack_sizes.insert(item.id, 1);
                continue;
            }
            let (product_price, product_pack, kind) = products
                .get(&item.product_id)
                .ok_or_else(|| Error::not_found("Product not found"))?;
            let is_bundle_parent = item
                .custom_attributes
                .as_ref()
                .and_then(|a| a.get("is_bundle_parent"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || kind == "bundle";
            let (unit_price, pack_size) = if is_bundle_parent {
                (*product_price, 1)
            } else if let Some(variant_id) = item.variant_id {
                let (variant_product_id, variant_price, variant_pack) =
                    variants
                        .get(&variant_id)
                        .ok_or_else(|| Error::not_found("Product variant not found"))?;
                if *variant_product_id != item.product_id {
                    return Err(Error::not_found("Product variant not found"));
                }
                (
                    *variant_price,
                    crate::models::effective_pack_size(*product_pack, *variant_pack),
                )
            } else {
                (*product_price, *product_pack)
            };
            let per_pack_price = unit_price * Decimal::from(pack_size);
            if per_pack_price != item.unit_price {
                changed = true;
                // Refresh the line subtotal too: cart recalculation sums the
                // stored subtotals, it does not re-multiply unit_price.
                let line_subtotal = per_pack_price * Decimal::from(item.quantity);
                sqlx::query(
                    "UPDATE cart_items SET unit_price = $1, subtotal = $2, updated_at = NOW() WHERE id = $3",
                )
                .bind(per_pack_price)
                .bind(line_subtotal)
                .bind(item.id)
                .execute(db.pool())
                .await?;
            }
            pack_sizes.insert(item.id, pack_size);
        }

        if changed {
            self.recalculate_cart(cart_id).await?;
            return Err(Error::validation(
                "Prices have changed since items were added to your cart. \
                 Your cart has been updated with the current prices — \
                 please review the new total and check out again.",
            ));
        }
        Ok(pack_sizes)
    }

    /// Get product weights for cart items (product_id -> weight in kg)
    pub async fn get_product_weights(
        &self,
        product_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Decimal>> {
        use std::collections::HashMap;

        let db = self
            .db
            .as_ref()
            .ok_or_else(|| Error::internal("Database not available"))?;
        let mut weights = HashMap::new();

        for chunk in product_ids.chunks(100) {
            let rows: Vec<(Uuid, Option<Decimal>, Option<String>)> = sqlx::query_as(
                "SELECT id, weight, weight_unit::text AS weight_unit FROM products WHERE id = ANY($1)"
            )
            .bind(chunk)
            .fetch_all(db.pool())
            .await?;

            for (id, weight, weight_unit) in rows {
                if let Some(w) = weight {
                    // Convert to kg if needed
                    let weight_kg = match weight_unit.as_deref() {
                        Some("lb") => w * dec!(0.453592),
                        Some("oz") => w * dec!(0.0283495),
                        _ => w, // Assume kg
                    };
                    weights.insert(id, weight_kg);
                }
            }
        }

        Ok(weights)
    }

    /// Get selected variant weights for cart items (variant_id -> weight in kg)
    pub async fn get_variant_weights(
        &self,
        variant_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Decimal>> {
        use std::collections::HashMap;

        let db = self
            .db
            .as_ref()
            .ok_or_else(|| Error::internal("Database not available"))?;
        let mut weights = HashMap::new();

        for chunk in variant_ids.chunks(100) {
            let rows: Vec<(Uuid, Option<Decimal>, Option<String>)> = sqlx::query_as(
                "SELECT id, weight, weight_unit::text AS weight_unit FROM product_variants WHERE id = ANY($1)"
            )
            .bind(chunk)
            .fetch_all(db.pool())
            .await?;

            for (id, weight, weight_unit) in rows {
                if let Some(w) = weight {
                    let weight_kg = match weight_unit.as_deref() {
                        Some("lb") => w * dec!(0.453592),
                        Some("oz") => w * dec!(0.0283495),
                        _ => w,
                    };
                    weights.insert(id, weight_kg);
                }
            }
        }

        Ok(weights)
    }

    /// Total component weight (kg) for each bundle product in `parent_ids`:
    /// sum of component quantity x component product weight. Parents with no
    /// components (or only weightless ones) are absent from the map. Used to
    /// rate bundle parents that have no weight of their own (e.g. race packs).
    pub async fn get_bundle_component_weights(
        &self,
        parent_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Decimal>> {
        use std::collections::HashMap;

        let db = self
            .db
            .as_ref()
            .ok_or_else(|| Error::internal("Database not available"))?;
        let mut derived = HashMap::new();

        for chunk in parent_ids.chunks(100) {
            let rows: Vec<(Uuid, Decimal)> = sqlx::query_as(
                r#"
                SELECT bc.bundle_product_id,
                       SUM(bc.quantity * CASE p.weight_unit::text
                           WHEN 'lb' THEN p.weight * 0.453592
                           WHEN 'oz' THEN p.weight * 0.0283495
                           ELSE p.weight
                       END)
                FROM bundle_components bc
                JOIN products p ON bc.component_product_id = p.id
                WHERE bc.bundle_product_id = ANY($1)
                  AND bc.is_optional = false
                  AND p.weight IS NOT NULL
                GROUP BY bc.bundle_product_id
                "#,
            )
            .bind(chunk)
            .fetch_all(db.pool())
            .await?;

            for (parent_id, weight_kg) in rows {
                derived.insert(parent_id, weight_kg);
            }
        }

        Ok(derived)
    }

    /// Get product categories for cart items (product_id -> category_slug)
    pub async fn get_product_categories(
        &self,
        product_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, String>> {
        use std::collections::HashMap;

        let db = self
            .db
            .as_ref()
            .ok_or_else(|| Error::internal("Database not available"))?;
        let mut categories = HashMap::new();

        for chunk in product_ids.chunks(100) {
            let rows: Vec<(Uuid, String)> = sqlx::query_as(
                "SELECT pcr.product_id, c.slug FROM product_category_relations pcr JOIN product_categories c ON pcr.category_id = c.id WHERE pcr.product_id = ANY($1)"
            )
            .bind(chunk)
            .fetch_all(db.pool())
            .await?;

            for (product_id, slug) in rows {
                categories.insert(product_id, slug);
            }
        }

        Ok(categories)
    }

    /// Get cart with calculated totals including tax
    pub async fn get_cart_with_totals(
        &self,
        cart_id: Uuid,
        shipping_address: Option<&Address>,
        vat_id: Option<&str>,
    ) -> Result<CartWithTotals> {
        let cart_with_items = self.get_cart_with_items(cart_id).await?;
        let cart = cart_with_items.cart;
        let items = cart_with_items.items;

        // Calculate tax if address provided and tax service available
        let (tax_total, tax_breakdown) =
            if let (Some(address), Some(_tax_service)) = (shipping_address, &self.tax_service) {
                match self
                    .calculate_cart_tax(&cart, &items, address, vat_id)
                    .await
                {
                    Ok((tax, breakdown)) => (tax, Some(breakdown)),
                    Err(e) => {
                        warn!("Failed to calculate cart tax: {}", e);
                        (Decimal::ZERO, None)
                    }
                }
            } else {
                (Decimal::ZERO, None)
            };

        // Calculate totals
        let total = cart.subtotal - cart.discount_total + tax_total + cart.shipping_total;

        Ok(CartWithTotals {
            cart,
            items,
            tax_total,
            calculated_total: total,
            tax_breakdown,
        })
    }

    /// Add item to cart with product details
    /// Note: Product validation should be done by the caller (API layer)
    pub async fn add_item(
        &self,
        cart_id: Uuid,
        input: AddToCartInput,
        product_details: ProductDetails,
    ) -> Result<CartItem> {
        if let Some(mutation) = self.postgres_mutation() {
            return mutation.add_item(cart_id, input, product_details).await;
        }

        // Verify cart exists and is not converted
        let cart = self
            .cart_repo
            .find_by_id(cart_id)
            .await?
            .ok_or_else(|| Error::not_found("Cart not found"))?;

        if cart.converted_to_order {
            return Err(Error::validation(
                "Cart has already been converted to an order",
            ));
        }

        // Check if item already exists in cart
        if let Some(mut existing_item) = self
            .cart_repo
            .find_item(cart_id, input.product_id, input.variant_id)
            .await?
        {
            // Update quantity
            existing_item.quantity += input.quantity;
            existing_item.calculate_totals();
            self.cart_repo.update_item(&existing_item).await?;

            // Recalculate cart totals
            self.recalculate_cart(cart_id).await?;

            return Ok(existing_item);
        }

        // Create new cart item
        let mut item = CartItem {
            id: Uuid::new_v4(),
            cart_id,
            product_id: input.product_id,
            variant_id: input.variant_id,
            quantity: input.quantity,
            unit_price: product_details.unit_price,
            original_price: product_details.original_price,
            subtotal: Decimal::ZERO,
            discount_amount: Decimal::ZERO,
            total: Decimal::ZERO,
            sku: product_details.sku,
            title: product_details.title,
            variant_title: product_details.variant_title,
            image_url: product_details.image_url,
            requires_shipping: product_details.requires_shipping,
            is_gift_card: product_details.is_gift_card,
            custom_attributes: input.custom_attributes,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        item.calculate_totals();
        self.cart_repo.add_item(&item).await?;

        // Recalculate cart totals
        self.recalculate_cart(cart_id).await?;

        Ok(item)
    }

    /// Add a bundle product to cart (expands into components)
    pub async fn add_bundle_item(
        &self,
        cart_id: Uuid,
        bundle_product_id: Uuid,
        quantity: i32,
        bundle_details: BundleCartDetails,
    ) -> Result<Vec<CartItem>> {
        if let Some(mutation) = self.postgres_mutation() {
            return mutation
                .add_bundle_item(cart_id, bundle_product_id, quantity, bundle_details)
                .await;
        }

        // Verify cart exists and is not converted
        let cart = self
            .cart_repo
            .find_by_id(cart_id)
            .await?
            .ok_or_else(|| Error::not_found("Cart not found"))?;

        if cart.converted_to_order {
            return Err(Error::validation(
                "Cart has already been converted to an order",
            ));
        }

        let mut added_items = Vec::new();

        // Add the bundle parent item
        let mut parent_item = CartItem {
            id: Uuid::new_v4(),
            cart_id,
            product_id: bundle_product_id,
            variant_id: None,
            quantity,
            unit_price: bundle_details.bundle_price,
            original_price: bundle_details.original_price,
            subtotal: Decimal::ZERO,
            discount_amount: Decimal::ZERO,
            total: Decimal::ZERO,
            sku: bundle_details.sku,
            title: bundle_details.title,
            variant_title: Some("Bundle".to_string()),
            image_url: bundle_details.image_url,
            requires_shipping: bundle_details.requires_shipping,
            is_gift_card: false,
            custom_attributes: Some(serde_json::json!({
                "is_bundle_parent": true,
                "bundle_product_id": bundle_product_id.to_string(),
            })),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        parent_item.calculate_totals();
        self.cart_repo.add_item(&parent_item).await?;
        added_items.push(parent_item);

        // Add bundle component items
        for component in bundle_details.components {
            let mut item = CartItem {
                id: Uuid::new_v4(),
                cart_id,
                product_id: component.product_id,
                variant_id: None,
                quantity: component.quantity * quantity,
                unit_price: component.unit_price,
                original_price: component.unit_price,
                subtotal: Decimal::ZERO,
                discount_amount: Decimal::ZERO,
                total: Decimal::ZERO,
                sku: component.sku,
                title: component.title,
                variant_title: Some(format!("Bundle Component ({}x)", component.quantity)),
                image_url: component.image_url,
                requires_shipping: component.requires_shipping,
                is_gift_card: false,
                custom_attributes: Some(serde_json::json!({
                    "bundle_parent_id": bundle_product_id.to_string(),
                    "is_bundle_component": true
                })),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };

            item.calculate_totals();
            self.cart_repo.add_item(&item).await?;
            added_items.push(item);
        }

        // Recalculate cart totals
        self.recalculate_cart(cart_id).await?;

        Ok(added_items)
    }

    /// Update cart item quantity
    pub async fn update_item(
        &self,
        cart_id: Uuid,
        item_id: Uuid,
        input: UpdateCartItemInput,
    ) -> Result<CartItem> {
        if let Some(mutation) = self.postgres_mutation() {
            return mutation.update_item(cart_id, item_id, input).await;
        }

        let mut item = self
            .cart_repo
            .find_item_by_id(item_id)
            .await?
            .ok_or_else(|| Error::not_found("Cart item not found"))?;

        if item.cart_id != cart_id {
            return Err(Error::validation("Item does not belong to cart"));
        }

        if input.quantity == 0 {
            // Remove item
            self.cart_repo.remove_item(item_id).await?;
            self.recalculate_cart(cart_id).await?;
            Ok(item)
        } else {
            item.quantity = input.quantity;
            item.custom_attributes = input.custom_attributes;
            item.calculate_totals();
            self.cart_repo.update_item(&item).await?;
            self.recalculate_cart(cart_id).await?;
            Ok(item)
        }
    }

    /// Remove item from cart
    pub async fn remove_item(&self, cart_id: Uuid, item_id: Uuid) -> Result<()> {
        if let Some(mutation) = self.postgres_mutation() {
            return mutation.remove_item(cart_id, item_id).await;
        }

        let item = self
            .cart_repo
            .find_item_by_id(item_id)
            .await?
            .ok_or_else(|| Error::not_found("Cart item not found"))?;

        if item.cart_id != cart_id {
            return Err(Error::validation("Item does not belong to cart"));
        }

        self.cart_repo.remove_item(item_id).await?;
        self.recalculate_cart(cart_id).await?;
        Ok(())
    }

    /// Apply coupon to cart
    pub async fn apply_coupon(&self, cart_id: Uuid, input: ApplyCouponInput) -> Result<Cart> {
        let cart = self
            .cart_repo
            .find_by_id(cart_id)
            .await?
            .ok_or_else(|| Error::not_found("Cart not found"))?;

        if cart.converted_to_order {
            return Err(Error::validation(
                "Cart has already been converted to an order",
            ));
        }

        // Validate coupon
        let validation = self
            .coupon_service
            .validate_coupon(&input.coupon_code, cart_id)
            .await?;

        if !validation.is_valid() {
            return Err(Error::validation(
                validation
                    .error_message()
                    .unwrap_or_else(|| "Invalid coupon".to_string()),
            ));
        }

        if let Some(db) = &self.db {
            sqlx::query("UPDATE carts SET coupon_code = $2, updated_at = NOW() WHERE id = $1")
                .bind(cart_id)
                .bind(&input.coupon_code)
                .execute(db.pool())
                .await?;
        } else {
            let mut updated_cart = cart;
            updated_cart.coupon_code = Some(input.coupon_code);
            self.cart_repo.update(&updated_cart).await?;
        }

        // Recalculate with discount
        self.recalculate_cart(cart_id).await?;

        // Get updated cart
        self.cart_repo
            .find_by_id(cart_id)
            .await?
            .ok_or_else(|| Error::not_found("Cart not found"))
    }

    /// Remove coupon from cart
    pub async fn remove_coupon(&self, cart_id: Uuid) -> Result<Cart> {
        if let Some(db) = &self.db {
            sqlx::query("UPDATE carts SET coupon_code = NULL, updated_at = NOW() WHERE id = $1")
                .bind(cart_id)
                .execute(db.pool())
                .await?;
        } else {
            let mut cart = self
                .cart_repo
                .find_by_id(cart_id)
                .await?
                .ok_or_else(|| Error::not_found("Cart not found"))?;
            cart.coupon_code = None;
            self.cart_repo.update(&cart).await?;
        }

        // Recalculate without discount
        self.recalculate_cart(cart_id).await?;

        // Get updated cart
        self.cart_repo
            .find_by_id(cart_id)
            .await?
            .ok_or_else(|| Error::not_found("Cart not found"))
    }

    /// Set shipping address for cart
    pub async fn set_shipping_address(&self, cart_id: Uuid, address_id: Uuid) -> Result<Cart> {
        if let Some(db) = &self.db {
            sqlx::query(
                "UPDATE carts SET shipping_address_id = $2, updated_at = NOW() WHERE id = $1",
            )
            .bind(cart_id)
            .bind(address_id)
            .execute(db.pool())
            .await?;
        } else {
            let mut cart = self
                .cart_repo
                .find_by_id(cart_id)
                .await?
                .ok_or_else(|| Error::not_found("Cart not found"))?;
            cart.shipping_address_id = Some(address_id);
            cart.updated_at = Utc::now();
            self.cart_repo.update(&cart).await?;
        }

        // Recalculate to update tax
        self.recalculate_cart(cart_id).await?;

        self.cart_repo
            .find_by_id(cart_id)
            .await?
            .ok_or_else(|| Error::not_found("Cart not found"))
    }

    /// Set shipping method for cart
    pub async fn set_shipping_method(
        &self,
        cart_id: Uuid,
        method: String,
        cost: Decimal,
    ) -> Result<Cart> {
        if let Some(db) = &self.db {
            sqlx::query(
                "UPDATE carts SET shipping_method = $2, shipping_total = $3, updated_at = NOW() WHERE id = $1",
            )
            .bind(cart_id)
            .bind(&method)
            .bind(cost)
            .execute(db.pool())
            .await?;
        } else {
            let mut cart = self
                .cart_repo
                .find_by_id(cart_id)
                .await?
                .ok_or_else(|| Error::not_found("Cart not found"))?;
            cart.shipping_method = Some(method);
            cart.shipping_total = cost;
            cart.updated_at = Utc::now();
            self.cart_repo.update(&cart).await?;
        }

        // Recalculate totals
        self.recalculate_cart(cart_id).await?;

        self.cart_repo
            .find_by_id(cart_id)
            .await?
            .ok_or_else(|| Error::not_found("Cart not found"))
    }

    /// Mark cart as converted to order
    pub async fn mark_converted(&self, cart_id: Uuid, order_id: Option<Uuid>) -> Result<()> {
        self.cart_repo.mark_converted(cart_id, order_id).await?;
        Ok(())
    }

    /// Recalculate cart totals
    async fn recalculate_cart(&self, cart_id: Uuid) -> Result<()> {
        if let Some(mutation) = self.postgres_mutation() {
            return mutation.recalculate_cart(cart_id).await;
        }

        let items = self.cart_repo.get_items(cart_id).await?;
        let mut cart = self
            .cart_repo
            .find_by_id(cart_id)
            .await?
            .ok_or_else(|| Error::not_found("Cart not found"))?;

        // Calculate subtotals (only count parent items, not bundle components)
        cart.subtotal = items
            .iter()
            .filter(|i| !self.is_bundle_component(i))
            .map(|i| i.subtotal)
            .sum();

        // Calculate discount if coupon applied
        cart.discount_total = if let Some(ref coupon_code) = cart.coupon_code {
            if let Ok(Some(coupon)) = self.coupon_repo.find_by_code(coupon_code).await {
                self.coupon_service
                    .calculate_discount(&coupon, cart.subtotal, &items)
                    .await?
            } else {
                Decimal::ZERO
            }
        } else {
            Decimal::ZERO
        };

        // Apply discount to items proportionally (only to parent items)
        let parent_items: Vec<_> = items
            .iter()
            .filter(|i| !self.is_bundle_component(i))
            .cloned()
            .collect();
        for mut item in parent_items {
            let item_ratio = if cart.subtotal > Decimal::ZERO {
                item.subtotal / cart.subtotal
            } else {
                Decimal::ZERO
            };
            item.discount_amount = (cart.discount_total * item_ratio).round_dp(2);
            item.total = item.subtotal - item.discount_amount;
            self.cart_repo.update_item(&item).await?;
        }

        // Calculate tax if we have shipping address and tax service
        cart.tax_total = if let (Some(_address_id), Some(_tax_service)) =
            (cart.shipping_address_id, &self.tax_service)
        {
            // TODO: Fetch address and calculate tax
            // For now, tax will be calculated on-demand via get_cart_with_totals
            Decimal::ZERO
        } else {
            Decimal::ZERO
        };

        // Calculate final total
        cart.total = cart.subtotal - cart.discount_total + cart.tax_total + cart.shipping_total;
        cart.updated_at = Utc::now();

        self.cart_repo.update(&cart).await?;
        Ok(())
    }

    /// Calculate tax for cart items
    async fn calculate_cart_tax(
        &self,
        cart: &Cart,
        items: &[CartItem],
        shipping_address: &Address,
        vat_id: Option<&str>,
    ) -> Result<(Decimal, Vec<TaxBreakdownItem>)> {
        let tax_service = self
            .tax_service
            .as_ref()
            .ok_or_else(|| Error::not_implemented("Tax service not configured"))?;

        // Convert cart items to taxable items
        let taxable_items: Vec<TaxableItem> = items
            .iter()
            .filter(|i| !self.is_bundle_component(i))
            .map(|item| TaxableItem {
                id: item.id,
                product_id: item.product_id,
                quantity: item.quantity,
                unit_price: item.unit_price,
                total_price: item.total,
                tax_category_id: None, // TODO: Get from product
                is_digital: false,     // TODO: Get from product
                title: item.title.clone(),
                sku: item.sku.clone(),
            })
            .collect();

        // Build tax context
        let tax_context = TaxContext {
            customer: CustomerTaxInfo {
                customer_id: cart.customer_id,
                is_tax_exempt: false, // TODO: Check customer exemptions
                vat_id: vat_id.and_then(|v| VatId::parse(v).ok()),
                exemptions: vec![],
            },
            shipping_address: address_to_tax_address(shipping_address),
            billing_address: address_to_tax_address(shipping_address), // Use shipping as billing for now
            currency: cart.currency,
            transaction_type: if vat_id.is_some() {
                TransactionType::B2B
            } else {
                TransactionType::B2C
            },
        };

        // Calculate tax
        let calculation = tax_service
            .calculate_tax(&taxable_items, &tax_context)
            .await?;

        let total_tax: Decimal = calculation.line_items.iter().map(|li| li.tax_amount).sum();

        // Convert to breakdown items
        let breakdown: Vec<TaxBreakdownItem> = calculation
            .tax_breakdown
            .iter()
            .map(|tb| TaxBreakdownItem {
                tax_zone_name: tb.tax_zone_name.clone(),
                tax_rate_name: tb.tax_rate_name.clone(),
                rate: tb.rate,
                taxable_amount: tb.taxable_amount,
                tax_amount: tb.tax_amount,
            })
            .collect();

        debug!(
            "Cart tax calculated: total_tax={}, breakdown_items={}",
            total_tax,
            breakdown.len()
        );

        Ok((total_tax, breakdown))
    }

    /// Check if a cart item is a bundle component
    fn is_bundle_component(&self, item: &CartItem) -> bool {
        item.custom_attributes
            .as_ref()
            .and_then(|attrs| attrs.get("is_bundle_component"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    /// Merge guest cart into customer cart
    pub async fn merge_carts(&self, session_token: &str, customer_id: Uuid) -> Result<Cart> {
        let guest_cart = self.cart_repo.find_active_by_session(session_token).await?;

        let customer_cart = self.cart_repo.find_active_by_customer(customer_id).await?;

        match (guest_cart, customer_cart) {
            (Some(guest), Some(customer)) => {
                // Merge guest lines into the customer cart under the per-line
                // cap: matching lines combine (clamped at the cap), bundle
                // children regenerate from the merged parent, no duplicate
                // lines. Repeated merges can never accumulate past the cap.
                if let Some(mutation) = self.postgres_mutation() {
                    mutation.merge_items(guest.id, customer.id).await?;
                } else {
                    self.merge_items_legacy(guest.id, customer.id).await?;
                }

                // Mark guest cart as converted
                self.cart_repo.mark_converted(guest.id, None).await?;

                // Apply coupon from guest cart if customer cart doesn't have one
                if guest.coupon_code.is_some() && customer.coupon_code.is_none() {
                    if let Some(coupon_code) = guest.coupon_code {
                        let _ = self
                            .apply_coupon(customer.id, ApplyCouponInput { coupon_code })
                            .await;
                    }
                }

                self.recalculate_cart(customer.id).await?;

                self.cart_repo
                    .find_by_id(customer.id)
                    .await?
                    .ok_or_else(|| Error::not_found("Cart not found"))
            }
            (Some(guest), None) => {
                // Transfer guest cart to customer
                self.cart_repo
                    .assign_customer(guest.id, customer_id)
                    .await?;

                self.cart_repo
                    .find_by_id(guest.id)
                    .await?
                    .ok_or_else(|| Error::not_found("Cart not found"))
            }
            (None, Some(customer)) => Ok(customer),
            (None, None) => {
                // Create new cart for customer
                self.get_or_create_cart(CartIdentifier::Customer(customer_id), "USD")
                    .await
            }
        }
    }

    /// In-memory-repository version of the capped merge: same semantics as
    /// PostgresCartMutation::merge_items (combine matching lines clamped at
    /// the cap, regenerate bundle children from the merged parent, refuse
    /// bundle conflicts), without row locks.
    async fn merge_items_legacy(&self, from_cart_id: Uuid, to_cart_id: Uuid) -> Result<()> {
        fn flag(item: &CartItem, key: &str) -> bool {
            item.custom_attributes
                .as_ref()
                .and_then(|a| a.get(key))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        }
        fn meta_id(item: &CartItem, key: &str) -> Option<Uuid> {
            item.custom_attributes
                .as_ref()
                .and_then(|a| a.get(key))
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
        }

        let guest_items = self.cart_repo.get_items(from_cart_id).await?;
        let items = self.cart_repo.get_items(to_cart_id).await?;

        for guest in &guest_items {
            if guest.quantity <= 0 || flag(guest, "is_bundle_component") {
                continue;
            }
            if flag(guest, "is_bundle_parent") {
                let bundle_id = meta_id(guest, "bundle_product_id")
                    .ok_or_else(|| Error::internal("Bundle parent metadata is missing"))?;
                let parent = items
                    .iter()
                    .find(|i| i.product_id == guest.product_id && i.variant_id.is_none());
                if let Some(p) = parent {
                    if !flag(p, "is_bundle_parent")
                        || meta_id(p, "bundle_product_id") != Some(bundle_id)
                    {
                        return Err(Error::validation(
                            "The bundle conflicts with an existing cart item",
                        ));
                    }
                    if p.quantity <= 0 {
                        return Err(Error::internal("Bundle parent has an invalid quantity"));
                    }
                }
                let merged = parent
                    .map_or(0, |p| p.quantity)
                    .checked_add(guest.quantity)
                    .ok_or_else(|| Error::validation("Quantity is too large"))?
                    .min(MAX_CART_LINE_QUANTITY);

                let mut multipliers: Vec<(Uuid, i32, &CartItem)> = Vec::new();
                for child in items.iter().filter(|c| {
                    flag(c, "is_bundle_component")
                        && meta_id(c, "bundle_parent_id") == Some(bundle_id)
                }) {
                    let pq = parent.map_or(guest.quantity, |p| p.quantity);
                    if child.quantity % pq != 0 {
                        return Err(Error::internal("Bundle component quantity is inconsistent"));
                    }
                    multipliers.push((child.product_id, child.quantity / pq, child));
                }
                let guest_only: Vec<&CartItem> = guest_items
                    .iter()
                    .filter(|c| {
                        flag(c, "is_bundle_component")
                            && meta_id(c, "bundle_parent_id") == Some(bundle_id)
                            && !multipliers.iter().any(|(id, _, _)| *id == c.product_id)
                    })
                    .collect();
                for child in guest_only {
                    if child.quantity % guest.quantity != 0 {
                        return Err(Error::internal("Bundle component quantity is inconsistent"));
                    }
                    multipliers.push((child.product_id, child.quantity / guest.quantity, child));
                }

                if let Some(p) = parent {
                    let mut p = p.clone();
                    p.quantity = merged;
                    p.calculate_totals();
                    self.cart_repo.update_item(&p).await?;
                } else {
                    let mut p = guest.clone();
                    p.id = Uuid::new_v4();
                    p.cart_id = to_cart_id;
                    p.quantity = merged;
                    p.calculate_totals();
                    self.cart_repo.add_item(&p).await?;
                }
                for (product_id, multiplier, source) in multipliers {
                    let requested = multiplier.checked_mul(merged).ok_or_else(|| {
                        Error::validation("Bundle component quantity is too large")
                    })?;
                    let existing = items
                        .iter()
                        .find(|i| i.product_id == product_id && i.variant_id.is_none());
                    if let Some(e) = existing {
                        if !flag(e, "is_bundle_component")
                            || meta_id(e, "bundle_parent_id") != Some(bundle_id)
                        {
                            return Err(Error::validation(
                                "A bundle component conflicts with an existing cart item",
                            ));
                        }
                        let mut e = e.clone();
                        e.quantity = requested;
                        e.calculate_totals();
                        self.cart_repo.update_item(&e).await?;
                    } else {
                        let mut c = source.clone();
                        c.id = Uuid::new_v4();
                        c.cart_id = to_cart_id;
                        c.quantity = requested;
                        c.calculate_totals();
                        self.cart_repo.add_item(&c).await?;
                    }
                }
            } else {
                let existing = items
                    .iter()
                    .find(|i| i.product_id == guest.product_id && i.variant_id == guest.variant_id);
                if let Some(e) = existing {
                    if flag(e, "is_bundle_parent") || flag(e, "is_bundle_component") {
                        return Err(Error::validation(
                            "This product already belongs to a bundle in the cart",
                        ));
                    }
                }
                let merged = existing
                    .map_or(0, |e| e.quantity)
                    .checked_add(guest.quantity)
                    .ok_or_else(|| Error::validation("Quantity is too large"))?
                    .min(MAX_CART_LINE_QUANTITY);
                if let Some(e) = existing {
                    let mut e = e.clone();
                    e.quantity = merged;
                    e.calculate_totals();
                    self.cart_repo.update_item(&e).await?;
                } else {
                    let mut n = guest.clone();
                    n.id = Uuid::new_v4();
                    n.cart_id = to_cart_id;
                    n.quantity = merged;
                    n.calculate_totals();
                    self.cart_repo.add_item(&n).await?;
                }
            }
        }
        Ok(())
    }

    /// Clear cart (remove all items)
    pub async fn clear_cart(&self, cart_id: Uuid) -> Result<()> {
        if let Some(mutation) = self.postgres_mutation() {
            return mutation.clear_cart(cart_id).await;
        }

        self.cart_repo.clear_items(cart_id).await?;
        self.recalculate_cart(cart_id).await?;
        Ok(())
    }

    /// Delete cart
    pub async fn delete_cart(&self, cart_id: Uuid) -> Result<()> {
        self.cart_repo.delete(cart_id).await?;
        Ok(())
    }
}

/// Product details needed to add item to cart
#[derive(Debug, Clone)]
pub struct ProductDetails {
    pub unit_price: Decimal,
    pub original_price: Decimal,
    pub sku: Option<String>,
    pub title: String,
    pub variant_title: Option<String>,
    pub image_url: Option<String>,
    pub requires_shipping: bool,
    pub is_gift_card: bool,
    /// Effective pack size (units per pack) for this line. `unit_price` is
    /// already per-pack; stock checks convert packs to units with this.
    pub pack_size: i32,
}

/// Bundle component details for cart
#[derive(Debug, Clone)]
pub struct BundleComponentDetails {
    pub product_id: Uuid,
    pub quantity: i32,
    pub unit_price: Decimal,
    pub sku: Option<String>,
    pub title: String,
    pub image_url: Option<String>,
    pub requires_shipping: bool,
}

/// Bundle details for adding to cart
#[derive(Debug, Clone)]
pub struct BundleCartDetails {
    pub bundle_price: Decimal,
    pub original_price: Decimal,
    pub sku: Option<String>,
    pub title: String,
    pub image_url: Option<String>,
    pub requires_shipping: bool,
    pub components: Vec<BundleComponentDetails>,
}

/// Cart with calculated totals
#[derive(Debug, Clone)]
pub struct CartWithTotals {
    pub cart: Cart,
    pub items: Vec<CartItem>,
    pub tax_total: Decimal,
    pub calculated_total: Decimal,
    pub tax_breakdown: Option<Vec<TaxBreakdownItem>>,
}

/// Tax breakdown item
#[derive(Debug, Clone)]
pub struct TaxBreakdownItem {
    pub tax_zone_name: String,
    pub tax_rate_name: String,
    pub rate: Decimal,
    pub taxable_amount: Decimal,
    pub tax_amount: Decimal,
}

/// Convert Address to TaxAddress
fn address_to_tax_address(address: &Address) -> TaxAddress {
    TaxAddress {
        country_code: address.country.clone(),
        region_code: address.state.clone(),
        postal_code: Some(address.zip.clone()),
        city: Some(address.city.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_address_conversion() {
        let address = Address {
            id: Uuid::new_v4(),
            customer_id: Uuid::new_v4(),
            first_name: "John".to_string(),
            last_name: "Doe".to_string(),
            company: None,
            phone: None,
            address1: "123 Main St".to_string(),
            address2: None,
            city: "Berlin".to_string(),
            state: Some("BE".to_string()),
            country: "DE".to_string(),
            zip: "10115".to_string(),
            is_default_shipping: true,
            is_default_billing: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        let tax_addr = address_to_tax_address(&address);
        assert_eq!(tax_addr.country_code, "DE");
        assert_eq!(tax_addr.region_code, Some("BE".to_string()));
        assert_eq!(tax_addr.postal_code, Some("10115".to_string()));
    }
}
