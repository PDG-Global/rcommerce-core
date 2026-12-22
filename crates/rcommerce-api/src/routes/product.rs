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

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post, put},
    Extension, Json, Router,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::middleware::JwtAuth;
use crate::state::AppState;
use std::collections::HashMap;

use rcommerce_core::models::{
    CreateProductRequest, Product, ProductCategory, UpdateProductRequest,
};
use rcommerce_core::repository::{CategoryRepository, PostgresCategoryRepository};
use rcommerce_core::services::product_service::ProductList;
use rcommerce_core::services::{PaginationInfo, PaginationParams};
use rcommerce_core::Error;

/// List products from database
pub async fn list_products(
    State(state): State<AppState>,
    Query(params): Query<ListProductsParams>,
    // Set by optional_auth_middleware; absent (anonymous) when a router mounts
    // this route without it. Admins keep exact counts in the listing, like
    // the detail view; everyone else gets the in-stock flag only.
    auth: Option<Extension<Option<JwtAuth>>>,
) -> Result<Json<serde_json::Value>, Error> {
    let is_admin = cost_price_visible(auth.and_then(|Extension(auth)| auth).as_ref());
    let category_filter = if let Some(category_slug) = params.category.as_deref() {
        let cat_repo = PostgresCategoryRepository::new(state.db.pool().clone());
        match cat_repo.get_by_slug(category_slug).await {
            Ok(Some(cat)) => Some(cat.id),
            Ok(None) => return Ok(Json(empty_product_list())),
            Err(e) => {
                tracing::error!("Failed to lookup category {}: {}", category_slug, e);
                return Ok(Json(empty_product_list()));
            }
        }
    } else {
        None
    };

    // Storefront compatibility: page < 1 keeps its long-standing tolerant
    // page-1 fallback here, and per_page < 1 keeps its old clamp to 1
    // (every other list 400s). The guard still applies to offset overflow.
    // Making products consistent with the 400 answer is a storefront-facing
    // change parked for Jeremy.
    let (page, per_page, _offset) = crate::routes::checked_pagination(
        params.page.filter(|p| *p >= 1),
        params.per_page.map(|n| n.max(1)),
        20,
        100,
    )?;
    let pagination = PaginationParams { page, per_page };
    let filter = rcommerce_core::models::ProductFilter {
        status: Some(rcommerce_core::models::ProductStatus::Active),
        category_id: category_filter,
        query: params
            .q
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| q.to_string()),
        ..Default::default()
    };
    let product_list = match state
        .product_service
        .list_products(Some(filter), pagination)
        .await
    {
        Ok(list) => list,
        Err(e) => {
            tracing::error!("Failed to list products: {}", e);
            return Ok(Json(empty_product_list()));
        }
    };

    let cards = ProductCards::load(&state, &product_list.products, is_admin).await;
    let products = cards.into_cards(product_list.products);
    Ok(Json(product_list_json(products, &product_list.pagination)))
}

/// Response of a product listing
fn product_list_json(
    products: Vec<serde_json::Value>,
    pagination: &PaginationInfo,
) -> serde_json::Value {
    serde_json::json!({
        "products": products,
        "meta": {
            "total": pagination.total,
            "page": pagination.page,
            "per_page": pagination.per_page,
            "total_pages": pagination.total_pages
        }
    })
}

/// Response of a listing that matches nothing (or failed)
fn empty_product_list() -> serde_json::Value {
    let pagination = PaginationInfo {
        page: 1,
        per_page: 20,
        total: 0,
        total_pages: 0,
    };
    product_list_json(Vec::new(), &pagination)
}

/// Card data for one page of products. First images, categories, review
/// aggregates and bundle purchasability are one query each for the whole
/// page, run concurrently (the images and categories used to cost two
/// queries per product). A failing lookup leaves its fields empty, as before.
struct ProductCards {
    images: HashMap<Uuid, String>,
    categories: HashMap<Uuid, Vec<serde_json::Value>>,
    reviews: HashMap<Uuid, (f64, i64)>,
    bundle_purchasable: HashMap<Uuid, bool>,
    /// Sellable units per (product, variant) from inventory_levels — the
    /// cart's source. Public cards expose only the in-stock flag, never a count.
    stock: HashMap<(Uuid, Option<Uuid>), i32>,
    /// Staff-only: exact counts in the listing (same rule as the detail view).
    is_admin: bool,
    /// Staff-only derived bundle counts (legacy counters, like admin detail).
    bundle_counts: HashMap<Uuid, i32>,
}

impl ProductCards {
    async fn load(state: &AppState, products: &[Product], is_admin: bool) -> Self {
        let ids: Vec<Uuid> = products.iter().map(|p| p.id).collect();
        let cat_repo = PostgresCategoryRepository::new(state.db.pool().clone());
        let bundle_ids: Vec<Uuid> = products
            .iter()
            .filter(|p| matches!(p.product_type, rcommerce_core::models::ProductType::Bundle))
            .map(|p| p.id)
            .collect();
        let (images, categories, reviews, bundle_purchasable, stock, bundle_counts) = tokio::join!(
            state.product_service.repository.find_first_images(&ids),
            cat_repo.categories_for_products(&ids),
            review_aggregates(state, &ids),
            bundle_purchasable(state, products),
            state.inventory_service.available_stock_many(&ids),
            async {
                if is_admin {
                    state.bundle_service.available_stock_many(&bundle_ids).await
                } else {
                    Ok(HashMap::new())
                }
            },
        );
        Self {
            images: or_empty(images, "product images"),
            categories: category_refs(or_empty(categories, "product categories")),
            reviews: or_empty(reviews, "review aggregates"),
            bundle_purchasable: or_empty(bundle_purchasable, "bundle purchasability"),
            stock: stock.unwrap_or_else(|e| {
                tracing::error!("Failed to load availability: {}", e);
                HashMap::new()
            }),
            is_admin,
            bundle_counts: bundle_counts.unwrap_or_else(|e| {
                tracing::error!("Failed to load bundle stock: {}", e);
                HashMap::new()
            }),
        }
    }

    /// The listing cards of a page of products, in order
    fn into_cards(mut self, products: Vec<Product>) -> Vec<serde_json::Value> {
        products.into_iter().map(|p| self.card(p)).collect()
    }

    /// The listing card of one product
    fn card(&mut self, p: Product) -> serde_json::Value {
        let categories = self.categories.remove(&p.id).unwrap_or_default();
        let (average_rating, review_count) = self.reviews.get(&p.id).copied().unwrap_or((0.0, 0));
        let in_stock =
            product_in_stock(p.id, p.product_type, &self.bundle_purchasable, &self.stock);
        let mut card = serde_json::json!({
            "id": p.id,
            "title": p.title,
            "slug": p.slug,
            "sku": p.sku,
            "price": p.price,
            "currency": p.currency,
            "description": p.description,
            "seo_description": p.seo_description,
            "is_active": p.is_active,
            "product_type": format!("{:?}", p.product_type).to_lowercase(),
            "in_stock": in_stock,
            "image": self.images.get(&p.id),
            "categories": categories,
            "average_rating": average_rating,
            "review_count": review_count,
            "created_at": p.created_at
        });
        if self.is_admin {
            // Staff keep exact counts (same rule as cost_price / admin detail):
            // bundles show the derived count, everything else the stored one.
            let count = if matches!(p.product_type, rcommerce_core::models::ProductType::Bundle) {
                self.bundle_counts
                    .get(&p.id)
                    .copied()
                    .unwrap_or(p.inventory_quantity)
            } else {
                p.inventory_quantity
            };
            card["inventory_quantity"] = serde_json::json!(count);
        }
        card
    }
}

/// The public in-stock flag, from the cart's own source so it can never
/// disagree with what the cart will allow: bundles follow their components'
/// inventory_levels (the atomic cart gate), everything else the product's
/// and variants' levels. Exact counts are internal and never serialized
/// for the public.
fn product_in_stock(
    id: Uuid,
    product_type: rcommerce_core::models::ProductType,
    bundle_purchasable: &HashMap<Uuid, bool>,
    stock: &HashMap<(Uuid, Option<Uuid>), i32>,
) -> bool {
    match product_type {
        rcommerce_core::models::ProductType::Bundle => {
            bundle_purchasable.get(&id).copied().unwrap_or(false)
        }
        // A variable product is purchasable when any VARIANT has stock — the
        // cart gates each selected variant's own rows.
        rcommerce_core::models::ProductType::Variable => {
            stock
                .iter()
                .filter(|((pid, vid), _)| *pid == id && vid.is_some())
                .map(|(_, n)| i64::from(*n))
                .sum::<i64>()
                > 0
        }
        // Everything else is added with no variant: the cart gates the
        // no-variant rows only, so stray variant rows must not flip the flag.
        _ => stock.get(&(id, None)).copied().unwrap_or(0) > 0,
    }
}

/// Cart-truthful purchasability of the bundles among the products:
/// component inventory_levels, the same gate the atomic cart mutation applies.
async fn bundle_purchasable(
    state: &AppState,
    products: &[Product],
) -> rcommerce_core::Result<HashMap<Uuid, bool>> {
    let bundle_ids: Vec<Uuid> = products
        .iter()
        .filter(|p| matches!(p.product_type, rcommerce_core::models::ProductType::Bundle))
        .map(|p| p.id)
        .collect();
    state.bundle_service.purchasable_many(&bundle_ids).await
}

/// Each product's categories as `{id, name, slug}` references
fn category_refs(
    categories: HashMap<Uuid, Vec<ProductCategory>>,
) -> HashMap<Uuid, Vec<serde_json::Value>> {
    categories
        .into_iter()
        .map(|(id, cats)| {
            let cats = cats
                .into_iter()
                .map(|c| serde_json::json!({"id": c.id, "name": c.name, "slug": c.slug}))
                .collect();
            (id, cats)
        })
        .collect()
}

/// Approved-review average and count per product, in one query
async fn review_aggregates(
    state: &AppState,
    product_ids: &[Uuid],
) -> Result<HashMap<Uuid, (f64, i64)>, sqlx::Error> {
    if product_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (Uuid, Option<f64>, i64)>(
        r#"
        SELECT product_id, AVG(rating)::float8, COUNT(*)::int8
        FROM product_reviews
        WHERE product_id = ANY($1) AND status = 'approved'
        GROUP BY product_id
        "#,
    )
    .bind(product_ids)
    .fetch_all(state.db.pool())
    .await?;
    Ok(rows
        .into_iter()
        .map(|(product_id, avg, count)| (product_id, (avg.unwrap_or(0.0), count)))
        .collect())
}

/// The result of a card lookup, or nothing (logged) when it failed
fn or_empty<T: Default, E: std::fmt::Display>(result: Result<T, E>, what: &str) -> T {
    result.unwrap_or_else(|e| {
        tracing::error!("Failed to fetch {} for list: {}", what, e);
        T::default()
    })
}

#[derive(Debug, Deserialize, Default)]
pub struct ListProductsParams {
    category: Option<String>,
    /// Case-insensitive search across product title and description
    q: Option<String>,
    /// 1-based page number (default 1)
    page: Option<i64>,
    /// Page size, clamped to 1..=100 (default 20)
    per_page: Option<i64>,
}

/// Whether a product can be shown publicly: inactive products are drafts,
/// visible to admins only
fn product_visible(is_active: bool, auth: Option<&JwtAuth>) -> bool {
    is_active || auth.is_some_and(|a| a.is_admin())
}

/// Get product by ID or slug from database (404 when missing or a draft)
pub async fn get_product(
    State(state): State<AppState>,
    // Set by optional_auth_middleware; absent (anonymous) when a router mounts
    // this route without it
    auth: Option<Extension<Option<JwtAuth>>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, rcommerce_core::Error> {
    let auth = auth.and_then(|Extension(auth)| auth);
    // Try UUID first, fall back to slug lookup
    let product_detail = if let Ok(uuid) = Uuid::parse_str(&id) {
        state.product_service.get_product(uuid).await
    } else {
        state.product_service.get_product_by_slug(&id).await
    };

    let not_found = || rcommerce_core::Error::not_found("Product not found");
    let product_detail = match product_detail {
        Ok(Some(detail)) => detail,
        Ok(None) => return Err(not_found()),
        Err(e) => {
            tracing::error!("Failed to get product {}: {}", id, e);
            return Err(e);
        }
    };
    if !product_visible(product_detail.product.is_active, auth.as_ref()) {
        return Err(not_found());
    }

    let p = product_detail.product;
    // Exact counts are internal (staff-only, like cost_price). The public
    // gets an in-stock flag from the cart's own source: inventory_levels
    // for products and variants, component levels for bundles. A failed
    // lookup fails safe to out-of-stock, never back to the legacy counter.
    let stock_map = state
        .inventory_service
        .available_stock_many(&[p.id])
        .await
        .unwrap_or_else(|e| {
            tracing::error!("Failed to load availability for product {}: {}", p.id, e);
            HashMap::new()
        });
    let (inventory_quantity, in_stock) =
        if matches!(p.product_type, rcommerce_core::models::ProductType::Bundle) {
            // Staff still see today's derived count; the public flag follows
            // the cart's component-levels gate, not the legacy counters.
            let count = match state.bundle_service.available_stock(p.id).await {
                Ok(stock) => stock,
                Err(e) => {
                    tracing::error!("Failed to derive bundle stock for product {}: {}", p.id, e);
                    p.inventory_quantity
                }
            };
            let purchasable = state
                .bundle_service
                .purchasable_many(&[p.id])
                .await
                .unwrap_or_else(|e| {
                    tracing::error!(
                        "Failed to load bundle availability for product {}: {}",
                        p.id,
                        e
                    );
                    HashMap::new()
                });
            (count, purchasable.get(&p.id).copied().unwrap_or(false))
        } else {
            (
                p.inventory_quantity,
                product_in_stock(p.id, p.product_type, &HashMap::new(), &stock_map),
            )
        };
    let cat_repo = PostgresCategoryRepository::new(state.db.pool().clone());
    let categories: Vec<serde_json::Value> = cat_repo
        .get_product_categories(p.id)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|c| serde_json::json!({"id": c.id, "name": c.name, "slug": c.slug}))
        .collect();

    let is_admin = cost_price_visible(auth.as_ref());
    let mut product = serde_json::json!({
        "id": p.id,
        "title": p.title,
        "slug": p.slug,
        "description": p.description,
        "sku": p.sku,
        "gtin": p.gtin,
        "price": p.price,
        "compare_at_price": p.compare_at_price,
                "currency": p.currency,
                "pack_size": p.pack_size,
                "product_type": format!("{:?}", p.product_type).to_lowercase(),
                "in_stock": in_stock,
                "inventory_policy": p.inventory_policy,
                "inventory_management": p.inventory_management,
                "weight": p.weight,
                "weight_unit": p.weight_unit,
                "requires_shipping": p.requires_shipping,
                "is_active": p.is_active,
                "is_featured": p.is_featured,
                "seo_title": p.seo_title,
                "seo_description": p.seo_description,
                "created_at": p.created_at,
                "updated_at": p.updated_at,
                "published_at": p.published_at,
                "categories": categories,
                "variants": product_detail.variants.into_iter().map(|v| {
                    let mut j = serde_json::json!({
                        "id": v.id,
                        "title": v.title,
                        "sku": v.sku,
                        "gtin": v.gtin,
                        "price": v.price,
                        "pack_size": v.pack_size,
                        "in_stock": stock_map.get(&(p.id, Some(v.id))).copied().unwrap_or(0) > 0
                    });
                    if is_admin {
                        j["inventory_quantity"] = serde_json::json!(v.inventory_quantity);
                    }
                    j
                }).collect::<Vec<_>>(),
                "images": product_detail.images.into_iter().map(|i| serde_json::json!({
                    "id": i.id,
                    "src": i.src,
                    "alt_text": i.alt_text
                })).collect::<Vec<_>>(),
                "options": product_detail.options.into_iter().map(|(opt, values)| serde_json::json!({
                    "id": opt.id,
                    "name": opt.name,
                    "position": opt.position,
                    "values": values.into_iter().map(|v| serde_json::json!({
                        "id": v.id,
                        "variant_id": v.variant_id,
                        "value": v.value
                    })).collect::<Vec<_>>()
                })).collect::<Vec<_>>()
    });
    // What the store pays for the product is staff-only: anonymous
    // visitors and customers never see it.
    if is_admin {
        product["cost_price"] = serde_json::json!(p.cost_price);
        product["inventory_quantity"] = serde_json::json!(inventory_quantity);
    }
    Ok(Json(serde_json::json!({ "product": product })))
}

/// What the store pays for a product (`cost_price`) is staff-only:
/// anonymous visitors and customers never see it. Same shape as
/// [`product_visible`].
fn cost_price_visible(auth: Option<&JwtAuth>) -> bool {
    auth.is_some_and(|a| a.is_admin())
}

/// Derive a short purchase-option label from a pack product's title.
/// - contains "race pack" (case-insensitive) → "Race Pack"
/// - contains "party pack" or "大礼包" → "Party Pack"
/// - otherwise strip the base product's title prefix; fall back to "Pack"
fn pack_option_label(pack_title: &str, base_title: &str) -> String {
    let lower = pack_title.to_lowercase();
    if lower.contains("race pack") {
        return "Race Pack".to_string();
    }
    if lower.contains("party pack") || pack_title.contains("大礼包") {
        return "Party Pack".to_string();
    }
    let remainder = pack_title
        .trim_start_matches(base_title)
        .trim()
        .trim_start_matches(|c: char| c == '-' || c == '–' || c == '—' || c == ':')
        .trim();
    if remainder.is_empty() {
        "Pack".to_string()
    } else {
        remainder.to_string()
    }
}

/// List pack purchase options for a base product (public).
/// Returns one option per distinct active bundle product that has this
/// product as a bundle component, sorted by price ascending.
pub async fn get_pack_options(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, rcommerce_core::Error> {
    let detail = state
        .product_service
        .get_product(id)
        .await?
        .ok_or_else(|| rcommerce_core::Error::not_found("Product not found"))?;
    let base_title = detail.product.title;

    let mut packs = sqlx::query_as::<_, rcommerce_core::models::Product>(
        r#"
        SELECT DISTINCT ON (p.id) p.*
        FROM bundle_components bc
        JOIN products p ON p.id = bc.bundle_product_id
        WHERE bc.component_product_id = $1
          AND p.id <> $1
          AND p.is_active = true
        ORDER BY p.id, p.price ASC
        "#,
    )
    .bind(id)
    .fetch_all(state.db.pool())
    .await?;
    packs.sort_by(|a, b| a.price.cmp(&b.price));

    // Bundle packs: the flag follows the cart's component-levels gate
    let pack_ids: Vec<Uuid> = packs
        .iter()
        .filter(|p| matches!(p.product_type, rcommerce_core::models::ProductType::Bundle))
        .map(|p| p.id)
        .collect();
    let pack_purchasable: std::collections::HashMap<Uuid, bool> = if pack_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        state
            .bundle_service
            .purchasable_many(&pack_ids)
            .await
            .unwrap_or_else(|e| {
                tracing::error!("Failed to load pack availability: {}", e);
                std::collections::HashMap::new()
            })
    };

    let pack_ids_all: Vec<Uuid> = packs.iter().map(|p| p.id).collect();
    let stock_map = state
        .inventory_service
        .available_stock_many(&pack_ids_all)
        .await
        .unwrap_or_else(|e| {
            tracing::error!("Failed to load pack availability: {}", e);
            HashMap::new()
        });
    let options: Vec<serde_json::Value> = packs
        .into_iter()
        .map(|p| {
            serde_json::json!({
                "product_id": p.id,
                "title": p.title,
                "slug": p.slug,
                "price": p.price,
                "currency": p.currency,
                "in_stock": product_in_stock(p.id, p.product_type, &pack_purchasable, &stock_map),
                "label": pack_option_label(&p.title, &base_title),
            })
        })
        .collect();

    Ok(Json(serde_json::json!({ "options": options })))
}

/// Create a new product (admin only).
///
/// `inventory_quantity` is written to the default location's
/// `inventory_levels` row in the same transaction — the cart gate reads
/// levels, not the product column. Zero stock writes no row.
pub async fn create_product(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Json(request): Json<CreateProductRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), rcommerce_core::Error> {
    if !auth.is_admin() {
        return Err(rcommerce_core::Error::unauthorized("Admin access required"));
    }

    let product = state.product_service.create_product(request).await?;

    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "id": product.id,
            "title": product.title,
            "slug": product.slug,
            "price": product.price,
            "currency": product.currency,
            "is_active": product.is_active,
            "created_at": product.created_at,
        })),
    ))
}

/// Update a product (admin only).
///
/// `inventory_quantity` is the ON-HAND count at the DEFAULT location: the
/// level row's available becomes on-hand minus the committed reservations
/// (derived from `stock_reservations`; a drifted reserved counter is healed
/// in the same write). Rows at other locations are managed by inventory
/// tools and are not touched here. Below the committed claim the available
/// goes negative — an honest oversold state the cart refuses.
pub async fn update_product(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
    Json(request): Json<UpdateProductRequest>,
) -> Result<Json<serde_json::Value>, rcommerce_core::Error> {
    if !auth.is_admin() {
        return Err(rcommerce_core::Error::unauthorized("Admin access required"));
    }

    let product = state.product_service.update_product(id, request).await?;

    Ok(Json(serde_json::json!({
        "id": product.id,
        "title": product.title,
        "slug": product.slug,
        "price": product.price,
        "currency": product.currency,
        "is_active": product.is_active,
        "updated_at": product.updated_at,
    })))
}

/// Delete a product (admin only)
pub async fn delete_product(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, rcommerce_core::Error> {
    if !auth.is_admin() {
        return Err(rcommerce_core::Error::unauthorized("Admin access required"));
    }

    state.product_service.delete_product(id).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Router for public product routes
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/products", get(list_products))
        .route("/products/{id}", get(get_product))
        .route("/products/{id}/pack-options", get(get_pack_options))
        .route("/categories", get(list_categories))
        .route("/categories/{slug}", get(get_category))
}

/// List all active product categories
pub async fn list_categories(State(state): State<AppState>) -> Json<serde_json::Value> {
    let cat_repo = PostgresCategoryRepository::new(state.db.pool().clone());
    match cat_repo.list(1000, 0).await {
        Ok(categories) => Json(serde_json::json!({
            "categories": categories.into_iter().map(|c| serde_json::json!({
                "id": c.id,
                "name": c.name,
                "slug": c.slug,
                "description": c.description,
            })).collect::<Vec<_>>()
        })),
        Err(e) => {
            tracing::error!("Failed to list categories: {}", e);
            Json(serde_json::json!({ "categories": [] }))
        }
    }
}

/// Get a single category by slug and include its (active) products; 404 when missing
pub async fn get_category(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> Result<Json<serde_json::Value>, rcommerce_core::Error> {
    let cat_repo = PostgresCategoryRepository::new(state.db.pool().clone());
    let category = cat_repo
        .get_by_slug(&slug)
        .await?
        .ok_or_else(|| rcommerce_core::Error::not_found("Category not found"))?;
    let products: Vec<serde_json::Value> = cat_repo
        .get_products(category.id, 100, 0)
        .await?
        .into_iter()
        .map(|p| {
            serde_json::json!({
                "id": p.id,
                "title": p.title,
                "slug": p.slug,
                "price": p.price,
                "currency": p.currency,
                "is_active": p.is_active,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "category": {
            "id": category.id,
            "name": category.name,
            "slug": category.slug,
            "description": category.description,
        },
        "products": products,
    })))
}

/// Router for admin product routes (requires admin middleware to be applied by caller)
pub fn admin_router() -> Router<AppState> {
    Router::new()
        .route("/products", post(create_product))
        .route("/products/{id}", put(update_product).delete(delete_product))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_option_label_race_pack() {
        assert_eq!(
            pack_option_label("Big Mitty Race Pack (16 sets)", "Big Mitty"),
            "Race Pack"
        );
        assert_eq!(pack_option_label("McFLY RACE PACK", "McFly"), "Race Pack");
    }

    #[test]
    fn pack_option_label_party_pack() {
        assert_eq!(
            pack_option_label("Big Mitty Party Pack", "Big Mitty"),
            "Party Pack"
        );
        assert_eq!(pack_option_label("McFly 大礼包", "McFly"), "Party Pack");
        assert_eq!(
            pack_option_label("Party Pack - McFly", "McFly"),
            "Party Pack"
        );
    }

    #[test]
    fn pack_option_label_strips_base_title() {
        assert_eq!(
            pack_option_label("Big Mitty - 4 Pack", "Big Mitty"),
            "4 Pack"
        );
        assert_eq!(pack_option_label("McFly Value Pack", "McFly"), "Value Pack");
    }

    #[test]
    fn drafts_are_visible_to_admins_only() {
        let customer = JwtAuth {
            customer_id: uuid::Uuid::new_v4(),
            email: "c@example.com".to_string(),
            permissions: vec!["read".to_string()],
        };
        let admin = JwtAuth {
            permissions: vec!["read".to_string(), "write".to_string(), "admin".to_string()],
            ..customer.clone()
        };
        assert!(product_visible(true, None));
        assert!(product_visible(true, Some(&customer)));
        assert!(!product_visible(false, None));
        assert!(!product_visible(false, Some(&customer)));
        assert!(product_visible(false, Some(&admin)));
    }

    #[test]
    fn cost_price_is_visible_to_admins_only() {
        let customer = JwtAuth {
            customer_id: uuid::Uuid::new_v4(),
            email: "c@example.com".to_string(),
            permissions: vec!["read".to_string()],
        };
        let admin = JwtAuth {
            permissions: vec!["read".to_string(), "write".to_string(), "admin".to_string()],
            ..customer.clone()
        };
        assert!(!cost_price_visible(None));
        assert!(!cost_price_visible(Some(&customer)));
        assert!(cost_price_visible(Some(&admin)));
    }

    #[test]
    fn pack_option_label_fallback() {
        assert_eq!(pack_option_label("Big Mitty", "Big Mitty"), "Pack");
        assert_eq!(pack_option_label("McFly -", "McFly"), "Pack");
    }
}
