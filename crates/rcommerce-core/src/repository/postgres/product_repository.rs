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

use async_trait::async_trait;
use sqlx::Row;
use uuid::Uuid;

use super::PostgresDb;
use crate::repository::traits::ProductRepositoryTrait;
use crate::{
    models::{
        CreateProductRequest, CreateVariantRequest, Product, ProductFilter, ProductImage,
        ProductOption, ProductOptionValue, ProductType, ProductVariant, UpdateProductRequest,
        MAX_PACK_SIZE,
    },
    Error, Pagination, Result, SortDirection, SortParams,
};
use rust_decimal::Decimal;
use std::collections::{BTreeSet, HashMap};

#[derive(Clone)]
pub struct PostgresProductRepository {
    db: PostgresDb,
}

/// Escape user input for use inside an ILIKE pattern matched with ESCAPE '\'.
/// Without this, '%' and '_' in the query would act as wildcards and a
/// backslash could break out of the escaping scheme.
fn escape_ilike_pattern(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Trim a name/value, refuse empty, and cap its length in characters (the DB
/// columns are VARCHAR, so an over-long value would otherwise be silently
/// truncated by Postgres). Returns the cleaned string.
fn trimmed_capped(input: &str, max_chars: usize, field: &str) -> Result<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(Error::validation(format!("{field} cannot be empty")));
    }
    if trimmed.chars().count() > max_chars {
        return Err(Error::validation(format!(
            "{field} must be at most {max_chars} characters"
        )));
    }
    Ok(trimmed.to_string())
}

/// A variant price is money: exact decimal, non-negative, and no more precision
/// than the DECIMAL(20,2) column stores (otherwise Postgres would round it).
fn validate_price(price: Decimal, field: &str) -> Result<()> {
    if price < Decimal::new(0, 0) {
        return Err(Error::validation(format!("{field} cannot be negative")));
    }
    if price.scale() > 2 {
        return Err(Error::validation(format!(
            "{field} must have at most 2 decimal places"
        )));
    }
    Ok(())
}

/// Validate every money field of a variant request the same way: the price and,
/// when present, compare-at and cost prices (a later admin-API caller can set
/// them even though the CLI passes None).
fn validate_variant_prices(request: &CreateVariantRequest) -> Result<()> {
    validate_price(request.price, "Price")?;
    if let Some(compare_at) = request.compare_at_price {
        validate_price(compare_at, "Compare-at price")?;
    }
    if let Some(cost) = request.cost_price {
        validate_price(cost, "Cost price")?;
    }
    Ok(())
}

/// Validate a GTIN pass-through: if present it must be 8–14 ASCII digits.
fn validate_gtin(gtin: &Option<String>) -> Result<Option<String>> {
    match gtin {
        None => Ok(None),
        Some(g) => {
            let g = g.trim();
            if g.is_empty() {
                return Ok(None);
            }
            if !(8..=14).contains(&g.len()) || !g.chars().all(|c| c.is_ascii_digit()) {
                return Err(Error::validation("GTIN must be 8–14 digits"));
            }
            Ok(Some(g.to_string()))
        }
    }
}

/// Pack size is a positive integer with a server-enforced cap. None means
/// "default" (1 for products, inherit for variants) and is always allowed.
fn validate_pack_size(pack_size: Option<i32>) -> Result<()> {
    if let Some(p) = pack_size {
        if !(1..=MAX_PACK_SIZE).contains(&p) {
            return Err(Error::validation(format!(
                "Pack size must be between 1 and {MAX_PACK_SIZE}"
            )));
        }
    }
    Ok(())
}

/// Bundles are priced as a whole; a pack multiplier on a bundle would
/// double-count its components. Subscription renewals bill a fixed cycle
/// amount and reserve stock without a pack snapshot, so packs on subscription
/// products would under-reserve every renewal — refused until that path has
/// its own design. Enforced here in the shared layer so every caller (CLI
/// today, admin API later) gets the same rule.
fn validate_product_pack_size(pack_size: Option<i32>, product_type: ProductType) -> Result<()> {
    validate_pack_size(pack_size)?;
    if pack_size.unwrap_or(1) > 1 {
        match product_type {
            ProductType::Bundle => {
                return Err(Error::validation(
                    "Pack size greater than 1 is not supported on bundle products",
                ));
            }
            ProductType::Subscription => {
                return Err(Error::validation(
                    "Pack size greater than 1 is not supported on subscription products",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Lock the product row inside the create transaction and prove it exists.
/// The uniqueness checks below read-then-insert under READ COMMITTED, so
/// without this lock two concurrent creates on the same product could both
/// pass and leave duplicate options/combinations behind. FOR NO KEY UPDATE
/// serializes them: the second transaction waits, then sees the first's
/// committed rows. NO KEY (not plain FOR UPDATE) so FK KEY SHARE checks from
/// reservation/level/movement INSERTs on this product do NOT queue behind the
/// lock (#128): checkout stays concurrent with imports and refunds. Runs inside the caller's transaction so the lock is held
/// until commit/rollback.
async fn lock_product(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    product_id: Uuid,
) -> Result<()> {
    let found: Option<(Uuid,)> =
        sqlx::query_as("SELECT id FROM products WHERE id = $1 FOR NO KEY UPDATE")
            .bind(product_id)
            .fetch_optional(&mut **tx)
            .await?;
    match found {
        Some(_) => Ok(()),
        None => Err(Error::not_found("Product not found")),
    }
}

/// Default write location for product/variant stock: the first active
/// location, creating the Default Warehouse fallback when none exists —
/// the same resolution the order service uses for reservations. Runs inside
/// the caller's transaction so the location and the level commit together.
async fn default_location_id_tx(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<Uuid> {
    if let Some(id) = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM inventory_locations WHERE is_active = true ORDER BY created_at LIMIT 1",
    )
    .fetch_optional(&mut **tx)
    .await?
    {
        return Ok(id);
    }
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Default Warehouse', $2)",
    )
    .bind(id)
    .bind(format!("MAIN-{}", &id.to_string()[..8]))
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

/// Write an on-hand count into the default location's `inventory_levels` row
/// in the SAME transaction as the product/variant write — the cart gate reads
/// levels, never the legacy `inventory_quantity` column, so a write that only
/// set the column left the product unbuyable.
///
/// The count is the admin's ON-HAND truth for the DEFAULT location (rows at
/// other locations are managed by inventory tools and stay untouched).
/// The claim is DERIVED from the committed reservations — the source of
/// truth — and the reserved counter is healed to match in the same write:
/// a drifted counter (far above the claim actually committed)
/// must not silently undercount every later stock update. ACTIVE holds are
/// not subtracted: in this model they never decremented available (commit is
/// the hard claim); FULFILLED claims are excluded — those goods shipped.
/// A count below the committed claim yields negative available — an honest
/// oversold state the cart refuses — rather than a silent clamp.
///
/// The level row is locked FOR UPDATE before the sum: a racing commit either
/// fully precedes this write or applies its delta after it (it flips the
/// reservation status last in its own transaction), so available + reserved
/// stays consistent either way. NULL-variant rows are matched with
/// IS NOT DISTINCT FROM; migration 028's NULL-safe unique index additionally
/// rejects duplicate keys at the database level.
async fn set_level_on_hand_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    product_id: Uuid,
    variant_id: Option<Uuid>,
    on_hand: i32,
) -> Result<()> {
    let location_id = default_location_id_tx(tx).await?;
    set_level_on_hand_at_tx(tx, product_id, variant_id, location_id, on_hand).await
}

/// The shared core of [`set_level_on_hand_tx`]: write an on-hand count into a
/// SPECIFIC location's level row, deriving available from the committed
/// reservations and healing the reserved counter in the same write. The Woo
/// importer's re-import calls this with its own resolved location, so an
/// absolute stock SET can no longer hand committed stock back to available
/// and let the store oversell against paid orders (#97). The level row is
/// locked FOR UPDATE before the sum: a racing commit either fully precedes
/// this write or applies its delta after it, so available + reserved stays
/// consistent either way.
///
/// The PRODUCT row is locked first (#124): every writer that touches both
/// products and levels (product create/update, admin stock edit, refund
/// restock, receipts, this helper) takes product→level order, and multi-key
/// writers take level rows in one sorted order, so these writers cannot form
/// a lock-order cycle among themselves. Two concurrent first imports queue
/// on the product row — the loser waits, then derives from the winner's
/// committed row instead of failing 23505. A deleted product fails not_found (its level
/// rows cascade-deleted with it). Public so integration tests can pin the
/// real importer write (#125).
pub async fn set_level_on_hand_at_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    product_id: Uuid,
    variant_id: Option<Uuid>,
    location_id: Uuid,
    on_hand: i32,
) -> Result<()> {
    lock_product(tx, product_id).await?;
    // A legitimate race (an unlocked writer creating the row between the
    // SELECT and the INSERT) resolves on the NEXT attempt's locked re-read:
    // the INSERT's conflict wait already outlived the racer's transaction.
    // Bound the
    // retries so pathological data fails fast instead of spinning while
    // holding the product lock (which would block checkout on it): a
    // hand-made row whose variant_id is the literal nil UUID collides on
    // the index's COALESCE expression but never matches the
    // IS NOT DISTINCT FROM re-read.
    for _attempt in 0..3 {
        let existing: Option<(i32,)> = sqlx::query_as(
            "SELECT reserved_quantity FROM inventory_levels \
             WHERE product_id = $1 AND variant_id IS NOT DISTINCT FROM $2 AND location_id = $3 \
             FOR UPDATE",
        )
        .bind(product_id)
        .bind(variant_id)
        .bind(location_id)
        .fetch_optional(&mut **tx)
        .await?;
        match existing {
            Some(_) => {
                let committed_sum: i64 = sqlx::query_scalar(
                    "SELECT COALESCE(SUM(quantity), 0) FROM stock_reservations \
                     WHERE product_id = $1 AND variant_id IS NOT DISTINCT FROM $2 \
                     AND location_id = $3 AND status = 'committed'",
                )
                .bind(product_id)
                .bind(variant_id)
                .bind(location_id)
                .fetch_one(&mut **tx)
                .await?;
                let committed = i32::try_from(committed_sum).map_err(|_| {
                    Error::internal("Committed reservation sum out of range for a stock write")
                })?;
                let available = on_hand.checked_sub(committed).ok_or_else(|| {
                    Error::internal("Inventory quantity out of range for the committed claim")
                })?;
                sqlx::query(
                    "UPDATE inventory_levels \
                     SET available_quantity = $1, reserved_quantity = $2, updated_at = NOW() \
                     WHERE product_id = $3 AND variant_id IS NOT DISTINCT FROM $4 AND location_id = $5",
                )
                .bind(available)
                .bind(committed)
                .bind(product_id)
                .bind(variant_id)
                .bind(location_id)
                .execute(&mut **tx)
                .await?;
                return Ok(());
            }
            None => {
                // Reservation commits take no product lock and can create
                // the row between the SELECT and this INSERT (receipts and
                // refunds lock the product first like this path does). DO
                // NOTHING + a re-read under the row lock keeps the
                // absolute-SET semantics without a 23505 failure; the
                // NULL-safe conflict target must match migration 028's index
                // expression exactly.
                let inserted = sqlx::query(
                    "INSERT INTO inventory_levels \
                     (id, product_id, variant_id, location_id, available_quantity, reserved_quantity, incoming_quantity) \
                     VALUES ($1, $2, $3, $4, $5, 0, 0) \
                     ON CONFLICT (product_id, COALESCE(variant_id, '00000000-0000-0000-0000-000000000000'), location_id) \
                     DO NOTHING",
                )
                .bind(Uuid::new_v4())
                .bind(product_id)
                .bind(variant_id)
                .bind(location_id)
                .bind(on_hand)
                .execute(&mut **tx)
                .await?
                .rows_affected();
                if inserted == 1 {
                    return Ok(());
                }
                // A racing writer created the row: loop to lock it and derive
                // from the committed claims like any existing row.
            }
        }
    }
    Err(Error::internal(format!(
        "inventory level write for product {product_id} keeps colliding on the unique index without a matching row (a literal nil-UUID variant_id row can cause this)"
    )))
}

/// Refuse a variant whose set of (option, value) pairs duplicates another
/// variant of the same product. Runs inside the caller's transaction so the
/// check and the insert commit (or roll back) together. A combination is the
/// SET of (option_id, value) pairs, independent of insertion order.
async fn assert_combination_unique(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    product_id: Uuid,
    variant_id: Uuid,
) -> Result<()> {
    let mine =
        sqlx::query("SELECT option_id, value FROM product_option_values WHERE variant_id = $1")
            .bind(variant_id)
            .fetch_all(&mut **tx)
            .await?;
    let my_set: BTreeSet<(Uuid, String)> = mine
        .iter()
        .map(|r| (r.get::<Uuid, _>("option_id"), r.get::<String, _>("value")))
        .collect();

    let others = sqlx::query(
        "SELECT pov.variant_id, pov.option_id, pov.value \
         FROM product_option_values pov \
         JOIN product_variants pv ON pv.id = pov.variant_id \
         WHERE pv.product_id = $1 AND pov.variant_id <> $2",
    )
    .bind(product_id)
    .bind(variant_id)
    .fetch_all(&mut **tx)
    .await?;
    let mut by_variant: HashMap<Uuid, BTreeSet<(Uuid, String)>> = HashMap::new();
    for r in &others {
        by_variant
            .entry(r.get::<Uuid, _>("variant_id"))
            .or_default()
            .insert((r.get::<Uuid, _>("option_id"), r.get::<String, _>("value")));
    }
    for (other_id, set) in by_variant {
        if set == my_set {
            return Err(Error::validation(format!(
                "Duplicate option combination: variant {other_id} already has this exact set of option values"
            )));
        }
    }
    Ok(())
}

impl PostgresProductRepository {
    pub fn new(db: PostgresDb) -> Self {
        Self { db }
    }

    // Inherent methods for direct access
    pub async fn find_by_slug(&self, slug: &str) -> Result<Option<Product>> {
        let product = sqlx::query_as::<_, Product>("SELECT * FROM products WHERE slug = $1")
            .bind(slug)
            .fetch_optional(self.db.pool())
            .await?;

        Ok(product)
    }

    pub async fn create_with_request(&self, request: CreateProductRequest) -> Result<Product> {
        // Sanitise trusted-markup fields here so every write path
        // (admin API, importers, scripts) is covered in one place.
        let request = CreateProductRequest {
            description: crate::html_sanitize::sanitize_opt_html(&request.description),
            seo_description: crate::html_sanitize::sanitize_opt_html(&request.seo_description),
            ..request
        };

        validate_product_pack_size(request.pack_size, request.product_type)?;
        let mut tx = self.db.pool().begin().await?;
        let product = sqlx::query_as::<_, Product>(
            r#"
            INSERT INTO products (
                title, slug, description, sku, price, compare_at_price, cost_price,
                currency, inventory_quantity, inventory_policy, inventory_management,
                continues_selling_when_out_of_stock, weight, weight_unit, requires_shipping,
                is_active, is_featured, seo_title, seo_description, gtin, pack_size,
                product_type
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, COALESCE($21, 1), $22)
            RETURNING *
            "#
        )
        .bind(request.title)
        .bind(request.slug)
        .bind(request.description)
        .bind(request.sku)
        .bind(request.price)
        .bind(request.compare_at_price)
        .bind(request.cost_price)
        .bind(request.currency)
        .bind(request.inventory_quantity)
        .bind(request.inventory_policy)
        .bind(request.inventory_management)
        .bind(request.continues_selling_when_out_of_stock)
        .bind(request.weight)
        .bind(request.weight_unit)
        .bind(request.requires_shipping)
        .bind(request.is_active)
        .bind(request.is_featured)
        .bind(request.seo_title)
        .bind(request.seo_description)
        .bind(request.gtin)
        .bind(request.pack_size)
        .bind(request.product_type)
        .fetch_one(&mut *tx)
        .await?;

        // The cart gate reads inventory_levels, not the column: seed the
        // default location's level in the same transaction. Zero stock needs
        // no row (the cart refuses either way); a later update inserts it.
        if product.inventory_quantity > 0 {
            set_level_on_hand_tx(&mut tx, product.id, None, product.inventory_quantity).await?;
        }
        tx.commit().await?;

        Ok(product)
    }

    pub async fn update_with_request(
        &self,
        id: Uuid,
        request: UpdateProductRequest,
    ) -> Result<Product> {
        // Sanitise trusted-markup fields here so every write path
        // (admin API, importers, scripts) is covered in one place.
        let request = UpdateProductRequest {
            description: crate::html_sanitize::sanitize_opt_opt_html(&request.description),
            seo_description: crate::html_sanitize::sanitize_opt_opt_html(&request.seo_description),
            ..request
        };
        let mut sets = Vec::new();
        let mut param_count = 0;

        // A stock write must also reach inventory_levels (the cart gate's
        // source); capture it before the request is consumed by the binds.
        let new_on_hand = request.inventory_quantity;

        // Track which fields are present
        let has_title = request.title.is_some();
        let has_slug = request.slug.is_some();
        let has_description = request.description.is_some();
        let has_seo_description = request.seo_description.is_some();
        let has_sku = request.sku.is_some();
        let has_price = request.price.is_some();
        let has_compare_at_price = request.compare_at_price.is_some();
        let has_is_active = request.is_active.is_some();
        let has_weight = request.weight.is_some();
        let has_weight_unit = request.weight_unit.is_some();
        let has_inventory_quantity = request.inventory_quantity.is_some();
        let has_gtin = request.gtin.is_some();
        let has_pack_size = request.pack_size.is_some();
        let has_product_type = request.product_type.is_some();

        if has_pack_size {
            // Bundle refusal applies to the type the product WILL have: the
            // requested new type when given, otherwise the stored one.
            let target_type = match request.product_type {
                Some(t) => t,
                None => sqlx::query_scalar::<_, ProductType>(
                    "SELECT product_type FROM products WHERE id = $1",
                )
                .bind(id)
                .fetch_optional(self.db.pool())
                .await?
                .ok_or_else(|| Error::not_found("Product not found"))?,
            };
            validate_product_pack_size(request.pack_size, target_type)?;
        } else if let Some(new_type) = request.product_type {
            // Type-only change: the STORED pack size must stay valid for the
            // new type (packs > 1 are refused on bundle/subscription).
            let stored_pack: i32 =
                sqlx::query_scalar("SELECT pack_size FROM products WHERE id = $1")
                    .bind(id)
                    .fetch_optional(self.db.pool())
                    .await?
                    .ok_or_else(|| Error::not_found("Product not found"))?;
            validate_product_pack_size(Some(stored_pack), new_type)?;
        }

        if has_title {
            param_count += 1;
            sets.push(format!("title = ${}", param_count));
        }
        if has_slug {
            param_count += 1;
            sets.push(format!("slug = ${}", param_count));
        }
        if has_description {
            param_count += 1;
            sets.push(format!("description = ${}", param_count));
        }
        if has_seo_description {
            param_count += 1;
            sets.push(format!("seo_description = ${}", param_count));
        }
        if has_sku {
            param_count += 1;
            sets.push(format!("sku = ${}", param_count));
        }
        if has_gtin {
            param_count += 1;
            sets.push(format!("gtin = ${}", param_count));
        }
        if has_price {
            param_count += 1;
            sets.push(format!("price = ${}", param_count));
        }
        if has_compare_at_price {
            param_count += 1;
            sets.push(format!("compare_at_price = ${}", param_count));
        }
        if has_is_active {
            param_count += 1;
            sets.push(format!("is_active = ${}", param_count));
        }
        if has_weight {
            param_count += 1;
            sets.push(format!("weight = ${}", param_count));
        }
        if has_weight_unit {
            param_count += 1;
            sets.push(format!("weight_unit = ${}", param_count));
        }
        if has_inventory_quantity {
            param_count += 1;
            sets.push(format!("inventory_quantity = ${}", param_count));
        }
        if has_pack_size {
            param_count += 1;
            sets.push(format!("pack_size = ${}", param_count));
        }
        if has_product_type {
            param_count += 1;
            sets.push(format!("product_type = ${}", param_count));
        }

        if sets.is_empty() {
            return Err(crate::Error::Validation("No fields to update".to_string()));
        }

        let id_idx = param_count + 1;
        let query = format!(
            "UPDATE products SET {}, updated_at = NOW() WHERE id = ${} RETURNING *",
            sets.join(", "),
            id_idx
        );

        // Build query with explicit binds
        let mut query_builder = sqlx::query_as::<_, Product>(sqlx::AssertSqlSafe(query.as_str()));

        if let Some(title) = request.title {
            query_builder = query_builder.bind(title);
        }
        if let Some(slug) = request.slug {
            query_builder = query_builder.bind(slug);
        }
        if let Some(description) = request.description {
            query_builder = query_builder.bind(description);
        }
        if let Some(seo_description) = request.seo_description {
            query_builder = query_builder.bind(seo_description);
        }
        if let Some(sku) = request.sku {
            query_builder = query_builder.bind(sku);
        }
        if let Some(gtin) = request.gtin {
            query_builder = query_builder.bind(gtin);
        }
        if let Some(price) = request.price {
            query_builder = query_builder.bind(price);
        }
        if let Some(compare_at_price) = request.compare_at_price {
            query_builder = query_builder.bind(compare_at_price);
        }
        if let Some(is_active) = request.is_active {
            query_builder = query_builder.bind(is_active);
        }
        if let Some(weight) = request.weight {
            query_builder = query_builder.bind(weight);
        }
        if let Some(weight_unit) = request.weight_unit {
            query_builder = query_builder.bind(weight_unit);
        }
        if let Some(inventory_quantity) = request.inventory_quantity {
            query_builder = query_builder.bind(inventory_quantity);
        }
        if let Some(pack_size) = request.pack_size {
            query_builder = query_builder.bind(pack_size);
        }
        if let Some(product_type) = request.product_type {
            query_builder = query_builder.bind(product_type);
        }
        query_builder = query_builder.bind(id);

        let mut tx = self.db.pool().begin().await?;
        // Serialize stock writers on the product row BEFORE the level write
        // (uniform product->level order, #124): the lock makes the
        // check-then-insert atomic against the other product-first writers
        // (refund restock, receipts, imports), and the level-row lock below
        // keeps the absolute SET safe against reservation commits.
        lock_product(&mut tx, id).await?;
        let product = query_builder.fetch_one(&mut *tx).await?;
        // A stock write must reach inventory_levels in the same transaction:
        // the admin's number is the on-hand truth for the default location.
        if let Some(on_hand) = new_on_hand {
            set_level_on_hand_tx(&mut tx, id, None, on_hand).await?;
        }
        tx.commit().await?;

        Ok(product)
    }

    pub async fn find_variants(&self, product_id: Uuid) -> Result<Vec<ProductVariant>> {
        let variants = sqlx::query_as::<_, ProductVariant>(
            "SELECT * FROM product_variants WHERE product_id = $1 ORDER BY created_at",
        )
        .bind(product_id)
        .fetch_all(self.db.pool())
        .await?;

        Ok(variants)
    }

    pub async fn find_images(&self, product_id: Uuid) -> Result<Vec<ProductImage>> {
        let images = sqlx::query_as::<_, ProductImage>(
            "SELECT * FROM product_images WHERE product_id = $1 ORDER BY position",
        )
        .bind(product_id)
        .fetch_all(self.db.pool())
        .await?;

        Ok(images)
    }

    pub async fn find_options(
        &self,
        product_id: Uuid,
    ) -> Result<Vec<(ProductOption, Vec<ProductOptionValue>)>> {
        let options = sqlx::query_as::<_, ProductOption>(
            "SELECT * FROM product_options WHERE product_id = $1 ORDER BY position",
        )
        .bind(product_id)
        .fetch_all(self.db.pool())
        .await?;

        if options.is_empty() {
            return Ok(Vec::new());
        }

        // All values in one query instead of one query per option
        let option_ids: Vec<Uuid> = options.iter().map(|o| o.id).collect();
        let values = sqlx::query_as::<_, ProductOptionValue>(
            "SELECT * FROM product_option_values WHERE option_id = ANY($1) ORDER BY value",
        )
        .bind(&option_ids)
        .fetch_all(self.db.pool())
        .await?;

        let mut by_option: std::collections::HashMap<Uuid, Vec<ProductOptionValue>> =
            std::collections::HashMap::new();
        for value in values {
            by_option.entry(value.option_id).or_default().push(value);
        }
        Ok(options
            .into_iter()
            .map(|option| {
                let values = by_option.remove(&option.id).unwrap_or_default();
                (option, values)
            })
            .collect())
    }

    /// Create a product option (e.g. "Size", "Color"). Shared by the CLI and any
    /// later admin-API route; validation lives here, not in the caller.
    pub async fn create_option(
        &self,
        product_id: Uuid,
        name: &str,
        position: i32,
    ) -> Result<ProductOption> {
        let name = trimmed_capped(name, 100, "Option name")?;

        let mut tx = self.db.pool().begin().await?;
        lock_product(&mut tx, product_id).await?;
        let existing: Option<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM product_options WHERE product_id = $1 AND lower(name) = lower($2)",
        )
        .bind(product_id)
        .bind(&name)
        .fetch_optional(&mut *tx)
        .await?;
        if existing.is_some() {
            return Err(Error::validation(format!(
                "Option '{name}' already exists for this product"
            )));
        }
        let option = sqlx::query_as::<_, ProductOption>(
            "INSERT INTO product_options (product_id, name, position) VALUES ($1, $2, $3) RETURNING *",
        )
        .bind(product_id)
        .bind(&name)
        .bind(position)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(option)
    }

    /// Create a product variant. Wires up `CreateVariantRequest` (previously dead
    /// code). Price/title/SKU/GTIN/inventory are validated here; one transaction.
    pub async fn create_variant(&self, request: CreateVariantRequest) -> Result<ProductVariant> {
        let title = trimmed_capped(&request.title, 255, "Variant title")?;
        validate_variant_prices(&request)?;
        let sku = match &request.sku {
            Some(s) => Some(trimmed_capped(s, 100, "SKU")?),
            None => None,
        };
        let gtin = validate_gtin(&request.gtin)?;
        if request.inventory_quantity < 0 {
            return Err(Error::validation("Inventory quantity cannot be negative"));
        }
        validate_pack_size(request.pack_size)?;

        let mut tx = self.db.pool().begin().await?;
        lock_product(&mut tx, request.product_id).await?;
        let variant = sqlx::query_as::<_, ProductVariant>(
            "INSERT INTO product_variants ( \
                product_id, title, sku, price, compare_at_price, cost_price, currency, \
                inventory_quantity, inventory_policy, weight, weight_unit, requires_shipping, \
                is_active, gtin, pack_size \
             ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15) RETURNING *",
        )
        .bind(request.product_id)
        .bind(&title)
        .bind(&sku)
        .bind(request.price)
        .bind(request.compare_at_price)
        .bind(request.cost_price)
        .bind(request.currency)
        .bind(request.inventory_quantity)
        .bind(request.inventory_policy)
        .bind(request.weight)
        .bind(request.weight_unit)
        .bind(request.requires_shipping)
        .bind(request.is_active)
        .bind(&gtin)
        .bind(request.pack_size)
        .fetch_one(&mut *tx)
        .await?;
        // Variant stock is what the cart gate reads for Variable products:
        // seed the variant's level in the same transaction.
        if request.inventory_quantity > 0 {
            set_level_on_hand_tx(
                &mut tx,
                request.product_id,
                Some(variant.id),
                request.inventory_quantity,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(variant)
    }

    /// Attach one option value to a variant. Validates that BOTH the option and
    /// the variant belong to the same product (a foreign option/variant is
    /// refused), that the variant has no value for that option yet, and that the
    /// resulting combination stays unique within the product. One transaction.
    ///
    /// Note: uniqueness is checked against the variant's CURRENT (possibly
    /// partial) set of values, so building a multi-option variant one value at
    /// a time can be refused when its partial set equals another variant's
    /// full set (e.g. `{Size=M}` against an existing one-option variant).
    /// Create multi-option variants with `create_variant_with_options`, which
    /// checks the complete set once, atomically.
    pub async fn create_option_value(
        &self,
        product_id: Uuid,
        option_id: Uuid,
        variant_id: Uuid,
        value: &str,
    ) -> Result<ProductOptionValue> {
        let value = trimmed_capped(value, 100, "Option value")?;

        let mut tx = self.db.pool().begin().await?;
        lock_product(&mut tx, product_id).await?;
        let option: Option<(Uuid,)> =
            sqlx::query_as("SELECT id FROM product_options WHERE id = $1 AND product_id = $2")
                .bind(option_id)
                .bind(product_id)
                .fetch_optional(&mut *tx)
                .await?;
        if option.is_none() {
            return Err(Error::validation("Option does not belong to this product"));
        }
        let variant: Option<(Uuid,)> =
            sqlx::query_as("SELECT id FROM product_variants WHERE id = $1 AND product_id = $2")
                .bind(variant_id)
                .bind(product_id)
                .fetch_optional(&mut *tx)
                .await?;
        if variant.is_none() {
            return Err(Error::validation("Variant does not belong to this product"));
        }
        let duplicate: Option<(Uuid,)> = sqlx::query_as(
            "SELECT id FROM product_option_values WHERE option_id = $1 AND variant_id = $2",
        )
        .bind(option_id)
        .bind(variant_id)
        .fetch_optional(&mut *tx)
        .await?;
        if duplicate.is_some() {
            return Err(Error::validation(
                "This variant already has a value for that option",
            ));
        }
        let option_value = sqlx::query_as::<_, ProductOptionValue>(
            "INSERT INTO product_option_values (option_id, variant_id, value) VALUES ($1,$2,$3) RETURNING *",
        )
        .bind(option_id)
        .bind(variant_id)
        .bind(&value)
        .fetch_one(&mut *tx)
        .await?;
        assert_combination_unique(&mut tx, product_id, variant_id).await?;
        tx.commit().await?;
        Ok(option_value)
    }

    /// Create a variant together with its option values in ONE transaction, so a
    /// failure leaves no partial options behind. `option_values` are
    /// (option_name, value) pairs; each option must already exist on the product
    /// (create it with `create_option`). This is the path that makes a variable
    /// product's variant selectable in the storefront and addable to cart.
    pub async fn create_variant_with_options(
        &self,
        request: CreateVariantRequest,
        option_values: &[(String, String)],
    ) -> Result<(ProductVariant, Vec<ProductOptionValue>)> {
        let title = trimmed_capped(&request.title, 255, "Variant title")?;
        validate_variant_prices(&request)?;
        let sku = match &request.sku {
            Some(s) => Some(trimmed_capped(s, 100, "SKU")?),
            None => None,
        };
        let gtin = validate_gtin(&request.gtin)?;
        if request.inventory_quantity < 0 {
            return Err(Error::validation("Inventory quantity cannot be negative"));
        }
        validate_pack_size(request.pack_size)?;
        if option_values.is_empty() {
            return Err(Error::validation(
                "A variant must have at least one option value",
            ));
        }

        let mut tx = self.db.pool().begin().await?;
        lock_product(&mut tx, request.product_id).await?;
        let variant = sqlx::query_as::<_, ProductVariant>(
            "INSERT INTO product_variants ( \
                product_id, title, sku, price, compare_at_price, cost_price, currency, \
                inventory_quantity, inventory_policy, weight, weight_unit, requires_shipping, \
                is_active, gtin, pack_size \
             ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15) RETURNING *",
        )
        .bind(request.product_id)
        .bind(&title)
        .bind(&sku)
        .bind(request.price)
        .bind(request.compare_at_price)
        .bind(request.cost_price)
        .bind(request.currency)
        .bind(request.inventory_quantity)
        .bind(request.inventory_policy)
        .bind(request.weight)
        .bind(request.weight_unit)
        .bind(request.requires_shipping)
        .bind(request.is_active)
        .bind(&gtin)
        .bind(request.pack_size)
        .fetch_one(&mut *tx)
        .await?;
        // Same level write as create_variant: the cart gate reads levels.
        if request.inventory_quantity > 0 {
            set_level_on_hand_tx(
                &mut tx,
                request.product_id,
                Some(variant.id),
                request.inventory_quantity,
            )
            .await?;
        }

        let mut created = Vec::new();
        let mut seen_options: BTreeSet<Uuid> = BTreeSet::new();
        for (option_name, value) in option_values {
            let option_name = trimmed_capped(option_name, 100, "Option name")?;
            let value = trimmed_capped(value, 100, "Option value")?;
            let option: Option<(Uuid,)> = sqlx::query_as(
                "SELECT id FROM product_options WHERE product_id = $1 AND lower(name) = lower($2)",
            )
            .bind(request.product_id)
            .bind(&option_name)
            .fetch_optional(&mut *tx)
            .await?;
            let option_id = option
                .ok_or_else(|| {
                    Error::validation(format!(
                        "Option '{option_name}' does not exist for this product; create it first"
                    ))
                })?
                .0;
            if !seen_options.insert(option_id) {
                return Err(Error::validation(format!(
                    "Option '{option_name}' listed more than once for this variant"
                )));
            }
            let option_value = sqlx::query_as::<_, ProductOptionValue>(
                "INSERT INTO product_option_values (option_id, variant_id, value) VALUES ($1,$2,$3) RETURNING *",
            )
            .bind(option_id)
            .bind(variant.id)
            .bind(&value)
            .fetch_one(&mut *tx)
            .await?;
            created.push(option_value);
        }
        assert_combination_unique(&mut tx, request.product_id, variant.id).await?;
        tx.commit().await?;
        Ok((variant, created))
    }

    /// Set a product's pack size (units per pack). Validated in the shared
    /// layer: 1..=MAX_PACK_SIZE, refused > 1 on bundle products. One
    /// transaction with the product row locked, same pattern as the other
    /// write paths, so a future admin-API route reuses this unchanged.
    pub async fn set_product_pack_size(&self, product_id: Uuid, pack_size: i32) -> Result<Product> {
        validate_pack_size(Some(pack_size))?;

        let mut tx = self.db.pool().begin().await?;
        lock_product(&mut tx, product_id).await?;
        let product_type: ProductType =
            sqlx::query_scalar("SELECT product_type FROM products WHERE id = $1")
                .bind(product_id)
                .fetch_one(&mut *tx)
                .await?;
        validate_product_pack_size(Some(pack_size), product_type)?;
        let product = sqlx::query_as::<_, Product>(
            "UPDATE products SET pack_size = $1, updated_at = NOW() WHERE id = $2 RETURNING *",
        )
        .bind(pack_size)
        .bind(product_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(product)
    }

    /// First image (lowest position) of several products, in one query
    pub async fn find_first_images(
        &self,
        product_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, String>> {
        if product_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let rows = sqlx::query_as::<_, (Uuid, String)>(
            "SELECT DISTINCT ON (product_id) product_id, src FROM product_images
             WHERE product_id = ANY($1) ORDER BY product_id, position",
        )
        .bind(product_ids)
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows.into_iter().collect())
    }
}

#[async_trait]
impl ProductRepositoryTrait for PostgresProductRepository {
    async fn find_by_id(&self, id: Uuid) -> Result<Option<Product>> {
        let product = sqlx::query_as::<_, Product>("SELECT * FROM products WHERE id = $1")
            .bind(id)
            .fetch_optional(self.db.pool())
            .await?;

        Ok(product)
    }

    async fn list(&self) -> Result<Vec<Product>> {
        let products =
            sqlx::query_as::<_, Product>("SELECT * FROM products ORDER BY created_at DESC")
                .fetch_all(self.db.pool())
                .await?;

        Ok(products)
    }

    async fn find_with_filter(
        &self,
        filter: &ProductFilter,
        pagination: &Pagination,
        sort: Option<&SortParams>,
    ) -> Result<Vec<Product>> {
        let mut query = String::from("SELECT * FROM products WHERE 1=1");
        let mut param_count = 0;

        // Track which parameters we need to bind
        let has_category = filter.category_id.is_some();
        let has_price_min = filter.price_min.is_some();
        let has_price_max = filter.price_max.is_some();
        let has_query = filter
            .query
            .as_deref()
            .map(|q| !q.trim().is_empty())
            .unwrap_or(false);

        if let Some(status) = filter.status {
            match status {
                crate::models::ProductStatus::Active => {
                    query.push_str(" AND is_active = true");
                }
                crate::models::ProductStatus::Draft => {
                    query.push_str(" AND is_active = false AND published_at IS NULL");
                }
                crate::models::ProductStatus::Archived => {}
            }
        }

        if has_category {
            param_count += 1;
            query.push_str(&format!(
                " AND id IN (SELECT product_id FROM product_category_relations WHERE category_id = ${})",
                param_count
            ));
        }

        if has_query {
            param_count += 1;
            // Escape ILIKE wildcards in the user input so '%' and '_' are
            // treated literally; ESCAPE '\' handles the backslash itself.
            query.push_str(&format!(
                " AND (title ILIKE '%' || ${0} || '%' ESCAPE '\\' OR description ILIKE '%' || ${0} || '%' ESCAPE '\\')",
                param_count
            ));
        }

        if has_price_min {
            param_count += 1;
            query.push_str(&format!(" AND price >= ${}", param_count));
        }

        if has_price_max {
            param_count += 1;
            query.push_str(&format!(" AND price <= ${}", param_count));
        }

        // Add sorting - validate sort field against whitelist
        if let Some(sort) = sort {
            let allowed_columns = [
                "id",
                "title",
                "slug",
                "price",
                "created_at",
                "updated_at",
                "inventory_quantity",
            ];
            if !allowed_columns.contains(&sort.field.as_str()) {
                return Err(crate::Error::validation("Invalid sort field"));
            }
            let direction = match sort.direction {
                SortDirection::Asc => "ASC",
                SortDirection::Desc => "DESC",
            };
            // Use the validated field directly in the query string
            // This is safe because we've validated it against a whitelist
            query.push_str(&format!(" ORDER BY {} {}", sort.field, direction));
        } else {
            query.push_str(" ORDER BY created_at DESC");
        }

        // Add pagination
        let limit_idx = param_count + 1;
        let offset_idx = param_count + 2;
        query.push_str(&format!(" LIMIT ${} OFFSET ${}", limit_idx, offset_idx));

        // Build query with explicit binds
        let mut query_builder = sqlx::query_as::<_, Product>(sqlx::AssertSqlSafe(query.as_str()));

        if let Some(category_id) = filter.category_id {
            query_builder = query_builder.bind(category_id);
        }
        if let Some(query_text) = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
        {
            query_builder = query_builder.bind(escape_ilike_pattern(query_text));
        }
        if let Some(price_min) = filter.price_min {
            query_builder = query_builder.bind(price_min);
        }
        if let Some(price_max) = filter.price_max {
            query_builder = query_builder.bind(price_max);
        }
        query_builder = query_builder.bind(pagination.per_page);
        query_builder = query_builder.bind(pagination.offset());

        let products = query_builder.fetch_all(self.db.pool()).await?;

        Ok(products)
    }

    async fn find_by_slug(&self, slug: &str) -> Result<Option<Product>> {
        self.find_by_slug(slug).await
    }

    async fn count_by_filter(&self, filter: &ProductFilter) -> Result<i64> {
        let mut query = String::from("SELECT COUNT(*) FROM products WHERE 1=1");
        let mut param_count = 0;

        // Must mirror find_with_filter, otherwise meta.total counts
        // inactive/draft products that the page query excludes.
        if let Some(status) = filter.status {
            match status {
                crate::models::ProductStatus::Active => {
                    query.push_str(" AND is_active = true");
                }
                crate::models::ProductStatus::Draft => {
                    query.push_str(" AND is_active = false AND published_at IS NULL");
                }
                crate::models::ProductStatus::Archived => {}
            }
        }

        if filter.category_id.is_some() {
            param_count += 1;
            query.push_str(&format!(
                " AND id IN (SELECT product_id FROM product_category_relations WHERE category_id = ${})",
                param_count
            ));
        }

        let has_query = filter
            .query
            .as_deref()
            .map(|q| !q.trim().is_empty())
            .unwrap_or(false);
        if has_query {
            param_count += 1;
            query.push_str(&format!(
                " AND (title ILIKE '%' || ${0} || '%' ESCAPE '\\' OR description ILIKE '%' || ${0} || '%' ESCAPE '\\')",
                param_count
            ));
        }

        let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str()));
        if let Some(category_id) = filter.category_id {
            q = q.bind(category_id);
        }
        if let Some(query_text) = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
        {
            q = q.bind(escape_ilike_pattern(query_text));
        }

        let row = q.fetch_one(self.db.pool()).await?;

        let count: i64 = row.get(0);
        Ok(count)
    }

    async fn create(&self, request: CreateProductRequest) -> Result<Product> {
        self.create_with_request(request).await
    }

    async fn update(&self, id: Uuid, request: UpdateProductRequest) -> Result<Product> {
        self.update_with_request(id, request).await
    }

    async fn delete(&self, id: Uuid) -> Result<bool> {
        let result = sqlx::query("DELETE FROM products WHERE id = $1")
            .bind(id)
            .execute(self.db.pool())
            .await?;

        Ok(result.rows_affected() > 0)
    }

    async fn find_variants(&self, product_id: Uuid) -> Result<Vec<ProductVariant>> {
        self.find_variants(product_id).await
    }

    async fn find_images(&self, product_id: Uuid) -> Result<Vec<ProductImage>> {
        self.find_images(product_id).await
    }

    async fn find_options(
        &self,
        product_id: Uuid,
    ) -> Result<Vec<(ProductOption, Vec<ProductOptionValue>)>> {
        self.find_options(product_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DB-backed tests: require PostgreSQL via TEST_DATABASE_URL; skipped
    /// without it locally, failed without it in CI (see `skip_db_test`).
    async fn test_pool() -> Option<sqlx::PgPool> {
        let url = std::env::var("TEST_DATABASE_URL")
            .unwrap_or_else(|_| "postgres://postgres@localhost:5432/rcommerce_scratch".to_string());
        let pool = match sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
        {
            Ok(pool) => pool,
            Err(e) => {
                crate::skip_db_test(format!("cannot connect to {url}: {e}"));
                return None;
            }
        };
        if let Err(e) = crate::ensure_test_migrations(&pool).await {
            crate::skip_db_test(format!("migration failed: {e}"));
            return None;
        }
        Some(pool)
    }

    async fn insert_product(pool: &sqlx::PgPool, title: &str) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO products (id, title, slug, price) VALUES ($1, $2, $3, 10.00)")
            .bind(id)
            .bind(title)
            .bind(format!("batched-{id}"))
            .execute(pool)
            .await
            .unwrap();
        id
    }

    #[tokio::test]
    async fn batched_lookups_return_the_same_data() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let with_images = insert_product(&pool, "With images").await;
        let without_images = insert_product(&pool, "Without images").await;
        for (position, src) in [(2, "second.jpg"), (0, "first.jpg")] {
            sqlx::query(
                "INSERT INTO product_images (product_id, position, src) VALUES ($1, $2, $3)",
            )
            .bind(with_images)
            .bind(position)
            .bind(src)
            .execute(&pool)
            .await
            .unwrap();
        }

        let first = repo
            .find_first_images(&[with_images, without_images])
            .await
            .unwrap();
        assert_eq!(
            first.get(&with_images).map(String::as_str),
            Some("first.jpg")
        );
        assert!(!first.contains_key(&without_images));
        assert!(repo.find_first_images(&[]).await.unwrap().is_empty());

        // One option ("Size") with a value per variant, grouped under the option
        let option_id: Uuid = sqlx::query_scalar(
            "INSERT INTO product_options (product_id, name) VALUES ($1, 'Size') RETURNING id",
        )
        .bind(with_images)
        .fetch_one(&pool)
        .await
        .unwrap();
        for value in ["M", "L", "S"] {
            let variant_id: Uuid = sqlx::query_scalar(
                "INSERT INTO product_variants (product_id, title, price) VALUES ($1, $2, 10.00) RETURNING id",
            )
            .bind(with_images)
            .bind(value)
            .fetch_one(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO product_option_values (option_id, variant_id, value) VALUES ($1, $2, $3)")
                .bind(option_id)
                .bind(variant_id)
                .bind(value)
                .execute(&pool)
                .await
                .unwrap();
        }
        let options = repo.find_options(with_images).await.unwrap();
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].0.name, "Size");
        let values: Vec<&str> = options[0].1.iter().map(|v| v.value.as_str()).collect();
        assert_eq!(values, ["L", "M", "S"]);
        assert!(repo.find_options(without_images).await.unwrap().is_empty());

        sqlx::query("DELETE FROM products WHERE id = ANY($1)")
            .bind([with_images, without_images].as_slice())
            .execute(&pool)
            .await
            .unwrap();
    }

    // -------------------------------------------------------------------------
    // Variant / option creation (issue #48): shared validated, transactional
    // create functions used by the CLI and any later admin-API route.
    // -------------------------------------------------------------------------

    fn variant_request(product_id: Uuid, title: &str, price: Decimal) -> CreateVariantRequest {
        CreateVariantRequest {
            product_id,
            title: title.to_string(),
            sku: None,
            gtin: None,
            price,
            compare_at_price: None,
            cost_price: None,
            currency: crate::models::Currency::USD,
            inventory_quantity: 0,
            inventory_policy: crate::models::InventoryPolicy::Deny,
            weight: None,
            weight_unit: None,
            requires_shipping: true,
            is_active: true,
            pack_size: None,
        }
    }

    async fn cleanup_products(pool: &sqlx::PgPool, ids: &[Uuid]) {
        sqlx::query("DELETE FROM products WHERE id = ANY($1)")
            .bind(ids)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn count_option_values(pool: &sqlx::PgPool, product_id: Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM product_option_values pov \
             JOIN product_options po ON po.id = pov.option_id WHERE po.product_id = $1",
        )
        .bind(product_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn variant_with_options_happy_path() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let pid = insert_product(&pool, "Variable tee").await;

        let size = repo.create_option(pid, "Size", 0).await.unwrap();
        repo.create_option(pid, "Color", 1).await.unwrap();
        assert_eq!(size.name, "Size");

        let (v1, values1) = repo
            .create_variant_with_options(
                variant_request(pid, "M / Red", Decimal::new(1999, 2)),
                &[("Size".into(), "M".into()), ("Color".into(), "Red".into())],
            )
            .await
            .unwrap();
        assert_eq!(values1.len(), 2);
        assert_eq!(v1.price, Decimal::new(1999, 2));

        let (v2, _) = repo
            .create_variant_with_options(
                variant_request(pid, "L / Blue", Decimal::new(2499, 2)),
                &[("Size".into(), "L".into()), ("Color".into(), "Blue".into())],
            )
            .await
            .unwrap();

        // The storefront reads exactly this: options with per-variant values.
        let options = repo.find_options(pid).await.unwrap();
        assert_eq!(options.len(), 2);
        assert_eq!(options[0].0.name, "Size");
        let size_values: Vec<(&str, Uuid)> = options[0]
            .1
            .iter()
            .map(|v| (v.value.as_str(), v.variant_id))
            .collect();
        assert!(size_values.contains(&("M", v1.id)));
        assert!(size_values.contains(&("L", v2.id)));
        assert_eq!(repo.find_variants(pid).await.unwrap().len(), 2);

        cleanup_products(&pool, &[pid]).await;
    }

    /// Acceptance test (ii): an option value from another product is refused at
    /// create, whether the foreign object is the option or the variant.
    #[tokio::test]
    async fn foreign_option_or_variant_is_refused_at_create() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let a = insert_product(&pool, "Product A").await;
        let b = insert_product(&pool, "Product B").await;

        let size_a = repo.create_option(a, "Size", 0).await.unwrap();
        let size_b = repo.create_option(b, "Size", 0).await.unwrap();
        let (va, _) = repo
            .create_variant_with_options(
                variant_request(a, "A-M", Decimal::new(1000, 2)),
                &[("Size".into(), "M".into())],
            )
            .await
            .unwrap();
        let vb = repo
            .create_variant(variant_request(b, "B-M", Decimal::new(100, 2)))
            .await
            .unwrap();

        // A's option attached to B's variant (product_id = B): refused.
        let err = repo
            .create_option_value(b, size_a.id, vb.id, "M")
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Option does not belong to this product"));

        // B's option attached to A's variant (product_id = A): refused.
        let err = repo
            .create_option_value(a, size_b.id, va.id, "L")
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Option does not belong to this product"));

        // A's own option but B's variant, claimed under product A: refused.
        let err = repo
            .create_option_value(a, size_a.id, vb.id, "L")
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Variant does not belong to this product"));

        // Nothing was persisted for B's variant, and A keeps only its own value.
        let b_values: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM product_option_values WHERE variant_id = $1")
                .bind(vb.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(b_values, 0);
        assert_eq!(count_option_values(&pool, a).await, 1);

        cleanup_products(&pool, &[a, b]).await;
    }

    /// Acceptance test (iii): each option-value combination appears once per
    /// product, independent of the order the pairs are given in.
    #[tokio::test]
    async fn duplicate_combination_is_refused() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let pid = insert_product(&pool, "Dup combos").await;
        repo.create_option(pid, "Size", 0).await.unwrap();
        repo.create_option(pid, "Color", 1).await.unwrap();

        repo.create_variant_with_options(
            variant_request(pid, "M / Red", Decimal::new(1999, 2)),
            &[("Size".into(), "M".into()), ("Color".into(), "Red".into())],
        )
        .await
        .unwrap();

        // Same set, reversed order: still a duplicate, and the failed create
        // leaves no second variant behind.
        let err = repo
            .create_variant_with_options(
                variant_request(pid, "M / Red again", Decimal::new(1999, 2)),
                &[("Color".into(), "Red".into()), ("Size".into(), "M".into())],
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Duplicate option combination"));
        assert_eq!(repo.find_variants(pid).await.unwrap().len(), 1);

        // Same refusal when the combination is completed one value at a time.
        let (v2, _) = repo
            .create_variant_with_options(
                variant_request(pid, "L / Red", Decimal::new(1999, 2)),
                &[("Size".into(), "L".into())],
            )
            .await
            .unwrap();
        let options = repo.find_options(pid).await.unwrap();
        let color_id = options[1].0.id;
        repo.create_option_value(pid, color_id, v2.id, "Red")
            .await
            .unwrap();
        // v2 is now L/Red; trying to make a third variant L/Red via the
        // incremental path must fail on the completing value.
        let (v3, _) = repo
            .create_variant_with_options(
                variant_request(pid, "L / Red copy", Decimal::new(1999, 2)),
                &[("Size".into(), "L".into())],
            )
            .await
            .unwrap();
        let err = repo
            .create_option_value(pid, color_id, v3.id, "Red")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Duplicate option combination"));
        // The refused value was rolled back; v3 keeps only its Size value.
        let v3_values: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM product_option_values WHERE variant_id = $1")
                .bind(v3.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(v3_values, 1);

        cleanup_products(&pool, &[pid]).await;
    }

    /// The product row is locked FOR UPDATE inside each create transaction, so
    /// two concurrent creates of the SAME combination cannot both pass the
    /// read-then-insert uniqueness check: exactly one succeeds.
    #[tokio::test]
    async fn concurrent_duplicate_creates_exactly_one_wins() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let pid = insert_product(&pool, "Concurrent dup").await;
        repo.create_option(pid, "Size", 0).await.unwrap();

        let pairs = [("Size".to_string(), "M".to_string())];
        let repo2 = repo.clone();
        let (r1, r2) = tokio::join!(
            repo.create_variant_with_options(
                variant_request(pid, "M first", Decimal::new(1000, 2)),
                &pairs
            ),
            repo2.create_variant_with_options(
                variant_request(pid, "M second", Decimal::new(1000, 2)),
                &pairs
            ),
        );
        let winners = u8::from(r1.is_ok()) + u8::from(r2.is_ok());
        assert_eq!(
            winners, 1,
            "exactly one concurrent create must succeed: {r1:?} / {r2:?}"
        );
        let loser = if r1.is_err() {
            r1.unwrap_err()
        } else {
            r2.unwrap_err()
        };
        assert!(loser.to_string().contains("Duplicate option combination"));
        assert_eq!(repo.find_variants(pid).await.unwrap().len(), 1);
        assert_eq!(count_option_values(&pool, pid).await, 1);

        cleanup_products(&pool, &[pid]).await;
    }

    /// One transaction per product: a failed variant create leaves no partial
    /// variant or option-value rows behind.
    #[tokio::test]
    async fn failed_variant_leaves_no_partial_rows() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let pid = insert_product(&pool, "Atomicity").await;
        repo.create_option(pid, "Size", 0).await.unwrap();

        // First pair valid, second names an option that does not exist.
        let err = repo
            .create_variant_with_options(
                variant_request(pid, "Partial", Decimal::new(1000, 2)),
                &[("Size".into(), "M".into()), ("Nope".into(), "X".into())],
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("does not exist for this product"));
        assert!(repo.find_variants(pid).await.unwrap().is_empty());
        assert_eq!(count_option_values(&pool, pid).await, 0);

        // A duplicate combination discovered after the inserts also rolls the
        // whole variant back.
        repo.create_variant_with_options(
            variant_request(pid, "M", Decimal::new(1000, 2)),
            &[("Size".into(), "M".into())],
        )
        .await
        .unwrap();
        let err = repo
            .create_variant_with_options(
                variant_request(pid, "M again", Decimal::new(1000, 2)),
                &[("Size".into(), "M".into())],
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Duplicate option combination"));
        assert_eq!(repo.find_variants(pid).await.unwrap().len(), 1);
        assert_eq!(count_option_values(&pool, pid).await, 1);

        cleanup_products(&pool, &[pid]).await;
    }

    #[tokio::test]
    async fn creation_validation_rejects_bad_input() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let pid = insert_product(&pool, "Validation").await;

        // Option names: trimmed, non-empty, length-capped, unique per product
        // (case-insensitive).
        assert!(repo.create_option(pid, "   ", 0).await.is_err());
        assert!(repo.create_option(pid, &"x".repeat(101), 0).await.is_err());
        let size = repo.create_option(pid, "  Size  ", 0).await.unwrap();
        assert_eq!(size.name, "Size");
        let err = repo.create_option(pid, "size", 1).await.unwrap_err();
        assert!(err.to_string().contains("already exists"));

        // Variant price: exact decimal, non-negative, at most 2 decimal places.
        assert!(repo
            .create_variant(variant_request(pid, "Neg", Decimal::new(-1, 2)))
            .await
            .is_err());
        assert!(repo
            .create_variant(variant_request(pid, "Prec", Decimal::new(1999, 3)))
            .await
            .is_err());
        // compare-at and cost prices get the same money validation when set.
        let mut bad_compare = variant_request(pid, "Compare", Decimal::new(100, 2));
        bad_compare.compare_at_price = Some(Decimal::new(-1, 2));
        assert!(repo.create_variant(bad_compare).await.is_err());
        let mut bad_cost = variant_request(pid, "Cost", Decimal::new(100, 2));
        bad_cost.cost_price = Some(Decimal::new(1999, 3));
        assert!(repo.create_variant(bad_cost).await.is_err());
        let mut bad_compare_with_options = variant_request(pid, "Compare2", Decimal::new(100, 2));
        bad_compare_with_options.compare_at_price = Some(Decimal::new(1999, 3));
        assert!(repo
            .create_variant_with_options(bad_compare_with_options, &[("Size".into(), "M".into())])
            .await
            .is_err());
        // Title: trimmed, non-empty, capped. Inventory: non-negative.
        assert!(repo
            .create_variant(variant_request(pid, "   ", Decimal::new(100, 2)))
            .await
            .is_err());
        assert!(repo
            .create_variant(variant_request(pid, &"t".repeat(256), Decimal::new(100, 2)))
            .await
            .is_err());
        let mut neg_stock = variant_request(pid, "Stock", Decimal::new(100, 2));
        neg_stock.inventory_quantity = -1;
        assert!(repo.create_variant(neg_stock).await.is_err());

        // A variant needs at least one option value, and one value per option.
        assert!(repo
            .create_variant_with_options(
                variant_request(pid, "No options", Decimal::new(100, 2)),
                &[]
            )
            .await
            .is_err());
        let err = repo
            .create_variant_with_options(
                variant_request(pid, "Twice", Decimal::new(100, 2)),
                &[("Size".into(), "M".into()), ("Size".into(), "L".into())],
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("more than once"));

        // Values are trimmed and capped; one value per (option, variant).
        let (v, values) = repo
            .create_variant_with_options(
                variant_request(pid, "M", Decimal::new(100, 2)),
                &[("Size".into(), "  M  ".into())],
            )
            .await
            .unwrap();
        assert_eq!(values[0].value, "M");
        let err = repo
            .create_option_value(pid, size.id, v.id, "L")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already has a value"));
        assert!(repo
            .create_option_value(pid, size.id, v.id, &"v".repeat(101))
            .await
            .is_err());

        // Missing product is a not-found, not a panic or a silent insert.
        let missing = Uuid::new_v4();
        assert!(repo.create_option(missing, "Size", 0).await.is_err());
        assert!(repo
            .create_variant(variant_request(missing, "X", Decimal::new(100, 2)))
            .await
            .is_err());

        cleanup_products(&pool, &[pid]).await;
    }

    #[tokio::test]
    async fn create_sanitises_description_html() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let slug = format!("sanitize-create-{}", uuid::Uuid::new_v4());
        let mut request = pack_product_request(
            "Hostile desc",
            &slug,
            crate::models::ProductType::Simple,
            None,
        );
        request.description = Some(
            "<p onclick=\"x\">ok</p><img src=x onerror=alert(1)><script>alert(1)</script>keep <strong>bold</strong>"
                .to_string(),
        );
        request.seo_description = Some("<iframe src=\"https://evil\"></iframe>seo".to_string());
        let product = repo.create_with_request(request).await.unwrap();
        let desc = product.description.unwrap();
        assert!(!desc.contains("onclick"), "got: {desc}");
        assert!(
            !desc.contains("img") && !desc.contains("script"),
            "got: {desc}"
        );
        assert!(
            desc.contains("keep") && desc.contains("<strong>bold</strong>"),
            "got: {desc}"
        );
        let seo = product.seo_description.unwrap();
        assert!(!seo.contains("iframe"), "got: {seo}");
        assert!(seo.contains("seo"), "got: {seo}");
        cleanup_products(&pool, &[product.id]).await;
    }

    #[tokio::test]
    async fn update_sanitises_description_html() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let slug = format!("sanitize-update-{}", uuid::Uuid::new_v4());
        let request = pack_product_request(
            "Clean first",
            &slug,
            crate::models::ProductType::Simple,
            None,
        );
        let product = repo.create_with_request(request).await.unwrap();
        let update = UpdateProductRequest {
            title: None,
            slug: None,
            description: Some(Some(
                "<a href=\"javascript:alert(1)\">click</a><p>safe</p>".to_string(),
            )),
            sku: None,
            price: None,
            compare_at_price: None,
            cost_price: None,
            currency: None,
            inventory_quantity: None,
            inventory_policy: None,
            inventory_management: None,
            continues_selling_when_out_of_stock: None,
            weight: None,
            weight_unit: None,
            requires_shipping: None,
            is_active: None,
            is_featured: None,
            seo_title: None,
            seo_description: Some(Some("<script>alert(1)</script>short".to_string())),
            gtin: None,
            product_type: None,
            subscription_interval: None,
            subscription_interval_count: None,
            subscription_trial_days: None,
            subscription_setup_fee: None,
            subscription_min_cycles: None,
            subscription_max_cycles: None,
            file_url: None,
            file_size: None,
            file_hash: None,
            download_limit: None,
            license_key_enabled: None,
            download_expiry_days: None,
            bundle_pricing_strategy: None,
            bundle_discount_percentage: None,
            pack_size: None,
        };
        let product = repo.update_with_request(product.id, update).await.unwrap();
        let desc = product.description.unwrap();
        assert!(!desc.contains("javascript:"), "got: {desc}");
        assert!(
            desc.contains("click") && desc.contains("<p>safe</p>"),
            "got: {desc}"
        );
        let seo = product.seo_description.unwrap();
        assert!(!seo.contains("script"), "got: {seo}");
        assert!(seo.contains("short"), "got: {seo}");
        cleanup_products(&pool, &[product.id]).await;
    }

    fn pack_product_request(
        title: &str,
        slug: &str,
        product_type: crate::models::ProductType,
        pack_size: Option<i32>,
    ) -> CreateProductRequest {
        CreateProductRequest {
            title: title.to_string(),
            slug: slug.to_string(),
            description: None,
            sku: None,
            product_type,
            price: Decimal::new(250, 2),
            compare_at_price: None,
            cost_price: None,
            currency: crate::models::Currency::USD,
            inventory_quantity: 0,
            inventory_policy: crate::models::InventoryPolicy::Deny,
            inventory_management: false,
            continues_selling_when_out_of_stock: false,
            weight: None,
            weight_unit: None,
            requires_shipping: true,
            is_active: true,
            is_featured: false,
            seo_title: None,
            seo_description: None,
            gtin: None,
            subscription_interval: None,
            subscription_interval_count: None,
            subscription_trial_days: None,
            subscription_setup_fee: None,
            subscription_min_cycles: None,
            subscription_max_cycles: None,
            attributes: None,
            file_url: None,
            file_size: None,
            file_hash: None,
            download_limit: None,
            license_key_enabled: None,
            download_expiry_days: None,
            bundle_pricing_strategy: None,
            bundle_discount_percentage: None,
            bundle_components: None,
            pack_size,
        }
    }

    fn empty_update_request(pack_size: Option<i32>) -> UpdateProductRequest {
        UpdateProductRequest {
            title: None,
            slug: None,
            description: None,
            sku: None,
            price: None,
            compare_at_price: None,
            cost_price: None,
            currency: None,
            inventory_quantity: None,
            inventory_policy: None,
            inventory_management: None,
            continues_selling_when_out_of_stock: None,
            weight: None,
            weight_unit: None,
            requires_shipping: None,
            is_active: None,
            is_featured: None,
            seo_title: None,
            seo_description: None,
            gtin: None,
            product_type: None,
            subscription_interval: None,
            subscription_interval_count: None,
            subscription_trial_days: None,
            subscription_setup_fee: None,
            subscription_min_cycles: None,
            subscription_max_cycles: None,
            file_url: None,
            file_size: None,
            file_hash: None,
            download_limit: None,
            license_key_enabled: None,
            download_expiry_days: None,
            bundle_pricing_strategy: None,
            bundle_discount_percentage: None,
            pack_size,
        }
    }

    /// Issue #49: pack size is a positive capped integer on every write path,
    /// and > 1 is refused on bundle products in the SHARED layer.
    #[tokio::test]
    async fn pack_size_validation_and_bundle_refusal() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let pid = insert_product(&pool, "Pack validation").await;

        for bad in [0, -1, 1001] {
            let err = repo.set_product_pack_size(pid, bad).await.unwrap_err();
            assert!(
                err.to_string()
                    .contains("Pack size must be between 1 and 1000"),
                "unexpected error for {bad}: {err}"
            );
            let err = repo
                .create_with_request(pack_product_request(
                    "Bad pack",
                    &format!("bad-pack-{}-{bad}", Uuid::new_v4()),
                    crate::models::ProductType::Simple,
                    Some(bad),
                ))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Pack size must be between"));
        }
        assert_eq!(
            repo.set_product_pack_size(pid, 6).await.unwrap().pack_size,
            6
        );
        assert_eq!(
            repo.set_product_pack_size(pid, 1000)
                .await
                .unwrap()
                .pack_size,
            1000
        );

        // Variant write path validates too.
        let mut bad_variant = variant_request(pid, "Bad pack variant", Decimal::new(100, 2));
        bad_variant.pack_size = Some(1001);
        repo.create_option(pid, "Size", 0).await.unwrap();
        assert!(repo
            .create_variant_with_options(bad_variant, &[("Size".to_string(), "M".to_string())])
            .await
            .is_err());

        // Bundle refusal: create, update and set paths all refuse > 1.
        let bundle = repo
            .create_with_request(pack_product_request(
                "Pack bundle",
                &format!("pack-bundle-{}", Uuid::new_v4()),
                crate::models::ProductType::Bundle,
                Some(2),
            ))
            .await
            .unwrap_err();
        assert!(bundle.to_string().contains("not supported on bundle"));
        let bundle_id = insert_product(&pool, "Existing bundle").await;
        sqlx::query("UPDATE products SET product_type = 'bundle' WHERE id = $1")
            .bind(bundle_id)
            .execute(&pool)
            .await
            .unwrap();
        let err = repo.set_product_pack_size(bundle_id, 2).await.unwrap_err();
        assert!(err.to_string().contains("not supported on bundle"));
        let err = repo
            .update_with_request(bundle_id, empty_update_request(Some(2)))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not supported on bundle"));
        // pack_size 1 on a bundle is fine (no multiplier).
        assert_eq!(
            repo.set_product_pack_size(bundle_id, 1)
                .await
                .unwrap()
                .pack_size,
            1
        );

        // Subscription products are excluded too: renewals bill a fixed cycle
        // amount and would under-reserve stock without a pack snapshot.
        let sub_id = insert_product(&pool, "Existing subscription").await;
        sqlx::query("UPDATE products SET product_type = 'subscription' WHERE id = $1")
            .bind(sub_id)
            .execute(&pool)
            .await
            .unwrap();
        let err = repo.set_product_pack_size(sub_id, 2).await.unwrap_err();
        assert!(err.to_string().contains("not supported on subscription"));

        cleanup_products(&pool, &[pid, bundle_id, sub_id]).await;
    }

    /// Issue #49: a variant's NULL pack_size inherits the product's value;
    /// an explicit value overrides it. Effective = COALESCE(variant, product).
    #[tokio::test]
    async fn variant_pack_size_null_inherits_product() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let pid = insert_product(&pool, "Pack inheritance").await;
        repo.set_product_pack_size(pid, 6).await.unwrap();
        repo.create_option(pid, "Size", 0).await.unwrap();

        let mut inheriting = variant_request(pid, "Inherits", Decimal::new(250, 2));
        inheriting.pack_size = None;
        let (v_inherit, _) = repo
            .create_variant_with_options(inheriting, &[("Size".to_string(), "M".to_string())])
            .await
            .unwrap();
        let mut overriding = variant_request(pid, "Overrides", Decimal::new(250, 2));
        overriding.pack_size = Some(2);
        let (v_override, _) = repo
            .create_variant_with_options(overriding, &[("Size".to_string(), "L".to_string())])
            .await
            .unwrap();

        assert_eq!(v_inherit.pack_size, None);
        assert_eq!(v_override.pack_size, Some(2));
        assert_eq!(
            crate::models::effective_pack_size(6, v_inherit.pack_size),
            6
        );
        assert_eq!(
            crate::models::effective_pack_size(6, v_override.pack_size),
            2
        );

        // The same rule expressed in SQL (what the pricing paths rely on).
        let effective: Vec<i32> = sqlx::query_scalar(
            "SELECT COALESCE(v.pack_size, p.pack_size) FROM product_variants v \
             JOIN products p ON p.id = v.product_id WHERE v.product_id = $1 ORDER BY v.created_at",
        )
        .bind(pid)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(effective, vec![6, 2]);

        cleanup_products(&pool, &[pid]).await;
    }

    /// 0.2.4 bug: create accepted `product_type` but the INSERT dropped it, so
    /// every API-created product stored as `simple`. The type must survive the
    /// round trip for variable and bundle products (bundle/variable stock reads it).
    #[tokio::test]
    async fn create_stores_product_type() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        for (i, ptype) in [
            crate::models::ProductType::Variable,
            crate::models::ProductType::Bundle,
            crate::models::ProductType::Simple,
        ]
        .into_iter()
        .enumerate()
        {
            let req = pack_product_request(
                &format!("Typed create {i}"),
                &format!("typed-create-{i}-{}", Uuid::new_v4()),
                ptype,
                None,
            );
            let created = repo.create_with_request(req).await.unwrap();
            assert_eq!(
                created.product_type, ptype,
                "RETURNING * must carry the type"
            );
            let reread = repo.find_by_id(created.id).await.unwrap().unwrap();
            assert_eq!(
                reread.product_type, ptype,
                "stored type must match the request"
            );
            cleanup_products(&pool, &[created.id]).await;
        }
    }

    /// A PUT carrying only `product_type` used to 400 "No fields to update";
    /// the UPDATE now writes the type.
    #[tokio::test]
    async fn update_product_type_only() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let req = pack_product_request(
            "Type update",
            &format!("type-update-{}", Uuid::new_v4()),
            crate::models::ProductType::Simple,
            None,
        );
        let created = repo.create_with_request(req).await.unwrap();
        assert_eq!(created.product_type, crate::models::ProductType::Simple);

        let mut upd = empty_update_request(None);
        upd.product_type = Some(crate::models::ProductType::Variable);
        let updated = repo.update_with_request(created.id, upd).await.unwrap();
        assert_eq!(updated.product_type, crate::models::ProductType::Variable);
        let reread = repo.find_by_id(created.id).await.unwrap().unwrap();
        assert_eq!(reread.product_type, crate::models::ProductType::Variable);
        cleanup_products(&pool, &[created.id]).await;
    }

    /// Changing the type alone must keep the pack invariant: a stored pack > 1
    /// refuses a switch to bundle/subscription, and the refused update changes
    /// nothing. Create-time validation agrees with what is stored.
    #[tokio::test]
    async fn type_change_keeps_pack_invariant() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresProductRepository::new(crate::repository::postgres::PostgresDb::new(
            pool.clone(),
        ));
        let req = pack_product_request(
            "Pack three",
            &format!("pack-three-{}", Uuid::new_v4()),
            crate::models::ProductType::Simple,
            Some(3),
        );
        let created = repo.create_with_request(req).await.unwrap();

        for refused in [
            crate::models::ProductType::Bundle,
            crate::models::ProductType::Subscription,
        ] {
            let mut upd = empty_update_request(None);
            upd.product_type = Some(refused);
            let err = repo.update_with_request(created.id, upd).await.unwrap_err();
            assert!(
                err.to_string().contains("Pack size greater than 1"),
                "got: {err}"
            );
            let reread = repo.find_by_id(created.id).await.unwrap().unwrap();
            assert_eq!(reread.product_type, crate::models::ProductType::Simple);
            assert_eq!(reread.pack_size, 3);
        }

        // Variable keeps packs: the switch succeeds.
        let mut upd = empty_update_request(None);
        upd.product_type = Some(crate::models::ProductType::Variable);
        let updated = repo.update_with_request(created.id, upd).await.unwrap();
        assert_eq!(updated.product_type, crate::models::ProductType::Variable);
        assert_eq!(updated.pack_size, 3);

        // Create-time refusal uses the same type that is now stored.
        let bad = pack_product_request(
            "Bundle pack",
            &format!("bundle-pack-{}", Uuid::new_v4()),
            crate::models::ProductType::Bundle,
            Some(3),
        );
        let err = repo.create_with_request(bad).await.unwrap_err();
        assert!(
            err.to_string().contains("Pack size greater than 1"),
            "got: {err}"
        );
        cleanup_products(&pool, &[created.id]).await;
    }
}
