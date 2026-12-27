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

use rust_decimal::Decimal;
use std::collections::HashMap;
use uuid::Uuid;

use crate::inventory::{
    InventoryConfig, InventoryLevel, InventoryLocation, LocationInventory, ProductInventory,
    ReservationStatus, StockMovement, StockReservation,
};
use crate::repository::Database;
use crate::{Error, Result};

pub struct InventoryService {
    db: Database,
    config: InventoryConfig,
}

/// Outcome of a release attempt on one reservation.
///
/// `changed` is true when the claim's status or quantity moved (including a
/// status-only flip of an ACTIVE/EXPIRED claim, which moves no stock).
/// `units_moved` is how many units of physical stock the restock actually
/// moved under the row lock — the caller's requested quantity clamped to the
/// reservation's remaining quantity. Callers that mirror the restock elsewhere
/// (products count, stock movement) must use THIS number, not their snapshot.
pub struct ReleaseOutcome {
    pub changed: bool,
    pub units_moved: i32,
}

impl ReleaseOutcome {
    const UNCHANGED: ReleaseOutcome = ReleaseOutcome {
        changed: false,
        units_moved: 0,
    };
}

impl Clone for InventoryService {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            config: self.config.clone(),
        }
    }
}

impl InventoryService {
    pub fn new(db: Database, config: InventoryConfig) -> Self {
        Self { db, config }
    }

    /// Get inventory levels for a product
    pub async fn get_product_inventory(&self, product_id: Uuid) -> Result<ProductInventory> {
        // Get inventory from all locations
        let inventory_levels = sqlx::query_as::<_, InventoryLevel>(
            "SELECT * FROM inventory_levels WHERE product_id = $1",
        )
        .bind(product_id)
        .fetch_all(self.db.pool())
        .await?;

        // Get stock reservations
        let reservations = sqlx::query_as::<_, StockReservation>(
            "SELECT * FROM stock_reservations WHERE product_id = $1 AND status = 'active'",
        )
        .bind(product_id)
        .fetch_all(self.db.pool())
        .await?;

        // Calculate totals
        let total_available: i32 = inventory_levels.iter().map(|l| l.available_quantity).sum();
        let total_reserved: i32 = reservations.iter().map(|r| r.quantity).sum();
        let total_incoming: i32 = inventory_levels.iter().map(|l| l.incoming_quantity).sum();

        // Build location inventory
        let mut locations = Vec::new();
        for level in inventory_levels {
            let location_reservations: i32 = reservations
                .iter()
                .filter(|r| r.location_id == level.location_id)
                .map(|r| r.quantity)
                .sum();

            locations.push(LocationInventory {
                location_id: level.location_id,
                location_name: self.get_location_name(level.location_id).await?,
                available: level.available_quantity,
                reserved: location_reservations,
                incoming: level.incoming_quantity,
            });
        }

        Ok(ProductInventory {
            product_id,
            total_available,
            total_reserved,
            total_incoming,
            low_stock_threshold: self.config.low_stock_threshold as i32,
            locations,
        })
    }

    /// Reserve stock for an order
    ///
    /// The check and the reservation row land in ONE transaction, under the
    /// level row's `FOR UPDATE` lock, and the check subtracts the stock that
    /// ACTIVE reservations already hold (levels move only at commit). Without
    /// both, two concurrent checkouts could each reserve the last unit and
    /// both commit, driving the level negative. The product row is locked
    /// first (`FOR NO KEY UPDATE`) in the same order every stock writer
    /// takes — product → level — so the reservation INSERT's KEY SHARE on
    /// the product row can never cycle with an importer's product lock.
    pub async fn reserve_stock(&self, reservation: StockReservation) -> Result<StockReservation> {
        let mut tx = self.db.pool().begin().await?;

        let found: Option<(uuid::Uuid,)> =
            sqlx::query_as("SELECT id FROM products WHERE id = $1 FOR NO KEY UPDATE")
                .bind(reservation.product_id)
                .fetch_optional(&mut *tx)
                .await?;
        if found.is_none() {
            return Err(Error::not_found("Product not found"));
        }

        // Lock the level row: every other reservation for this product,
        // location and variant serialises here.
        let level: Option<(i32,)> = sqlx::query_as(
            "SELECT available_quantity FROM inventory_levels \
             WHERE product_id = $1 AND location_id = $2 \
             AND variant_id IS NOT DISTINCT FROM $3 \
             FOR UPDATE",
        )
        .bind(reservation.product_id)
        .bind(reservation.location_id)
        .bind(reservation.variant_id)
        .fetch_optional(&mut *tx)
        .await?;

        // Stock held by LIVE claims only: active reservations whose hold
        // has not expired. Levels move only at commit, so the level row
        // alone overstates what is free — but an expired claim no longer
        // holds anything (its checkout abandoned the attempt), and nothing
        // sweeps those rows in production, so counting them would pin the
        // units forever. A row with a null expiry never expires and always
        // counts.
        let held: i32 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(quantity), 0)::int4 FROM stock_reservations \
             WHERE product_id = $1 AND location_id = $2 \
             AND variant_id IS NOT DISTINCT FROM $3 \
             AND status = 'active' \
             AND (expires_at IS NULL OR expires_at > NOW())",
        )
        .bind(reservation.product_id)
        .bind(reservation.location_id)
        .bind(reservation.variant_id)
        .fetch_one(&mut *tx)
        .await?;

        // A missing level row is zero available: refuse rather than reserve
        // stock that does not exist.
        let free = level.map(|(q,)| q).unwrap_or(0) - held;
        if free < reservation.quantity {
            // Exact counts are internal: the customer-facing error must not
            // reveal how many units are on hand (competition probes).
            return Err(Error::validation(
                "Not enough stock for the requested quantity",
            ));
        }

        // Create reservation
        let reservation_id = uuid::Uuid::new_v4();
        let expires_at = chrono::Utc::now()
            + chrono::Duration::minutes(self.config.reservation_timeout_minutes as i64);

        let reservation = sqlx::query_as::<_, StockReservation>(
            r#"
            INSERT INTO stock_reservations 
            (id, product_id, variant_id, location_id, order_id, quantity, expires_at, status)
            VALUES ($1, $2, $3, $4, $5, $6, $7, 'active')
            RETURNING *
            "#,
        )
        .bind(reservation_id)
        .bind(reservation.product_id)
        .bind(reservation.variant_id)
        .bind(reservation.location_id)
        .bind(reservation.order_id)
        .bind(reservation.quantity)
        .bind(expires_at)
        .fetch_one(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(reservation)
    }

    /// Release a reservation's claim on stock, restocking `quantity` units.
    ///
    /// This is the SINGLE restock authority for reservation-backed stock:
    /// for a COMMITTED reservation it returns the units to
    /// `available_quantity` and decrements `reserved_quantity` by the same
    /// amount, atomically with the status change, so the invariant
    /// `reserved_quantity == SUM(quantity) of committed reservations` holds.
    /// The row is locked FOR UPDATE and the restock is guarded on
    /// `status = 'committed'`, so a release fires exactly once — a second
    /// release (or one after fulfillment) is a no-op, never a double restock.
    ///
    /// A partial release (`quantity` < the reservation's remaining quantity)
    /// restocks and decrements only that many units and leaves the reservation
    /// committed for the rest. A full release transitions it to `released`.
    /// ACTIVE/EXPIRED reservations never moved stock, so releasing them just
    /// flips the status (no level change). `quantity` is clamped to the
    /// remaining quantity; the `quantity > 0` CHECK means a full release
    /// transitions the status rather than zeroing the column.
    pub async fn release_reservation(
        &self,
        reservation_id: uuid::Uuid,
        quantity: i32,
    ) -> Result<bool> {
        let mut tx = self.db.pool().begin().await?;
        let outcome = self
            .release_reservation_on(reservation_id, quantity, &mut tx)
            .await?;
        tx.commit().await?;
        Ok(outcome.changed)
    }

    /// Transaction-aware core of [`Self::release_reservation`]: runs the
    /// balanced restock on the caller's connection so it can join an existing
    /// transaction (e.g. `reconcile_order_refund`'s atomic rollback). The
    /// restock logic lives here only — release is the single restock authority.
    /// Returns whether the claim changed and the units actually moved.
    pub async fn release_reservation_on(
        &self,
        reservation_id: uuid::Uuid,
        quantity: i32,
        conn: &mut sqlx::PgConnection,
    ) -> Result<ReleaseOutcome> {
        let reservation = sqlx::query_as::<_, StockReservation>(
            "SELECT * FROM stock_reservations WHERE id = $1 FOR UPDATE",
        )
        .bind(reservation_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(reservation) = reservation else {
            return Ok(ReleaseOutcome::UNCHANGED);
        };
        match reservation.status {
            ReservationStatus::Committed => {
                let units = quantity.min(reservation.quantity);
                if units <= 0 {
                    return Ok(ReleaseOutcome::UNCHANGED);
                }
                let updated = sqlx::query(
                    r#"
                    UPDATE inventory_levels
                    SET available_quantity = available_quantity + $1,
                        reserved_quantity = reserved_quantity - $1,
                        updated_at = NOW()
                    WHERE product_id = $2 AND location_id = $3
                        AND variant_id IS NOT DISTINCT FROM $4
                    "#,
                )
                .bind(units)
                .bind(reservation.product_id)
                .bind(reservation.location_id)
                .bind(reservation.variant_id)
                .execute(&mut *conn)
                .await?;
                if updated.rows_affected() == 0 {
                    tracing::warn!(
                        reservation_id = %reservation_id,
                        product_id = %reservation.product_id,
                        variant_id = ?reservation.variant_id,
                        location_id = %reservation.location_id,
                        quantity = units,
                        "release_reservation matched no inventory_levels row; \
                         claim left committed so no phantom restock is logged"
                    );
                    return Ok(ReleaseOutcome::UNCHANGED);
                }
                if units >= reservation.quantity {
                    sqlx::query(
                        "UPDATE stock_reservations SET status = 'released', updated_at = NOW() WHERE id = $1",
                    )
                    .bind(reservation_id)
                    .execute(&mut *conn)
                    .await?;
                } else {
                    sqlx::query(
                        "UPDATE stock_reservations SET quantity = quantity - $1, updated_at = NOW() WHERE id = $2",
                    )
                    .bind(units)
                    .bind(reservation_id)
                    .execute(&mut *conn)
                    .await?;
                }
                Ok(ReleaseOutcome {
                    changed: true,
                    units_moved: units,
                })
            }
            ReservationStatus::Active | ReservationStatus::Expired => {
                sqlx::query(
                    "UPDATE stock_reservations SET status = 'released', updated_at = NOW() WHERE id = $1",
                )
                .bind(reservation_id)
                .execute(&mut *conn)
                .await?;
                Ok(ReleaseOutcome {
                    changed: true,
                    units_moved: 0,
                })
            }
            ReservationStatus::Released | ReservationStatus::Fulfilled => {
                Ok(ReleaseOutcome::UNCHANGED)
            }
        }
    }

    /// End a committed reservation's claim because the goods were fulfilled.
    ///
    /// Unlike a release, fulfillment does NOT restock: the units already left
    /// `available_quantity` at commit and now physically leave, so only
    /// `reserved_quantity` drops (available unchanged). Guarded on
    /// `status = 'committed'` and locked FOR UPDATE so it fires once. A partial
    /// fulfillment decrements only `quantity` units and leaves the rest
    /// committed; a full fulfillment transitions the reservation to `fulfilled`.
    pub async fn fulfill_reservation(
        &self,
        reservation_id: uuid::Uuid,
        quantity: i32,
    ) -> Result<bool> {
        let mut tx = self.db.pool().begin().await?;
        let fulfilled = self
            .fulfill_reservation_on(reservation_id, quantity, &mut tx)
            .await?;
        tx.commit().await?;
        Ok(fulfilled)
    }

    /// Transaction-aware core of [`Self::fulfill_reservation`]: ends a shipped
    /// claim on the caller's connection so it can join an existing transaction
    /// (e.g. the manual-fulfillment route). Only `reserved_quantity` drops;
    /// available is unchanged. Guarded on `status='committed'` + FOR UPDATE so
    /// it fires once. If the levels row is missing it returns false WITHOUT
    /// flipping the status, so the claim (and the invariant) stays intact.
    pub async fn fulfill_reservation_on(
        &self,
        reservation_id: uuid::Uuid,
        quantity: i32,
        conn: &mut sqlx::PgConnection,
    ) -> Result<bool> {
        let reservation = sqlx::query_as::<_, StockReservation>(
            "SELECT * FROM stock_reservations WHERE id = $1 FOR UPDATE",
        )
        .bind(reservation_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(reservation) = reservation else {
            return Ok(false);
        };
        if reservation.status != ReservationStatus::Committed {
            return Ok(false);
        }
        let units = quantity.min(reservation.quantity);
        if units <= 0 {
            return Ok(false);
        }
        let updated = sqlx::query(
            r#"
            UPDATE inventory_levels
            SET reserved_quantity = reserved_quantity - $1,
                updated_at = NOW()
            WHERE product_id = $2 AND location_id = $3
                AND variant_id IS NOT DISTINCT FROM $4
            "#,
        )
        .bind(units)
        .bind(reservation.product_id)
        .bind(reservation.location_id)
        .bind(reservation.variant_id)
        .execute(&mut *conn)
        .await?;
        if updated.rows_affected() == 0 {
            tracing::warn!(
                reservation_id = %reservation_id,
                product_id = %reservation.product_id,
                variant_id = ?reservation.variant_id,
                location_id = %reservation.location_id,
                quantity = units,
                "fulfill_reservation matched no inventory_levels row; \
                 claim left committed so reserved stays consistent"
            );
            return Ok(false);
        }
        if units >= reservation.quantity {
            sqlx::query(
                "UPDATE stock_reservations SET status = 'fulfilled', updated_at = NOW() WHERE id = $1",
            )
            .bind(reservation_id)
            .execute(&mut *conn)
            .await?;
        } else {
            sqlx::query(
                "UPDATE stock_reservations SET quantity = quantity - $1, updated_at = NOW() WHERE id = $2",
            )
            .bind(units)
            .bind(reservation_id)
            .execute(&mut *conn)
            .await?;
        }
        Ok(true)
    }

    /// Commit reserved stock (finalize the reservation)
    pub async fn commit_reservation(&self, reservation_id: uuid::Uuid) -> Result<bool> {
        let mut tx = self.db.pool().begin().await?;
        // Lock the row and commit only an ACTIVE reservation: a cancel racing
        // payment may already have released it, and a released/fulfilled claim
        // must not be committed onto a cancelled order.
        let reservation = sqlx::query_as::<_, StockReservation>(
            "SELECT * FROM stock_reservations WHERE id = $1 AND status = 'active' FOR UPDATE",
        )
        .bind(reservation_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(reservation) = reservation else {
            tracing::info!(
                reservation_id = %reservation_id,
                "commit_reservation found no active reservation; nothing committed"
            );
            return Ok(false);
        };

        // Lock the level row before the update below. The update's free
        // check runs under its own statement snapshot: without this lock a
        // hold that lands (under the level lock) while the update waits
        // stays invisible to it, and an expired claim could steal a unit a
        // fresh hold was already promised. Holding the lock first makes
        // the update a later statement, which sees every hold that
        // committed while this transaction waited.

        // Lock the level row before the update below. The update's free
        // check runs under its own statement snapshot: without this lock a
        // hold that lands (under the level lock) while the update waits
        // stays invisible to it, and an expired claim could steal a unit a
        // fresh hold was already promised. Holding the lock first makes
        // the update a later statement, which sees every hold that
        // committed while this transaction waited.
        let _locked_level = sqlx::query_scalar::<_, i32>(
            "SELECT available_quantity FROM inventory_levels \
             WHERE product_id = $1 AND location_id = $2 \
             AND variant_id IS NOT DISTINCT FROM $3 \
             FOR UPDATE",
        )
        .bind(reservation.product_id)
        .bind(reservation.location_id)
        .bind(reservation.variant_id)
        .fetch_optional(&mut *tx)
        .await?;

        // Update inventory levels. The commit is honoured only when the
        // units are free of every OTHER live claim (same rule the reserve
        // check applies): an expired hold that pays late must not steal a
        // unit a fresher claim already holds, while a genuinely free unit
        // is still taken by whoever pays for it. The floor keeps the level
        // non-negative even if a reservation outlived its stock (a level
        // corrected down between reserve and commit): a commit that cannot
        // be honoured fails rather than driving available below zero.
        let result = sqlx::query(
            r#"
            UPDATE inventory_levels
            SET available_quantity = available_quantity - $1,
                reserved_quantity = reserved_quantity + $1
            WHERE product_id = $2 AND location_id = $3
                AND variant_id IS NOT DISTINCT FROM $4
                AND available_quantity - COALESCE((
                    SELECT SUM(quantity) FROM stock_reservations
                    WHERE product_id = $2 AND location_id = $3
                      AND variant_id IS NOT DISTINCT FROM $4
                      AND status = 'active' AND id <> $5
                      AND (expires_at IS NULL OR expires_at > NOW())
                ), 0) >= $1
                "#,
        )
        .bind(reservation.quantity)
        .bind(reservation.product_id)
        .bind(reservation.location_id)
        .bind(reservation.variant_id)
        .bind(reservation_id)
        .execute(&mut *tx)
        .await?;

        // If no level row matched (or the floor refused the decrement),
        // leave the reservation ACTIVE rather than committing it: release
        // and fulfil refuse to flip a claim whose level row is missing, so a
        // committed claim here could never clear and would be flagged by the
        // drift report forever.
        if result.rows_affected() == 0 {
            tracing::warn!(
                reservation_id = %reservation_id,
                product_id = %reservation.product_id,
                variant_id = ?reservation.variant_id,
                location_id = %reservation.location_id,
                quantity = reservation.quantity,
                "commit_reservation matched no inventory_levels row \
                 (or available went below the requested quantity); \
                 reservation left active so it cannot become a stuck committed claim"
            );
            return Ok(false);
        }

        // Mark reservation as committed
        sqlx::query(
            "UPDATE stock_reservations SET status = 'committed', updated_at = NOW() WHERE id = $1 AND status = 'active'",
        )
        .bind(reservation_id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(true)
    }

    /// Update inventory levels (receiving new stock)
    pub async fn receive_stock(
        &self,
        product_id: uuid::Uuid,
        location_id: uuid::Uuid,
        quantity: i32,
        cost_per_unit: Option<Decimal>,
    ) -> Result<StockMovement> {
        self.receive_stock_for_variant(product_id, None, location_id, quantity, cost_per_unit)
            .await
    }

    pub async fn receive_stock_for_variant(
        &self,
        product_id: uuid::Uuid,
        variant_id: Option<uuid::Uuid>,
        location_id: uuid::Uuid,
        quantity: i32,
        cost_per_unit: Option<Decimal>,
    ) -> Result<StockMovement> {
        let mut tx = self.db.pool().begin().await?;
        // #124: lock the product row BEFORE the level write, the same order
        // as every other product+level writer. The level and movement INSERTs
        // take FK KEY SHARE locks on products: without this lock a receipt
        // racing a product-lock holder (admin edit, import, refund) can
        // deadlock — the receipt's uncommitted level insert blocks the
        // holder's level-row lock while its FK check waits on the holder's
        // product lock. One transaction also makes the level add and its
        // movement record atomic. A deleted product fails not_found (its
        // level rows cascade-deleted with it).
        let found: Option<(uuid::Uuid,)> =
            sqlx::query_as("SELECT id FROM products WHERE id = $1 FOR NO KEY UPDATE")
                .bind(product_id)
                .fetch_optional(&mut *tx)
                .await?;
        if found.is_none() {
            return Err(Error::not_found("Product not found"));
        }
        // One upsert so two concurrent first receipts cannot both insert a
        // level row: the NULL-safe unique index (migration 028) turns the
        // second insert into an add on the existing row. The conflict target
        // must match the index expression exactly.
        sqlx::query(
            r#"
            INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, incoming_quantity)
            VALUES ($1, $2, $3, $4, $5, 0)
            ON CONFLICT (product_id, COALESCE(variant_id, '00000000-0000-0000-0000-000000000000'), location_id)
            DO UPDATE SET available_quantity = inventory_levels.available_quantity + EXCLUDED.available_quantity,
                          updated_at = NOW()
            "#,
        )
        .bind(uuid::Uuid::new_v4())
        .bind(product_id)
        .bind(variant_id)
        .bind(location_id)
        .bind(quantity)
        .execute(&mut *tx)
        .await?;

        let movement_id = uuid::Uuid::new_v4();
        let movement = sqlx::query_as::<_, StockMovement>(
            r#"
            INSERT INTO stock_movements (id, product_id, variant_id, location_id, quantity, movement_type, cost_per_unit, reference)
            VALUES ($1, $2, $3, $4, $5, 'in', $6, 'stock_receipt')
            RETURNING *
            "#
        )
        .bind(movement_id)
        .bind(product_id)
        .bind(variant_id)
        .bind(location_id)
        .bind(quantity)
        .bind(cost_per_unit)
        .fetch_one(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(movement)
    }

    /// Check for low stock and trigger alerts
    pub async fn check_low_stock(&self, product_id: uuid::Uuid) -> Result<Option<LowStockAlert>> {
        let inventory = self.get_product_inventory(product_id).await?;

        let threshold = self.config.low_stock_threshold as i32;
        let critical_threshold = (threshold as f32 * 0.5) as i32; // 50% of low stock threshold

        let alert_level = if inventory.total_available <= critical_threshold {
            StockAlertLevel::Critical
        } else if inventory.total_available <= threshold {
            StockAlertLevel::Low
        } else {
            return Ok(None); // No alert needed
        };

        Ok(Some(LowStockAlert {
            product_id,
            current_stock: inventory.total_available,
            threshold,
            alert_level,
            recommended_reorder_quantity: self
                .calculate_reorder_quantity(inventory.total_available, threshold),
            created_at: chrono::Utc::now(),
        }))
    }

    /// Get active reservations that have expired
    pub async fn get_expired_reservations(&self) -> Result<Vec<StockReservation>> {
        let reservations = sqlx::query_as::<_, StockReservation>(
            r#"
            SELECT * FROM stock_reservations 
            WHERE status = 'active' AND expires_at < NOW()
            ORDER BY created_at ASC
            "#,
        )
        .fetch_all(self.db.pool())
        .await?;

        Ok(reservations)
    }

    /// Clean up expired reservations
    pub async fn cleanup_expired_reservations(&self) -> Result<i64> {
        let expired = self.get_expired_reservations().await?;
        let mut released_count = 0;

        for reservation in expired {
            // Sweep-guarded release (#130): a claim committed since the
            // unlocked list is skipped, never restocked-and-released.
            if self.release_expired_reservation(reservation.id).await? {
                released_count += 1;
            }
        }

        Ok(released_count)
    }

    /// Sweep-only release: end a reservation ONLY when it is still
    /// active/expired under the row lock (#130). The expiry sweep lists
    /// expired-active rows unlocked, then releases one by one — a payment
    /// committing the claim in that list-then-lock gap used to hit the
    /// Committed arm of `release_reservation_on`, which restocks and
    /// flips the claim to released: a paid claim cancelled by the sweep,
    /// its units handed back to available while the order expects them.
    /// A committed claim is no longer expirable — fulfilment or refund
    /// owns it — so the sweep skips it. The refund walk's committed
    /// release is untouched (a fully-refunded order must restock).
    pub async fn release_expired_reservation(&self, reservation_id: uuid::Uuid) -> Result<bool> {
        let mut tx = self.db.pool().begin().await?;
        let reservation = sqlx::query_as::<_, StockReservation>(
            "SELECT * FROM stock_reservations WHERE id = $1 FOR UPDATE",
        )
        .bind(reservation_id)
        .fetch_optional(&mut *tx)
        .await?;
        let changed = match reservation {
            Some(r)
                if matches!(
                    r.status,
                    ReservationStatus::Active | ReservationStatus::Expired
                ) =>
            {
                sqlx::query(
                    "UPDATE stock_reservations SET status = 'released', updated_at = NOW() WHERE id = $1",
                )
                .bind(reservation_id)
                .execute(&mut *tx)
                .await?;
                true
            }
            _ => false,
        };
        tx.commit().await?;
        Ok(changed)
    }

    /// Get available stock for a product (optionally a specific variant) across all locations.
    pub async fn get_available_stock_for_product(
        &self,
        product_id: uuid::Uuid,
        variant_id: Option<uuid::Uuid>,
    ) -> Result<i32> {
        let available: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(available_quantity), 0) FROM inventory_levels \
             WHERE product_id = $1 AND variant_id IS NOT DISTINCT FROM $2",
        )
        .bind(product_id)
        .bind(variant_id)
        .fetch_one(self.db.pool())
        .await?;

        Ok(i32::try_from(available).unwrap_or(i32::MAX))
    }

    /// Sellable units per (product, variant) for a batch of products, from
    /// `inventory_levels` — the same source the cart gate uses. The key's
    /// variant is NULL for the product's own (simple-product) level rows.
    /// One query for a whole page; missing entries mean no level rows (0).
    pub async fn available_stock_many(
        &self,
        product_ids: &[Uuid],
    ) -> Result<HashMap<(Uuid, Option<Uuid>), i32>> {
        if product_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<(Uuid, Option<Uuid>, i64)> = sqlx::query_as(
            "SELECT product_id, variant_id, COALESCE(SUM(available_quantity), 0) \
             FROM inventory_levels WHERE product_id = ANY($1) \
             GROUP BY product_id, variant_id",
        )
        .bind(product_ids)
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows
            .into_iter()
            .map(|(p, v, n)| ((p, v), i32::try_from(n).unwrap_or(i32::MAX)))
            .collect())
    }

    /// Helper: Get location name
    async fn get_location_name(&self, location_id: uuid::Uuid) -> Result<String> {
        let location = sqlx::query_as::<_, InventoryLocation>(
            "SELECT * FROM inventory_locations WHERE id = $1",
        )
        .bind(location_id)
        .fetch_optional(self.db.pool())
        .await?;

        Ok(location
            .map(|l| l.name)
            .unwrap_or_else(|| "Unknown".to_string()))
    }

    /// Helper: Calculate reorder quantity
    fn calculate_reorder_quantity(&self, current_stock: i32, threshold: i32) -> i32 {
        let ideal_stock = threshold * 5; // Reorder to 5x threshold
        (ideal_stock - current_stock).max(0)
    }
}

#[async_trait::async_trait]
impl crate::services::Service for InventoryService {
    async fn health_check(&self) -> Result<()> {
        // Check database connectivity
        let _ = sqlx::query("SELECT 1").fetch_one(self.db.pool()).await?;
        Ok(())
    }
}

/// Low stock alert
#[derive(Debug, Clone)]
pub struct LowStockAlert {
    pub product_id: uuid::Uuid,
    pub current_stock: i32,
    pub threshold: i32,
    pub alert_level: StockAlertLevel,
    pub recommended_reorder_quantity: i32,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, PartialEq, PartialOrd)]
pub enum StockAlertLevel {
    Low,      // Below threshold but above critical
    Critical, // Below 50% of threshold
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_inventory_config_default() {
        let config = InventoryConfig::default();
        assert_eq!(config.low_stock_threshold, 20);
        assert!(config.enable_restock_alerts);
        assert!(config.enable_reservations);
        assert_eq!(config.reservation_timeout_minutes, 30);
    }
}
