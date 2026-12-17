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

//! Cart API Routes
//!
//! Provides endpoints for shopping cart management including:
//! - Guest cart creation
//! - Customer cart retrieval
//! - Cart item management
//! - Cart merging
//! - Coupon application

use crate::middleware::{ClientIp, JwtAuth};
use crate::state::AppState;
use axum::{
    extract::{rejection::JsonRejection, Extension, Path, State},
    http::StatusCode,
    routing::{get, post, put},
    Json, Router,
};
use rcommerce_core::{
    models::{
        AddToCartInput, ApplyCouponInput, CartIdentifier, CartWithItems, UpdateCartItemInput,
        MAX_CART_LINE_QUANTITY,
    },
    services::cart_service::ProductDetails,
    Error,
};
use serde::Deserialize;

use uuid::Uuid;

/// Create a new guest cart
#[derive(Debug, Deserialize, Default)]
pub struct GuestCartRequest {
    /// Optional currency override (ISO code). Defaults to the store's
    /// configured `default_currency`.
    pub currency: Option<String>,
}

/// The body is optional: none, an empty one, `null` or anything unreadable gets
/// the store's currency
pub async fn create_guest_cart(
    State(state): State<AppState>,
    body: Result<Json<GuestCartRequest>, JsonRejection>,
) -> Result<Json<CartWithItems>, Error> {
    // Generate session token for guest cart
    let session_token = format!("sess_{}", Uuid::new_v4().to_string().replace("-", ""));

    let currency = body
        .ok()
        .and_then(|Json(b)| b.currency)
        .filter(|c| !c.trim().is_empty())
        .unwrap_or_else(|| state.default_currency.clone());
    let currency = currency
        .parse::<rcommerce_core::models::Currency>()
        .map(|c| c.to_string())
        .unwrap_or_else(|_| "USD".to_string());

    // Get or create cart via service
    let cart = state
        .cart_service
        .get_or_create_cart(CartIdentifier::Session(session_token.clone()), &currency)
        .await?;

    // Return cart with items (empty for new cart), including session_token so the
    // storefront can merge this guest cart after the customer logs in/register.
    let mut cart_with_items = state.cart_service.get_cart_with_items(cart.id).await?;
    cart_with_items.cart.session_token = Some(session_token);

    Ok(Json(cart_with_items))
}

/// Get or create customer cart
///
/// Requires authentication (mounted behind JWT auth); the customer is taken
/// from the verified token.
pub async fn get_customer_cart(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
) -> Result<Json<CartWithItems>, Error> {
    // Get or create cart for authenticated customer
    let cart = state
        .cart_service
        .get_or_create_cart(
            CartIdentifier::Customer(auth.customer_id),
            &state.default_currency,
        )
        .await?;

    // Return cart with items
    let cart_with_items = state.cart_service.get_cart_with_items(cart.id).await?;

    Ok(Json(cart_with_items))
}

pub(crate) async fn get_cart_for_request(
    state: &AppState,
    cart_id: Uuid,
    auth: Option<&JwtAuth>,
) -> Result<CartWithItems, Error> {
    let cart_with_items = state.cart_service.get_cart_with_items(cart_id).await?;
    if let Some(customer_id) = cart_with_items.cart.customer_id {
        if auth.map(|a| a.customer_id) != Some(customer_id) {
            return Err(Error::not_found("Cart not found"));
        }
    }
    Ok(cart_with_items)
}

/// Get cart by ID
pub async fn get_cart(
    State(state): State<AppState>,
    Extension(auth): Extension<Option<JwtAuth>>,
    Path(cart_id): Path<Uuid>,
) -> Result<Json<CartWithItems>, Error> {
    let cart_with_items = get_cart_for_request(&state, cart_id, auth.as_ref()).await?;
    Ok(Json(cart_with_items))
}

/// Request body for adding item to cart
#[derive(Debug, Deserialize)]
pub struct AddItemRequest {
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub quantity: i32,
}

/// Add item to cart
pub async fn add_item_to_cart(
    State(state): State<AppState>,
    Extension(auth): Extension<Option<JwtAuth>>,
    Extension(client_ip): Extension<ClientIp>,
    Path(cart_id): Path<Uuid>,
    Json(request): Json<AddItemRequest>,
) -> Result<Json<rcommerce_core::models::CartItem>, Error> {
    // Per-IP cart budget, on top of the general limiter and independent of
    // the cart: fresh guest carts must not reset it. Every add counts,
    // including refusals — this is what makes halving probes expensive.
    if !state
        .cart_rate_limiter
        .check_and_increment(client_ip.ip())
        .await
    {
        return Err(Error::HttpError(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many cart requests. Please try again later.".to_string(),
        ));
    }

    let cart_with_items = get_cart_for_request(&state, cart_id, auth.as_ref()).await?;

    // Validate quantity
    if request.quantity <= 0 {
        return Err(Error::validation("Quantity must be greater than 0"));
    }

    // Get product details
    let product_detail = state
        .product_service
        .get_product(request.product_id)
        .await?
        .ok_or_else(|| Error::not_found("Product not found"))?;
    // Inactive products are drafts: not for sale
    if !product_detail.product.is_active {
        return Err(Error::not_found("Product not found"));
    }

    // Per-line order cap, before any stock lookup: the accept/refuse boundary
    // sits at a fixed policy number, never at the on-hand level. The locked
    // cart mutation re-checks it authoritatively (existing line + increment).
    if request.quantity > MAX_CART_LINE_QUANTITY {
        return Err(Error::validation(format!(
            "You can order up to {} of '{}' at a time",
            MAX_CART_LINE_QUANTITY, product_detail.product.title
        )));
    }

    // Bundle products are expanded into their components.
    if product_detail.product.product_type == rcommerce_core::models::ProductType::Bundle {
        let components = state
            .bundle_service
            .get_bundle_components(request.product_id)
            .await?;

        if components.is_empty() {
            return Err(Error::validation(
                "This bundle has no components configured",
            ));
        }

        // The cap counts bundles ordered (existing parent line + this add),
        // not the component units they expand to.
        let existing_bundles = cart_with_items
            .items
            .iter()
            .filter(|item| item.product_id == request.product_id && item.variant_id.is_none())
            .try_fold(0_i32, |total, item| {
                total
                    .checked_add(item.quantity)
                    .ok_or_else(|| Error::validation("Quantity is too large"))
            })?;
        let requested_bundles = existing_bundles
            .checked_add(request.quantity)
            .ok_or_else(|| Error::validation("Quantity is too large"))?;
        if requested_bundles > MAX_CART_LINE_QUANTITY {
            return Err(Error::validation(format!(
                "You can order up to {} of '{}' at a time",
                MAX_CART_LINE_QUANTITY, product_detail.product.title
            )));
        }

        // Validate component stock availability.
        for component in &components {
            let component_product = component
                .product
                .as_ref()
                .ok_or_else(|| Error::validation("Bundle component product not found"))?;
            let existing = cart_with_items
                .items
                .iter()
                .filter(|item| item.product_id == component_product.id && item.variant_id.is_none())
                .try_fold(0_i32, |total, item| {
                    total
                        .checked_add(item.quantity)
                        .ok_or_else(|| Error::validation("Bundle component quantity is too large"))
                })?;
            let increment = component
                .component
                .quantity
                .checked_mul(request.quantity)
                .ok_or_else(|| Error::validation("Bundle component quantity is too large"))?;
            let required = existing
                .checked_add(increment)
                .ok_or_else(|| Error::validation("Bundle component quantity is too large"))?;
            let inventory = state
                .inventory_service
                .get_product_inventory(component_product.id)
                .await?;
            if inventory.total_available <= 0 {
                // Name what the customer ordered (the bundle), never the
                // short component: which component is low is a stock signal.
                return Err(Error::validation(format!(
                    "'{}' is out of stock",
                    product_detail.product.title
                )));
            }
            if required > inventory.total_available {
                return Err(Error::validation(format!(
                    "Not enough stock for '{}'",
                    product_detail.product.title
                )));
            }
        }

        let bundle_details = rcommerce_core::services::cart_service::BundleCartDetails {
            bundle_price: product_detail.product.price,
            original_price: product_detail
                .product
                .compare_at_price
                .unwrap_or(product_detail.product.price),
            sku: product_detail.product.sku.clone(),
            title: product_detail.product.title.clone(),
            image_url: product_detail.images.first().map(|i| i.src.clone()),
            requires_shipping: product_detail.product.requires_shipping,
            components: components
                .into_iter()
                .map(
                    |c| rcommerce_core::services::cart_service::BundleComponentDetails {
                        product_id: c.component.component_product_id,
                        quantity: c.component.quantity,
                        unit_price: c.product.as_ref().map(|p| p.price).unwrap_or_default(),
                        sku: c.product.as_ref().and_then(|p| p.sku.clone()),
                        title: c
                            .product
                            .as_ref()
                            .map(|p| p.title.clone())
                            .unwrap_or_else(|| "Bundle Component".to_string()),
                        image_url: None,
                        requires_shipping: c
                            .product
                            .as_ref()
                            .map(|p| p.requires_shipping)
                            .unwrap_or(true),
                    },
                )
                .collect(),
        };

        let items = state
            .cart_service
            .add_bundle_item(
                cart_id,
                request.product_id,
                request.quantity,
                bundle_details,
            )
            .await?;

        // Return the parent cart item (first item in the expanded list).
        return items
            .into_iter()
            .next()
            .map(Json)
            .ok_or_else(|| Error::validation("Failed to add bundle to cart"));
    }

    // Variable products only exist as variants: a missing variant_id (stale
    // cached storefront page, API client omitting the field) would silently
    // order the product with no option selection, so refuse it here.
    if request.variant_id.is_none()
        && product_detail.product.product_type == rcommerce_core::models::ProductType::Variable
    {
        return Err(Error::validation(
            "Please select an option before adding to cart",
        ));
    }

    // Determine the entity (product or variant) being added and validate stock.
    // Pack-size pricing (issue #49): quantity counts PACKS; the effective pack
    // size is the variant's when set, otherwise the product's (NULL inherits).
    let (target_product_id, _target_variant_id, _available_quantity, pack_size) =
        if let Some(variant_id) = request.variant_id {
            let variant = product_detail
                .variants
                .iter()
                .find(|v| v.id == variant_id)
                .ok_or_else(|| Error::not_found("Product variant not found"))?;
            (
                request.product_id,
                Some(variant_id),
                variant.inventory_quantity,
                rcommerce_core::models::effective_pack_size(
                    product_detail.product.pack_size,
                    variant.pack_size,
                ),
            )
        } else {
            (
                request.product_id,
                None,
                product_detail.product.inventory_quantity,
                product_detail.product.pack_size,
            )
        };

    // Cross-line cap: the same product+variant already in the cart counts
    // toward the limit, so adding 50 twice never reaches 100. Checked before
    // any stock lookup; the locked mutation re-checks authoritatively.
    let existing_quantity = cart_with_items
        .items
        .iter()
        .filter(|item| {
            item.product_id == target_product_id && item.variant_id == request.variant_id
        })
        .try_fold(0_i32, |total, item| {
            total
                .checked_add(item.quantity)
                .ok_or_else(|| Error::validation("Quantity is too large"))
        })?;
    let requested_total = existing_quantity
        .checked_add(request.quantity)
        .ok_or_else(|| Error::validation("Quantity is too large"))?;
    if requested_total > MAX_CART_LINE_QUANTITY {
        return Err(Error::validation(format!(
            "You can order up to {} of '{}' at a time",
            MAX_CART_LINE_QUANTITY, product_detail.product.title
        )));
    }

    // Check real-time inventory availability. When a variant is selected,
    // validate against that variant's stock only — never another variant's.
    let total_available = if let Some(variant_id) = request.variant_id {
        state
            .inventory_service
            .get_available_stock_for_product(request.product_id, Some(variant_id))
            .await?
    } else {
        state
            .inventory_service
            .get_product_inventory(target_product_id)
            .await?
            .total_available
    };

    if total_available <= 0 {
        return Err(Error::validation(format!(
            "'{}' is out of stock",
            product_detail.product.title
        )));
    }

    // Stock is counted in UNITS: convert the requested packs to units with
    // checked arithmetic (the authoritative check repeats inside the atomic
    // cart mutation; this pre-check only gives a friendlier early error).
    let requested_units = i64::from(requested_total)
        .checked_mul(i64::from(pack_size))
        .ok_or_else(|| Error::validation("Quantity is too large"))?;
    if requested_units > i64::from(total_available) {
        return Err(Error::validation(format!(
            "Not enough stock for '{}'",
            product_detail.product.title
        )));
    }

    // Build product details for cart service
    let product_details = if let Some(variant_id) = request.variant_id {
        // Find the variant
        let variant = product_detail
            .variants
            .iter()
            .find(|v| v.id == variant_id)
            .ok_or_else(|| Error::not_found("Product variant not found"))?;

        ProductDetails {
            // Per-PACK price: the server-stored unit price times the effective
            // pack size. Client-sent price/pack_size fields never reach here.
            unit_price: variant.price * rust_decimal::Decimal::from(pack_size),
            original_price: variant.compare_at_price.unwrap_or(variant.price)
                * rust_decimal::Decimal::from(pack_size),
            sku: variant.sku.clone(),
            title: product_detail.product.title.clone(),
            variant_title: Some(variant.title.clone()),
            image_url: product_detail.images.first().map(|i| i.src.clone()),
            requires_shipping: variant.requires_shipping,
            is_gift_card: false,
            pack_size,
        }
    } else {
        // Use product-level details
        ProductDetails {
            unit_price: product_detail.product.price * rust_decimal::Decimal::from(pack_size),
            original_price: product_detail
                .product
                .compare_at_price
                .unwrap_or(product_detail.product.price)
                * rust_decimal::Decimal::from(pack_size),
            sku: product_detail.product.sku.clone(),
            title: product_detail.product.title.clone(),
            variant_title: None,
            image_url: product_detail.images.first().map(|i| i.src.clone()),
            requires_shipping: product_detail.product.requires_shipping,
            is_gift_card: product_detail.product.product_type
                == rcommerce_core::models::ProductType::Digital,
            pack_size,
        }
    };

    // Create input for adding to cart
    let input = AddToCartInput {
        product_id: request.product_id,
        variant_id: request.variant_id,
        quantity: request.quantity,
        custom_attributes: None,
    };

    // Add item to cart via service
    let cart_item = state
        .cart_service
        .add_item(cart_id, input, product_details)
        .await?;

    Ok(Json(cart_item))
}

/// Request body for updating cart item
#[derive(Debug, Deserialize)]
pub struct UpdateItemRequest {
    pub quantity: i32,
}

/// Update cart item
pub async fn update_cart_item(
    State(state): State<AppState>,
    Extension(auth): Extension<Option<JwtAuth>>,
    Extension(client_ip): Extension<ClientIp>,
    Path((cart_id, item_id)): Path<(Uuid, Uuid)>,
    Json(request): Json<UpdateItemRequest>,
) -> Result<Json<rcommerce_core::models::CartItem>, Error> {
    // Same per-IP budget as add: probing by updating counts too.
    if !state
        .cart_rate_limiter
        .check_and_increment(client_ip.ip())
        .await
    {
        return Err(Error::HttpError(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many cart requests. Please try again later.".to_string(),
        ));
    }

    let cart_with_items = get_cart_for_request(&state, cart_id, auth.as_ref()).await?;

    // Validate quantity (0 is allowed - removes item)
    if request.quantity < 0 {
        return Err(Error::validation("Quantity cannot be negative"));
    }

    // Cap pre-check before the mutation's stock lookup; the locked mutation
    // re-checks authoritatively. An unknown item still gets the mutation's 404.
    if let Some(item) = cart_with_items.items.iter().find(|i| i.id == item_id) {
        if request.quantity > MAX_CART_LINE_QUANTITY {
            return Err(Error::validation(format!(
                "You can order up to {} of '{}' at a time",
                MAX_CART_LINE_QUANTITY, item.title
            )));
        }
    }

    // Create update input
    let input = UpdateCartItemInput {
        quantity: request.quantity,
        custom_attributes: None,
    };

    // Update item via service
    let cart_item = state
        .cart_service
        .update_item(cart_id, item_id, input)
        .await?;

    Ok(Json(cart_item))
}

/// Remove item from cart
pub async fn remove_cart_item(
    State(state): State<AppState>,
    Extension(auth): Extension<Option<JwtAuth>>,
    Path((cart_id, item_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, Error> {
    get_cart_for_request(&state, cart_id, auth.as_ref()).await?;

    // Remove item via service
    state.cart_service.remove_item(cart_id, item_id).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Clear all items from cart
pub async fn clear_cart(
    State(state): State<AppState>,
    Extension(auth): Extension<Option<JwtAuth>>,
    Path(cart_id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    get_cart_for_request(&state, cart_id, auth.as_ref()).await?;

    // Clear cart via service
    state.cart_service.clear_cart(cart_id).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Request body for merging carts
#[derive(Debug, Deserialize)]
pub struct MergeCartRequest {
    pub session_token: String,
}

/// Merge guest cart into customer cart
///
/// Requires authentication (mounted behind JWT auth).
pub async fn merge_carts(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Json(request): Json<MergeCartRequest>,
) -> Result<Json<CartWithItems>, Error> {
    // Merge carts via service
    let cart = state
        .cart_service
        .merge_carts(&request.session_token, auth.customer_id)
        .await?;

    // Return merged cart with items
    let cart_with_items = state.cart_service.get_cart_with_items(cart.id).await?;

    Ok(Json(cart_with_items))
}

/// Request body for applying coupon
#[derive(Debug, Deserialize)]
pub struct ApplyCouponRequest {
    pub coupon_code: String,
}

/// Apply coupon to cart
pub async fn apply_coupon(
    State(state): State<AppState>,
    Extension(auth): Extension<Option<JwtAuth>>,
    Path(cart_id): Path<Uuid>,
    Json(request): Json<ApplyCouponRequest>,
) -> Result<Json<CartWithItems>, Error> {
    get_cart_for_request(&state, cart_id, auth.as_ref()).await?;

    // Validate coupon code is not empty
    if request.coupon_code.trim().is_empty() {
        return Err(Error::validation("Coupon code is required"));
    }

    // Apply coupon via service
    let input = ApplyCouponInput {
        coupon_code: request.coupon_code.trim().to_uppercase(),
    };

    let cart = state.cart_service.apply_coupon(cart_id, input).await?;

    // Return cart with items
    let cart_with_items = state.cart_service.get_cart_with_items(cart.id).await?;

    Ok(Json(cart_with_items))
}

/// Remove coupon from cart
pub async fn remove_coupon(
    State(state): State<AppState>,
    Extension(auth): Extension<Option<JwtAuth>>,
    Path(cart_id): Path<Uuid>,
) -> Result<Json<CartWithItems>, Error> {
    get_cart_for_request(&state, cart_id, auth.as_ref()).await?;

    // Remove coupon via service
    let cart = state.cart_service.remove_coupon(cart_id).await?;

    // Return cart with items
    let cart_with_items = state.cart_service.get_cart_with_items(cart.id).await?;

    Ok(Json(cart_with_items))
}

/// Delete cart
pub async fn delete_cart(
    State(state): State<AppState>,
    Extension(auth): Extension<Option<JwtAuth>>,
    Path(cart_id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    get_cart_for_request(&state, cart_id, auth.as_ref()).await?;

    // Delete cart via service
    state.cart_service.delete_cart(cart_id).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Router for cart routes with optional customer authentication
pub fn public_router() -> Router<AppState> {
    Router::new()
        // Guest cart creation is always public
        .route("/carts/guest", post(create_guest_cart))
        // Guest carts are identified by UUID; customer carts require their owner
        .route("/carts/{cart_id}", get(get_cart).delete(delete_cart))
        .route(
            "/carts/{cart_id}/items",
            post(add_item_to_cart).delete(clear_cart),
        )
        .route(
            "/carts/{cart_id}/items/{item_id}",
            put(update_cart_item).delete(remove_cart_item),
        )
        .route(
            "/carts/{cart_id}/coupon",
            post(apply_coupon).delete(remove_coupon),
        )
}

/// Router for protected cart routes (auth required)
pub fn protected_router() -> Router<AppState> {
    Router::new()
        // Customer cart - requires auth
        .route("/carts/me", get(get_customer_cart))
        // Merge guest cart into the authenticated customer's cart
        .route("/carts/merge", post(merge_carts))
}

/// Router for cart routes (combines public and protected - used for backward compatibility)
pub fn router() -> Router<AppState> {
    // Note: This router is kept for backward compatibility
    // The server should use public_router() and protected_router() separately
    // with appropriate middleware
    public_router().merge(protected_router())
}
