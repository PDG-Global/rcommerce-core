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

//! Pins for cross-writer serialization on inventory_levels (#124, #128):
//! every writer that touches both products and levels takes the PRODUCT row
//! lock first (product write path, admin stock edit, refund restock, stock
//! receipts, the shared level helper the Woo importer uses) — FOR NO KEY
//! UPDATE, so checkout's FK KEY SHARE inserts stay concurrent (#128);
//! refunds lock several products in sorted order. Reservation-only writers
//! (commit/release/fulfil) take no product lock, every multi-reservation
//! loop locks level rows in the SELECT's ORDER BY (product_id, variant_id,
//! location_id, id), and the refund walks its reservation AND legacy-
//! fallback keys in one sorted pass, so two orders sharing products cannot
//! take level rows in opposite orders. Concurrent first writes queue instead of racing; the
//! helper's insert is additionally DO NOTHING + re-read as defense-in-depth
//! for its public contract (reservation commits still take no product lock).
//!
//! These tests require PostgreSQL. Point `TEST_DATABASE_URL` at a scratch
//! database (default `postgres://postgres@localhost:5432/rcommerce_scratch`);
//! unreachable database => the tests skip gracefully (or fail, in CI; see
//! `rcommerce_core::skip_db_test`).
use async_trait::async_trait;
use chrono::Utc;
use rcommerce_core::{
    inventory::{InventoryConfig, InventoryService},
    order::{lifecycle::OrderEventDispatcher, OrderService},
    payment::{
        CreatePaymentRequest, Payment, PaymentGateway, PaymentSession, Refund, RefundStatus,
        WebhookEvent,
    },
    repository::{postgres::product_repository::set_level_on_hand_at_tx, Database},
    Error, Result,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use std::sync::Arc;
use tokio::sync::{Barrier, Mutex};
use uuid::Uuid;

/// Serialize this file's tests: several hold product-row locks on the shared
/// scratch DB while other writers queue behind them.
static FILE_LOCK: Mutex<()> = Mutex::const_new(());

fn test_db_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres@localhost:5432/rcommerce_scratch".to_string())
}

async fn pool() -> Option<PgPool> {
    let url = test_db_url();
    let pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            rcommerce_core::skip_db_test(format!(
                "levels-serialization tests: cannot connect to {url}: {e}"
            ));
            return None;
        }
    };
    if let Err(e) = rcommerce_core::ensure_test_migrations(&pool).await {
        rcommerce_core::skip_db_test(format!("levels-serialization tests: migration failed: {e}"));
        return None;
    }
    Some(pool)
}

/// Seed a product and a location with NO level row.
async fn seed(pool: &PgPool) -> (Uuid, Uuid) {
    let product_id = Uuid::new_v4();
    let location_id = Uuid::new_v4();
    sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'Serial Test', $2, 10, 0)")
        .bind(product_id)
        .bind(format!("serial-{product_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Serial WH', $2)")
        .bind(location_id)
        .bind(format!("SER-{}", &location_id.to_string()[..8]))
        .execute(pool)
        .await
        .unwrap();
    (product_id, location_id)
}

async fn insert_level(pool: &PgPool, product_id: Uuid, location_id: Uuid, available: i32) {
    sqlx::query(
        "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, reserved_quantity) \
         VALUES ($1, $2, NULL, $3, $4, 0)",
    )
    .bind(Uuid::new_v4())
    .bind(product_id)
    .bind(location_id)
    .bind(available)
    .execute(pool)
    .await
    .unwrap();
}

/// (row count, available sum, reserved sum) for the NULL-variant key.
async fn key_rows(pool: &PgPool, product_id: Uuid, location_id: Uuid) -> (i64, i64, i64) {
    sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT COUNT(*), COALESCE(SUM(available_quantity), 0), COALESCE(SUM(reserved_quantity), 0) \
         FROM inventory_levels WHERE product_id = $1 AND variant_id IS NULL AND location_id = $2",
    )
    .bind(product_id)
    .bind(location_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// One absolute stock SET through the REAL shared helper, in its own tx.
async fn stock_set(pool: &PgPool, product_id: Uuid, location_id: Uuid, on_hand: i32) -> Result<()> {
    let mut tx = pool.begin().await?;
    set_level_on_hand_at_tx(&mut tx, product_id, None, location_id, on_hand).await?;
    tx.commit().await?;
    Ok(())
}

/// A minimal order + one reservation row in the given status/location.
async fn seed_reservation(
    pool: &PgPool,
    product_id: Uuid,
    location_id: Uuid,
    quantity: i32,
    status: &str,
) -> Uuid {
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) \
         VALUES ($1, $2, 'serial@example.com', 'USD', 40, 40, 'confirmed', 'paid', 'pending')",
    )
    .bind(order_id)
    .bind(format!("SERRES-{order_id}"))
    .execute(pool)
    .await
    .unwrap();
    let reservation_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO stock_reservations (id, product_id, variant_id, location_id, order_id, quantity, status, expires_at) \
         VALUES ($1, $2, NULL, $3, $4, $5, $6::reservation_status, NOW() + INTERVAL '1 hour')",
    )
    .bind(reservation_id)
    .bind(product_id)
    .bind(location_id)
    .bind(order_id)
    .bind(quantity)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    reservation_id
}

/// Minimal gateway: refunds succeed, everything else is unexpected.
struct RefundGateway;

#[async_trait]
impl PaymentGateway for RefundGateway {
    fn id(&self) -> &'static str {
        "serial-refund"
    }
    fn name(&self) -> &'static str {
        "Serial Refund Gateway"
    }
    async fn create_payment(&self, _request: CreatePaymentRequest) -> Result<PaymentSession> {
        Err(Error::payment_error("unexpected create call"))
    }
    async fn confirm_payment(&self, _payment_id: &str) -> Result<Payment> {
        Err(Error::payment_error("unexpected confirm call"))
    }
    async fn capture_payment(
        &self,
        _payment_id: &str,
        _amount: Option<Decimal>,
    ) -> Result<Payment> {
        Err(Error::payment_error("unexpected capture call"))
    }
    async fn refund_payment(
        &self,
        payment_id: &str,
        amount: Option<Decimal>,
        reason: &str,
    ) -> Result<Refund> {
        Ok(Refund {
            id: format!("refund_{}", Uuid::new_v4()),
            payment_id: payment_id.to_string(),
            amount: amount.unwrap_or(Decimal::new(100, 0)),
            currency: "USD".to_string(),
            status: RefundStatus::Succeeded,
            reason: reason.to_string(),
            created_at: Utc::now(),
        })
    }
    async fn get_payment(&self, _payment_id: &str) -> Result<Payment> {
        Err(Error::payment_error("unexpected get call"))
    }
    async fn handle_webhook(&self, _payload: &[u8], _signature: &str) -> Result<WebhookEvent> {
        Err(Error::payment_error("unexpected webhook call"))
    }
}

fn refund_service(pool: &PgPool) -> OrderService {
    let gateway: Arc<dyn PaymentGateway> = Arc::new(RefundGateway);
    let resolver = Arc::new(move |_gateway: &str| -> Option<Arc<dyn PaymentGateway>> {
        Some(Arc::clone(&gateway))
    });
    OrderService::new(
        Database::new(pool.clone()),
        Box::new(RefundGateway),
        InventoryService::new(Database::new(pool.clone()), InventoryConfig::default()),
        OrderEventDispatcher::new(),
    )
    .with_payment_gateway_resolver(resolver)
}

/// The location the refund path restocks to (first active, oldest first).
async fn default_location(pool: &PgPool) -> Uuid {
    if let Some(id) = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM inventory_locations WHERE is_active = true ORDER BY created_at LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .unwrap()
    {
        return id;
    }
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Serial Default', $2)",
    )
    .bind(id)
    .bind(format!("SED-{}", &id.to_string()[..8]))
    .execute(pool)
    .await
    .unwrap();
    id
}

/// A paid order with NO reservation rows: its refund restocks through the
/// legacy fallback. `quantity` units of `product_id`, pack size 1.
async fn seed_refund_order(pool: &PgPool, product_id: Uuid, quantity: i32) -> Uuid {
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) \
         VALUES ($1, $2, 'serial@example.com', 'USD', 100, 100, 'confirmed', 'paid', 'pending')",
    )
    .bind(order_id)
    .bind(format!("SERREF-{order_id}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO order_items (order_id, product_id, title, quantity, price, total, pack_size) \
         VALUES ($1, $2, 'Serial Item', $3, 10, 100, 1)",
    )
    .bind(order_id)
    .bind(product_id)
    .bind(quantity)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) \
         VALUES ($1, $2, 100, 'USD', 'paid', 'serial-refund', $3)",
    )
    .bind(Uuid::new_v4())
    .bind(order_id)
    .bind(format!("intent_{order_id}"))
    .execute(pool)
    .await
    .unwrap();
    order_id
}

/// Two (and every 5th iteration three) concurrent FIRST imports through the
/// shared helper must all succeed and leave one row: the product-row lock
/// queues them, the loser derives from the winner's committed row. With the
/// lock removed AND a plain INSERT, losers fail 23505.
#[tokio::test]
async fn concurrent_first_imports_one_row() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };

    for iteration in 0..30 {
        let (product_id, location_id) = seed(&pool).await;
        let values: &[i32] = if iteration % 5 == 0 {
            &[5, 7, 9]
        } else {
            &[5, 7]
        };
        let barrier = Arc::new(Barrier::new(values.len()));
        let mut handles = Vec::new();
        for &on_hand in values {
            let pool = pool.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                stock_set(&pool, product_id, location_id, on_hand).await
            }));
        }
        for handle in handles {
            handle
                .await
                .unwrap()
                .unwrap_or_else(|e| panic!("first import failed on iteration {iteration}: {e}"));
        }
        let (count, available, reserved) = key_rows(&pool, product_id, location_id).await;
        assert_eq!(count, 1, "iteration {iteration}: one row");
        assert_eq!(reserved, 0, "no committed claims exist");
        assert!(
            values.contains(&(available as i32)),
            "iteration {iteration}: available {available} must be one of the SET values {values:?}"
        );
    }
}

/// A refund restock racing an absolute stock SET on a MISSING level row must
/// not deadlock: both take the product lock first. The overlap is forced —
/// a held product-row lock parks both writers, and on release the unfixed
/// refund (level→product) deadlocks against the SET (product→level): one
/// gets 40P01. With the pre-lock both queue cleanly and both succeed.
#[tokio::test]
async fn refund_races_stock_set_missing_row() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };

    for iteration in 0..10 {
        let location_id = default_location(&pool).await;
        let (product_id, _) = seed(&pool).await;
        let order_id = seed_refund_order(&pool, product_id, 2).await;

        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM products WHERE id = $1 FOR UPDATE")
            .bind(product_id)
            .execute(&mut *hold)
            .await
            .unwrap();

        let pool_r = pool.clone();
        let refund = tokio::spawn(async move {
            refund_service(&pool_r)
                .refund_order(order_id, None, "serial race".to_string())
                .await
        });
        let pool_s = pool.clone();
        let set =
            tokio::spawn(async move { stock_set(&pool_s, product_id, location_id, 10).await });

        // Both writers reach their first lock while the product row is held.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        hold.commit().await.unwrap();

        refund
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("refund deadlocked/failed on iteration {iteration}: {e}"));
        set.await
            .unwrap()
            .unwrap_or_else(|e| panic!("stock set failed on iteration {iteration}: {e}"));

        let (count, available, _) = key_rows(&pool, product_id, location_id).await;
        assert_eq!(count, 1, "iteration {iteration}: one row");
        // SET-then-restock: 10 + 2 = 12; restock-then-SET: 10 (absolute).
        assert!(
            available == 10 || available == 12,
            "iteration {iteration}: unexpected available {available}"
        );
    }
}

/// Two refunds sharing TWO products (item order reversed between the orders)
/// must not deadlock each other: the pre-lock takes product rows in sorted
/// order, so both refunds lock in the same sequence.
#[tokio::test]
async fn concurrent_refunds_shared_products_no_deadlock() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let location_id = default_location(&pool).await;

    for iteration in 0..15 {
        let (product_a, _) = seed(&pool).await;
        let (product_b, _) = seed(&pool).await;
        let order_1 = seed_refund_order(&pool, product_a, 1).await;
        sqlx::query(
            "INSERT INTO order_items (order_id, product_id, title, quantity, price, total, pack_size) \
             VALUES ($1, $2, 'Serial Item B', 1, 10, 10, 1)",
        )
        .bind(order_1)
        .bind(product_b)
        .execute(&pool)
        .await
        .unwrap();
        let order_2 = seed_refund_order(&pool, product_b, 1).await;
        sqlx::query(
            "INSERT INTO order_items (order_id, product_id, title, quantity, price, total, pack_size) \
             VALUES ($1, $2, 'Serial Item A', 1, 10, 10, 1)",
        )
        .bind(order_2)
        .bind(product_a)
        .execute(&pool)
        .await
        .unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for order_id in [order_1, order_2] {
            let pool = pool.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                let service = refund_service(&pool);
                barrier.wait().await;
                service
                    .refund_order(order_id, None, "serial shared".to_string())
                    .await
            }));
        }
        for handle in handles {
            handle.await.unwrap().unwrap_or_else(|e| {
                panic!("shared-product refund failed on iteration {iteration}: {e}")
            });
        }
        for product_id in [product_a, product_b] {
            let (count, available, _) = key_rows(&pool, product_id, location_id).await;
            assert_eq!(count, 1, "iteration {iteration}: one row per product");
            assert_eq!(available, 2, "each product restocked once per order");
        }
    }
}

/// The committed sum is per LOCATION: claims at another location must not be
/// subtracted from this location's SET (mutant: drop the location filter).
#[tokio::test]
async fn multi_location_committed_sum() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_1) = seed(&pool).await;
    let (_, location_2) = seed(&pool).await;
    insert_level(&pool, product_id, location_1, 20).await;
    insert_level(&pool, product_id, location_2, 30).await;
    seed_reservation(&pool, product_id, location_1, 4, "committed").await;
    seed_reservation(&pool, product_id, location_2, 6, "committed").await;

    stock_set(&pool, product_id, location_1, 10).await.unwrap();

    assert_eq!(
        key_rows(&pool, product_id, location_1).await,
        (1, 6, 4),
        "available = 10 − 4 (this location's claim only), reserved healed to 4"
    );
    assert_eq!(
        key_rows(&pool, product_id, location_2).await,
        (1, 30, 0),
        "the other location's row is untouched"
    );
}

/// ACTIVE holds are not subtracted: only committed claims reduce available
/// (mutant: include active holds in the sum).
#[tokio::test]
async fn active_holds_not_subtracted() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    insert_level(&pool, product_id, location_id, 20).await;
    seed_reservation(&pool, product_id, location_id, 3, "active").await;
    seed_reservation(&pool, product_id, location_id, 2, "committed").await;

    stock_set(&pool, product_id, location_id, 10).await.unwrap();

    assert_eq!(
        key_rows(&pool, product_id, location_id).await,
        (1, 8, 2),
        "available = 10 − 2 committed; the active hold of 3 is not a claim"
    );
}

/// An absolute SET racing a reservation COMMIT converges: both orders give
/// available = on_hand − committed, reserved = committed. The level-row
/// FOR UPDATE is what makes the sum safe (mutant: remove it → lost claim).
#[tokio::test]
async fn set_races_commit_converges() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };

    for iteration in 0..30 {
        let (product_id, location_id) = seed(&pool).await;
        insert_level(&pool, product_id, location_id, 10).await;
        let reservation_id = seed_reservation(&pool, product_id, location_id, 3, "active").await;

        let barrier = Arc::new(Barrier::new(2));
        let pool_s = pool.clone();
        let barrier_s = Arc::clone(&barrier);
        let set = tokio::spawn(async move {
            barrier_s.wait().await;
            stock_set(&pool_s, product_id, location_id, 10).await
        });
        let pool_c = pool.clone();
        let commit = tokio::spawn(async move {
            let service = InventoryService::new(Database::new(pool_c), InventoryConfig::default());
            barrier.wait().await;
            service.commit_reservation(reservation_id).await
        });

        set.await
            .unwrap()
            .unwrap_or_else(|e| panic!("SET failed on iteration {iteration}: {e}"));
        assert!(
            commit
                .await
                .unwrap()
                .unwrap_or_else(|e| panic!("commit failed on iteration {iteration}: {e}")),
            "the active reservation must commit"
        );
        assert_eq!(
            key_rows(&pool, product_id, location_id).await,
            (1, 7, 3),
            "iteration {iteration}: available = 10 − 3, reserved = 3, whichever order won"
        );
    }
}

/// A stock RECEIPT racing the helper's FIRST insert: both are product-first
/// since #124 (the receipt's product lock also closes the FK KEY SHARE edge
/// its level/movement INSERTs would otherwise open against a product-lock
/// holder). One row, available in {SET, SET+receipt}; removing either
/// product lock deadlocks this pair.
#[tokio::test]
async fn receipt_races_import_first_insert() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };

    for iteration in 0..50 {
        let (product_id, location_id) = seed(&pool).await;
        let barrier = Arc::new(Barrier::new(2));
        let pool_r = pool.clone();
        let barrier_r = Arc::clone(&barrier);
        let receipt = tokio::spawn(async move {
            let service = InventoryService::new(Database::new(pool_r), InventoryConfig::default());
            barrier_r.wait().await;
            service
                .receive_stock_for_variant(product_id, None, location_id, 3, None)
                .await
        });
        let pool_s = pool.clone();
        let set = tokio::spawn(async move {
            barrier.wait().await;
            stock_set(&pool_s, product_id, location_id, 7).await
        });

        receipt
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("receipt failed on iteration {iteration}: {e}"));
        set.await
            .unwrap()
            .unwrap_or_else(|e| panic!("SET failed on iteration {iteration}: {e}"));
        let (count, available, reserved) = key_rows(&pool, product_id, location_id).await;
        assert_eq!(count, 1, "iteration {iteration}: one row");
        assert_eq!(reserved, 0);
        // SET-then-receipt: 7 + 3 = 10; receipt-then-SET: 7 (absolute).
        assert!(
            available == 7 || available == 10,
            "iteration {iteration}: unexpected available {available}"
        );
    }
}

/// Staged FIRST-INSERT race: an absolute SET through the real helper vs a
/// refund's legacy restock on a product with NO level row yet. Reworked for
/// #128: under FOR NO KEY UPDATE the old FK KEY SHARE edge is gone (a level
/// INSERT no longer queues behind a product lock), so this pin now stages
/// both writers on the held PRODUCT lock with pg_locks gates and asserts
/// convergence: one row, available in {10, 12}, both writers succeed, no
/// deadlock. Removing the refund's product PRE-LOCK reddens it: the refund's
/// upsert then holds the uncommitted level row while its products bump parks
/// on the hold; if the SET wins the product grant it parks on that level row
/// while the refund parks on the SET's product lock — a cycle (40P01).
/// Removing the helper's own product lock reddens the staging gate (the SET
/// no longer queues on the product row): the pin holds the uniform
/// product->level contract itself, not just the final state.
#[tokio::test]
async fn first_set_races_refund_restock_converges() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };

    for iteration in 0..10 {
        let location_id = default_location(&pool).await;
        let (product_id, _) = seed(&pool).await;
        let order_id = seed_refund_order(&pool, product_id, 2).await;

        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM products WHERE id = $1 FOR NO KEY UPDATE")
            .bind(product_id)
            .execute(&mut *hold)
            .await
            .unwrap();

        let pool_r = pool.clone();
        let refund = tokio::spawn(async move {
            refund_service(&pool_r)
                .refund_order(order_id, None, "serial staged".to_string())
                .await
        });
        let pool_s = pool.clone();
        let set =
            tokio::spawn(async move { stock_set(&pool_s, product_id, location_id, 10).await });
        // Gate: BOTH writers parked on the held product lock (the refund's
        // pre-lock and the helper's lock_product). With the refund pre-lock
        // removed the refund instead parks on its products BUMP after the
        // upsert — still a products wait, so the gate fires either way and
        // the cycle (when the SET wins the grant) reddens the assertions.
        let waits = || async {
            let n: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
                 WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
                 AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
                 AND a.query ILIKE '%products%'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            n
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while waits().await < 2 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            waits().await >= 2,
            "iteration {iteration}: both writers must park on the product lock"
        );
        hold.commit().await.unwrap();

        refund
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("refund failed on iteration {iteration}: {e}"));
        set.await
            .unwrap()
            .unwrap_or_else(|e| panic!("stock set failed on iteration {iteration}: {e}"));
        let (count, available, _) = key_rows(&pool, product_id, location_id).await;
        assert_eq!(count, 1, "iteration {iteration}: one row");
        assert!(
            available == 10 || available == 12,
            "iteration {iteration}: unexpected available {available}"
        );
    }
}

/// Pathological data must fail fast, not spin: a hand-made level row whose
/// variant_id is the literal nil UUID collides on the index's COALESCE
/// expression with the NULL-variant key, but the helper's IS NOT DISTINCT
/// FROM re-read can never match it. Without the retry cap the helper loops
/// forever HOLDING the product lock, blocking checkout on that product
/// (base failed fast with 23505). The cap turns it into a prompt error.
#[tokio::test]
async fn nil_variant_row_fails_fast_not_spins() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    sqlx::query("INSERT INTO product_variants (id, product_id, title, price) VALUES ($1, $2, 'nil', 10.00) ON CONFLICT (id) DO NOTHING")
        .bind(Uuid::nil())
        .bind(product_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, reserved_quantity) \
         VALUES ($1, $2, $3, $4, 5, 0)",
    )
    .bind(Uuid::new_v4())
    .bind(product_id)
    .bind(Uuid::nil())
    .bind(location_id)
    .execute(&pool)
    .await
    .unwrap();

    let pool2 = pool.clone();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), async move {
        stock_set(&pool2, product_id, location_id, 9).await
    })
    .await;
    match outcome {
        Ok(Err(_)) => {} // bounded retries -> prompt error, lock released
        Ok(Ok(())) => panic!("the SET must not claim success against a row it cannot match"),
        Err(_) => panic!("the helper spun past the retry cap on a nil-variant row (cap removed?)"),
    }
    let avail: i32 = sqlx::query_scalar(
        "SELECT available_quantity FROM inventory_levels \
         WHERE product_id = $1 AND variant_id = $2 AND location_id = $3",
    )
    .bind(product_id)
    .bind(Uuid::nil())
    .bind(location_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(avail, 5, "the nil row is untouched");
}

/// Receipt atomicity: when the movement record cannot be written, the level
/// add must roll back with it (one transaction). A test CHECK constraint
/// forces the movement INSERT to fail AFTER the level upsert; moving the
/// movement write outside the transaction leaves the level add committed
/// and reddens this pin.
#[tokio::test]
async fn receipt_movement_failure_rolls_back_level() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    insert_level(&pool, product_id, location_id, 4).await;
    // Scope the constraint to THIS pin's fresh product so validating it can
    // never collide with movements other suites already wrote to the shared
    // stock_movements table (#128 review).
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE stock_movements ADD CONSTRAINT rc128_receipt_pin \
         CHECK (quantity < 1000 OR product_id <> '{product_id}')",
    )))
    .execute(&pool)
    .await
    .unwrap();
    let service = InventoryService::new(Database::new(pool.clone()), InventoryConfig::default());
    let result = service
        .receive_stock_for_variant(product_id, None, location_id, 1000, None)
        .await;
    // Drop the constraint BEFORE asserting so a failure cannot poison the
    // shared scratch DB for other suites.
    sqlx::query("ALTER TABLE stock_movements DROP CONSTRAINT rc128_receipt_pin")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        result.is_err(),
        "the movement must fail under the pin constraint"
    );
    let (count, available, _) = key_rows(&pool, product_id, location_id).await;
    assert_eq!(count, 1);
    assert_eq!(
        available, 4,
        "the level add must roll back with the failed movement"
    );
    let movements: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM stock_movements WHERE product_id = $1")
            .bind(product_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(movements, 0);
}

/// #128 headline: the product serialization lock is FOR NO KEY UPDATE, so a
/// checkout reservation INSERT (FK KEY SHARE on products) does NOT queue
/// behind a writer holding the product lock. Staging: the helper's SET parks
/// on a held LEVEL row while holding the product lock; a reservation INSERT
/// must complete during that park. Reverting any product lock to FOR UPDATE
/// reddens this pin (the INSERT queues and the completion gate panics).
#[tokio::test]
async fn checkout_insert_proceeds_under_product_lock() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    insert_level(&pool, product_id, location_id, 5).await;
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) \
         VALUES ($1, $2, 'serial@example.com', 'USD', 10, 10, 'confirmed', 'paid', 'pending')",
    )
    .bind(order_id)
    .bind(format!("SERFK-{order_id}"))
    .execute(&pool)
    .await
    .unwrap();

    let mut hold = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT id FROM inventory_levels WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL FOR UPDATE",
    )
    .bind(product_id)
    .bind(location_id)
    .execute(&mut *hold)
    .await
    .unwrap();

    let pool_s = pool.clone();
    let set = tokio::spawn(async move { stock_set(&pool_s, product_id, location_id, 10).await });
    // Gate: the SET is parked on the held level row, holding the product lock.
    let waits = || async {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
             WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
             AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
             AND a.query ILIKE '%inventory_levels%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        n
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while waits().await < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(waits().await >= 1, "SET never parked on the held level row");

    let pool_r = pool.clone();
    let insert = tokio::spawn(async move {
        sqlx::query(
            "INSERT INTO stock_reservations (id, product_id, variant_id, location_id, order_id, quantity, status, expires_at) \
             VALUES ($1, $2, NULL, $3, $4, 1, 'committed', NOW() + INTERVAL '1 hour')",
        )
        .bind(Uuid::new_v4())
        .bind(product_id)
        .bind(location_id)
        .bind(order_id)
        .execute(&pool_r)
        .await
    });
    // The INSERT must finish WHILE the SET holds the product lock: with
    // FOR UPDATE the FK KEY SHARE check queues behind it and this times out.
    let done = tokio::time::timeout(std::time::Duration::from_secs(5), insert).await;
    assert!(
        done.is_ok(),
        "reservation INSERT queued behind the product lock — FOR NO KEY UPDATE reverted?"
    );
    done.unwrap().unwrap().unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM stock_reservations WHERE order_id = $1")
        .bind(order_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        n, 1,
        "the reservation landed while the product lock was held"
    );

    hold.commit().await.unwrap();
    set.await.unwrap().unwrap();
    let (count, available, reserved) = key_rows(&pool, product_id, location_id).await;
    assert_eq!(count, 1);
    assert_eq!(available, 9, "SET derives 10 - the committed claim");
    assert_eq!(reserved, 1);
}

/// The bounded retry must resolve a NORMAL race on attempt 2: an unlocked
/// writer creates the level row between the helper's SELECT and INSERT; DO
/// NOTHING waits out the racer's transaction, and the next attempt's locked
/// re-read derives from the committed claims. A cap of 1 reddens this pin
/// (the legitimate race errors out); a plain INSERT reddens it with 23505.
/// Only stageable under FOR NO KEY UPDATE: plain FOR UPDATE would park the
/// helper at lock_product behind the racer's FK KEY SHARE instead.
#[tokio::test]
async fn first_set_retry_derives_after_racing_insert() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    // A committed claim with NO level row yet: the SET must derive from it.
    let _reservation_id = seed_reservation(&pool, product_id, location_id, 2, "committed").await;

    let mut racer = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, reserved_quantity) \
         VALUES ($1, $2, NULL, $3, 8, 2)",
    )
    .bind(Uuid::new_v4())
    .bind(product_id)
    .bind(location_id)
    .execute(&mut *racer)
    .await
    .unwrap();

    let pool_s = pool.clone();
    let set = tokio::spawn(async move { stock_set(&pool_s, product_id, location_id, 10).await });
    // Gate: the helper's INSERT DO NOTHING is parked on the racer's
    // speculative insertion lock (its SELECT saw no committed row).
    let waits = || async {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
             WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
             AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
             AND a.query ILIKE '%inventory_levels%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        n
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while waits().await < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        waits().await >= 1,
        "helper never reached the INSERT conflict wait"
    );

    racer.commit().await.unwrap();
    set.await
        .unwrap()
        .unwrap_or_else(|e| panic!("the retry must resolve a normal race on attempt 2: {e}"));
    let (count, available, reserved) = key_rows(&pool, product_id, location_id).await;
    assert_eq!(count, 1);
    assert_eq!(available, 8, "SET derives 10 - 2 committed");
    assert_eq!(reserved, 2);
}

/// #128: an ACTIVE reservation committing during its order's refund must not
/// strand a unit. The refund snapshot sees ACTIVE; the commit lands while the
/// refund parks on the product pre-lock; the walk's release re-reads the row
/// under its lock, finds COMMITTED, and restocks. Filtering the walk to
/// committed-only (base) reddens this pin: available 9 / reserved 1 forever.
#[tokio::test]
async fn commit_during_refund_restocks_not_strands() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    insert_level(&pool, product_id, location_id, 10).await;
    let reservation_id = seed_reservation(&pool, product_id, location_id, 1, "active").await;
    let order_id: Uuid =
        sqlx::query_scalar("SELECT order_id FROM stock_reservations WHERE id = $1")
            .bind(reservation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    // seed_reservation creates no payment row; refund_order needs one to
    // refund through the gateway before reconcile runs.
    sqlx::query(
        "INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) \
         VALUES ($1, $2, 40, 'USD', 'paid', 'serial-refund', $3)",
    )
    .bind(Uuid::new_v4())
    .bind(order_id)
    .bind(format!("intent_{order_id}"))
    .execute(&pool)
    .await
    .unwrap();

    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM products WHERE id = $1 FOR NO KEY UPDATE")
        .bind(product_id)
        .execute(&mut *hold)
        .await
        .unwrap();

    let pool_r = pool.clone();
    let refund = tokio::spawn(async move {
        refund_service(&pool_r)
            .refund_order(order_id, None, "staged commit race".to_string())
            .await
    });
    // Gate: the refund is parked on the held PRODUCT lock — its reservation
    // snapshot (ACTIVE) is already read.
    let waits = || async {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
             WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
             AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
             AND a.query ILIKE '%FROM products%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        n
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while waits().await < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        waits().await >= 1,
        "refund never parked on the product pre-lock"
    );

    // The commit takes no product lock and lands while the refund is parked.
    let inv = InventoryService::new(Database::new(pool.clone()), InventoryConfig::default());
    assert!(inv.commit_reservation(reservation_id).await.unwrap());

    hold.commit().await.unwrap();
    refund.await.unwrap().unwrap();
    let (count, available, reserved) = key_rows(&pool, product_id, location_id).await;
    assert_eq!(count, 1);
    assert_eq!(
        available, 10,
        "the committed unit must be restocked, not stranded"
    );
    assert_eq!(reserved, 0);
    let status: String =
        sqlx::query_scalar("SELECT status::text FROM stock_reservations WHERE id = $1")
            .bind(reservation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "released");
}

/// Two reservations on ONE level key (same product, NULL variant, location):
/// R1 committed, R2 active. The refund walk holds its level locks to the end
/// of the transaction, so without the per-group reservation pre-lock it holds
/// L from R1's restock while acquiring R2 — and a commit of R2 holds R2 and
/// wants L: a forced 40P01 cycle (review probe: refund dies, the order stays
/// un-refunded after the gateway settled). With the pre-lock the commit queues
/// on R2 before holding anything the walk wants, then finds it released.
/// Staged: hold L, park the refund's restock on it, park the commit behind,
/// release. Both writers must succeed; final state fully restocked.
#[tokio::test]
async fn refund_races_commit_two_reservations_same_key_no_deadlock() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };

    for _iteration in 0..10 {
        let (product_id, location_id) = seed(&pool).await;
        insert_level(&pool, product_id, location_id, 10).await;
        // R1 committed qty 2: its commit already moved avail 10->8, res 0->2.
        sqlx::query(
            "UPDATE inventory_levels SET available_quantity = 8, reserved_quantity = 2 \
             WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL",
        )
        .bind(product_id)
        .bind(location_id)
        .execute(&pool)
        .await
        .unwrap();
        let r1 = seed_reservation(&pool, product_id, location_id, 2, "committed").await;
        let order_id: Uuid =
            sqlx::query_scalar("SELECT order_id FROM stock_reservations WHERE id = $1")
                .bind(r1)
                .fetch_one(&pool)
                .await
                .unwrap();
        // R2 active qty 1 on the SAME order and key (a second line for the
        // same product); active holds have not moved stock yet.
        // #131: force r2 > r1. The walk locks reservations in id order; with
        // r2 < r1 the no-pre-lock mutant releases R2 (active, no level touch)
        // before parking on L and no cycle forms — the kill was draw-dependent.
        // Forcing r2 above r1 makes it deterministic (pre-lock removal dies
        // 40P01 on stock_reservations every iteration).
        let r2 = loop {
            let candidate = Uuid::new_v4();
            if candidate > r1 {
                break candidate;
            }
        };
        sqlx::query(
            "INSERT INTO stock_reservations (id, product_id, variant_id, location_id, order_id, quantity, status, expires_at) \
             VALUES ($1, $2, NULL, $3, $4, 1, 'active', NOW() + INTERVAL '1 hour')",
        )
        .bind(r2)
        .bind(product_id)
        .bind(location_id)
        .bind(order_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) \
             VALUES ($1, $2, 40, 'USD', 'paid', 'serial-refund', $3)",
        )
        .bind(Uuid::new_v4())
        .bind(order_id)
        .bind(format!("intent_{order_id}"))
        .execute(&pool)
        .await
        .unwrap();

        let mut hold = pool.begin().await.unwrap();
        sqlx::query(
            "SELECT id FROM inventory_levels WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL FOR UPDATE",
        )
        .bind(product_id)
        .bind(location_id)
        .execute(&mut *hold)
        .await
        .unwrap();

        let pool_r = pool.clone();
        let refund = tokio::spawn(async move {
            refund_service(&pool_r)
                .refund_order(order_id, None, "staged same-key commit race".to_string())
                .await
        });
        // Gate 1: the refund's R1 restock is parked on the held level row.
        let refund_parked = || async {
            let n: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
                 WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
                 AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
                 AND a.query ILIKE '%available_quantity + $1%'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            n
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if refund_parked().await >= 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "refund restock never parked on the held level row"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // Commit R2 while the refund is parked: with the group pre-lock it
        // queues on R2 (its SELECT); without it, it takes R2 and queues on L.
        let pool_c = pool.clone();
        let commit = tokio::spawn(async move {
            let inv = InventoryService::new(Database::new(pool_c), InventoryConfig::default());
            inv.commit_reservation(r2).await
        });
        let commit_parked = || async {
            let n: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
                 WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
                 AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
                 AND (a.query ILIKE '%available_quantity - $1%' \
                      OR a.query ILIKE '%FROM stock_reservations WHERE id%')",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            n
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if commit_parked().await >= 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "commit never parked behind the refund"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        hold.commit().await.unwrap();
        // Both writers must succeed: a 40P01 on either side fails here.
        refund.await.unwrap().unwrap();
        let committed = commit.await.unwrap().unwrap();
        assert!(
            !committed,
            "the refund released R2 first; the commit must find no active claim"
        );
        let (count, available, reserved) = key_rows(&pool, product_id, location_id).await;
        assert_eq!(count, 1);
        assert_eq!(available, 10, "R1's committed units must be restocked");
        assert_eq!(reserved, 0);
        for rid in [r1, r2] {
            let status: String =
                sqlx::query_scalar("SELECT status::text FROM stock_reservations WHERE id = $1")
                    .bind(rid)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(status, "released");
        }
    }
}

/// #131 (G2): a RELEASED claim must never commit. The refund has fully
/// landed (reservation released, stock restocked); commit_reservation
/// afterwards must no-op. Removing `AND status = 'active'` from the locked
/// SELECT reddens this pin: the released row is found, the level moves
/// (9/1) and the claim is committed onto a refunded order. (The same guard
/// on the final UPDATE is belt-and-braces: the SELECT's guard plus its row
/// lock already exclude every non-active row, so an UPDATE-only removal is
/// behaviourally equivalent — verified empirically, not killable here.)
#[tokio::test]
async fn release_then_commit_no_ops() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    insert_level(&pool, product_id, location_id, 10).await;
    let reservation_id = seed_reservation(&pool, product_id, location_id, 1, "active").await;
    let order_id: Uuid =
        sqlx::query_scalar("SELECT order_id FROM stock_reservations WHERE id = $1")
            .bind(reservation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    // seed_reservation creates no payment row; refund_order needs one.
    sqlx::query(
        "INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) \
         VALUES ($1, $2, 40, 'USD', 'paid', 'serial-refund', $3)",
    )
    .bind(Uuid::new_v4())
    .bind(order_id)
    .bind(format!("intent_{order_id}"))
    .execute(&pool)
    .await
    .unwrap();

    refund_service(&pool)
        .refund_order(order_id, None, "release-then-commit".to_string())
        .await
        .unwrap();
    let (count, available, reserved) = key_rows(&pool, product_id, location_id).await;
    assert_eq!(
        (count, available, reserved),
        (1, 10, 0),
        "the refund released the active claim (no stock had moved)"
    );
    let status: String =
        sqlx::query_scalar("SELECT status::text FROM stock_reservations WHERE id = $1")
            .bind(reservation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "released");

    let inv = InventoryService::new(Database::new(pool.clone()), InventoryConfig::default());
    let committed = inv.commit_reservation(reservation_id).await.unwrap();
    assert!(!committed, "a released claim must not commit");
    let (count, available, reserved) = key_rows(&pool, product_id, location_id).await;
    assert_eq!(
        (count, available, reserved),
        (1, 10, 0),
        "commit after release must move no stock"
    );
    let status: String =
        sqlx::query_scalar("SELECT status::text FROM stock_reservations WHERE id = $1")
            .bind(reservation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "released", "the claim must stay released");
}

/// #131 (RR1): release_reservation_on's re-read must stay under FOR UPDATE.
/// Staged: a commit tx holds the reservation row and has already moved the
/// level (9/1); the public release parks on the row lock; the commit flips
/// the claim to committed and lands; the release's locked re-read then sees
/// COMMITTED and restocks exactly once (10/0, released). Dropping the
/// re-read's FOR UPDATE reddens the staging gate (the release never parks)
/// and the final state: it reads the in-flight ACTIVE snapshot, flips the
/// claim without restocking, and the commit's level move strands a unit.
/// The public release path is where the re-read lock is load-bearing: the
/// refund walk's group pre-lock already holds the row before calling it.
#[tokio::test]
async fn commit_in_flight_release_restocks_exactly_once() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    insert_level(&pool, product_id, location_id, 10).await;
    let reservation_id = seed_reservation(&pool, product_id, location_id, 1, "active").await;

    // A commit in flight: holds the reservation row, level already moved.
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM stock_reservations WHERE id = $1 AND status = 'active' FOR UPDATE")
        .bind(reservation_id)
        .execute(&mut *hold)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE inventory_levels SET available_quantity = available_quantity - 1, \
         reserved_quantity = reserved_quantity + 1 \
         WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL",
    )
    .bind(product_id)
    .bind(location_id)
    .execute(&mut *hold)
    .await
    .unwrap();

    let pool_r = pool.clone();
    let release = tokio::spawn(async move {
        InventoryService::new(Database::new(pool_r), InventoryConfig::default())
            .release_reservation(reservation_id, 1)
            .await
    });
    // Gate: the release's locked re-read is parked on the held reservation row.
    let waits = || async {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
             WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
             AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
             AND a.query ILIKE '%stock_reservations WHERE id%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        n
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while waits().await < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        waits().await >= 1,
        "release never parked on the held reservation row — re-read FOR UPDATE dropped?"
    );

    sqlx::query(
        "UPDATE stock_reservations SET status = 'committed' WHERE id = $1 AND status = 'active'",
    )
    .bind(reservation_id)
    .execute(&mut *hold)
    .await
    .unwrap();
    hold.commit().await.unwrap();
    assert!(
        release.await.unwrap().unwrap(),
        "the committed claim must restock"
    );
    let (count, available, reserved) = key_rows(&pool, product_id, location_id).await;
    assert_eq!(
        (count, available, reserved),
        (1, 10, 0),
        "restock exactly once, no stranded unit"
    );
    let status: String =
        sqlx::query_scalar("SELECT status::text FROM stock_reservations WHERE id = $1")
            .bind(reservation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "released");
}

/// #131: the refund's product PRE-LOCK must stay FOR NO KEY UPDATE. Staged
/// like checkout_insert_proceeds_under_product_lock but on the refund: the
/// legacy restock parks on a held LEVEL row while the refund holds the
/// product pre-lock; a reservation INSERT (FK KEY SHARE on products) must
/// still complete. Reverting the pre-lock to FOR UPDATE reddens it: the
/// INSERT queues behind the refund's product lock and times out.
#[tokio::test]
async fn refund_prelock_lets_reservation_insert_proceed() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, _seed_location) = seed(&pool).await;
    // The legacy restock resolves the DEFAULT location (first active by
    // created_at), not seed's fresh one — stage the hold on that key.
    let location_id = default_location(&pool).await;
    insert_level(&pool, product_id, location_id, 5).await;
    let order_id = seed_refund_order(&pool, product_id, 2).await;

    let mut hold = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT id FROM inventory_levels WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL FOR UPDATE",
    )
    .bind(product_id)
    .bind(location_id)
    .execute(&mut *hold)
    .await
    .unwrap();

    let pool_r = pool.clone();
    let refund = tokio::spawn(async move {
        refund_service(&pool_r)
            .refund_order(order_id, None, "staged pre-lock race".to_string())
            .await
    });
    // Gate: the refund's legacy restock is parked on the held level row,
    // holding the product pre-lock.
    let waits = || async {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
             WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
             AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
             AND a.query ILIKE '%inventory_levels%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        n
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while waits().await < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        waits().await >= 1,
        "refund restock never parked on the held level row"
    );

    let pool_i = pool.clone();
    let insert = tokio::spawn(async move {
        sqlx::query(
            "INSERT INTO stock_reservations (id, product_id, variant_id, location_id, order_id, quantity, status, expires_at) \
             VALUES ($1, $2, NULL, $3, $4, 1, 'committed', NOW() + INTERVAL '1 hour')",
        )
        .bind(Uuid::new_v4())
        .bind(product_id)
        .bind(location_id)
        .bind(order_id)
        .execute(&pool_i)
        .await
    });
    // The INSERT must finish WHILE the refund holds the product pre-lock:
    // with FOR UPDATE the FK KEY SHARE check queues behind it and times out.
    let done = tokio::time::timeout(std::time::Duration::from_secs(5), insert).await;
    assert!(
        done.is_ok(),
        "reservation INSERT queued behind the refund's product pre-lock — FOR UPDATE reverted?"
    );
    done.unwrap().unwrap().unwrap();

    hold.commit().await.unwrap();
    refund.await.unwrap().unwrap();
    let (count, available, reserved) = key_rows(&pool, product_id, location_id).await;
    assert_eq!(count, 1);
    assert_eq!(available, 7, "legacy restock returns the 2 refunded units");
    assert_eq!(reserved, 0);
}

/// #131: the shared SET helper's product lock must mutually exclude. Two
/// concurrent first-import SETs on one product: A parks on a racer's
/// uncommitted level row HOLDING the product lock; B's lock_product must
/// then park on the PRODUCT row. With the helper lock as FOR SHARE, B's
/// FOR SHARE is compatible with A's and sails through to the same level
/// INSERT — the product-row gate never fires (and two "lock holders"
/// derive concurrently). The checkout-concurrency pin cannot catch this:
/// FK KEY SHARE also conflicts with FOR SHARE, so it stays green.
#[tokio::test]
async fn concurrent_helper_sets_serialize_on_product_lock() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;

    // Racer: an uncommitted level row for the same key (no committed row yet).
    let mut racer = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, reserved_quantity) \
         VALUES ($1, $2, NULL, $3, 8, 0)",
    )
    .bind(Uuid::new_v4())
    .bind(product_id)
    .bind(location_id)
    .execute(&mut *racer)
    .await
    .unwrap();

    let pool_a = pool.clone();
    let set_a = tokio::spawn(async move { stock_set(&pool_a, product_id, location_id, 10).await });
    // Gate A: A's INSERT DO NOTHING parks on the racer's speculative row
    // while A holds the product lock.
    let waits_a = || async {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
             WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
             AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
             AND a.query ILIKE '%inventory_levels%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        n
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while waits_a().await < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        waits_a().await >= 1,
        "first SET never reached the INSERT conflict wait"
    );

    let pool_b = pool.clone();
    let set_b = tokio::spawn(async move { stock_set(&pool_b, product_id, location_id, 12).await });
    // Gate B: B's lock_product parks on the PRODUCT row A holds. Under a
    // FOR SHARE helper lock B never waits here — it proceeds to the level
    // INSERT — and this gate times out.
    let waits_b = || async {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
             WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
             AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
             AND a.query ILIKE '%FROM products WHERE id%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        n
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while waits_b().await < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        waits_b().await >= 1,
        "second SET never parked on the product row — helper lock not mutually excluding (FOR SHARE?)"
    );

    racer.commit().await.unwrap();
    set_a.await.unwrap().unwrap();
    set_b.await.unwrap().unwrap();
    let (count, available, reserved) = key_rows(&pool, product_id, location_id).await;
    assert_eq!(count, 1);
    assert_eq!(
        available, 12,
        "B serializes after A: the later absolute SET wins"
    );
    assert_eq!(reserved, 0);
}

/// #130: the expiry sweep must never release a claim that committed in the
/// list-then-lock gap. Staged: the sweep's unlocked list sees the expired
/// ACTIVE claim; a payment tx holds the row, flips it COMMITTED and lands
/// while the sweep's flip queues on the row lock; the guarded UPDATE then
/// matches nothing — the claim stays committed and its units stay reserved.
/// Reverting the sweep to the old per-row release_reservation reddens this
/// pin: the committed branch restocks a paid claim and flips it to released.
#[tokio::test]
async fn expiry_sweep_skips_claim_committed_in_the_gap() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    insert_level(&pool, product_id, location_id, 10).await;
    let reservation_id = seed_reservation(&pool, product_id, location_id, 2, "active").await;
    sqlx::query(
        "UPDATE stock_reservations SET expires_at = NOW() - INTERVAL '1 hour' WHERE id = $1",
    )
    .bind(reservation_id)
    .execute(&pool)
    .await
    .unwrap();

    // The payment commit that lands in the gap: holds the reservation row,
    // moves the level exactly as commit_reservation does (8/2), flips the
    // claim — all uncommitted while the sweep lists and queues.
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM stock_reservations WHERE id = $1 FOR UPDATE")
        .bind(reservation_id)
        .execute(&mut *hold)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE inventory_levels SET available_quantity = available_quantity - 2, \
         reserved_quantity = reserved_quantity + 2 \
         WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL",
    )
    .bind(product_id)
    .bind(location_id)
    .execute(&mut *hold)
    .await
    .unwrap();

    let pool_s = pool.clone();
    let sweep = tokio::spawn(async move {
        InventoryService::new(Database::new(pool_s), InventoryConfig::default())
            .cleanup_expired_reservations()
            .await
    });
    // Gate: the sweep is parked on the held reservation row (its list already
    // ran — unlocked, it saw the still-ACTIVE expired claim).
    let waits = || async {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
             WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
             AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
             AND a.query ILIKE '%stock_reservations%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        n
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while waits().await < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        waits().await >= 1,
        "sweep never parked on the held reservation row"
    );

    sqlx::query(
        "UPDATE stock_reservations SET status = 'committed' WHERE id = $1 AND status = 'active'",
    )
    .bind(reservation_id)
    .execute(&mut *hold)
    .await
    .unwrap();
    hold.commit().await.unwrap();

    let released = sweep.await.unwrap().unwrap();
    assert_eq!(
        released, 0,
        "the claim committed in the gap must be skipped"
    );
    let (count, available, reserved) = key_rows(&pool, product_id, location_id).await;
    assert_eq!(
        (count, available, reserved),
        (1, 8, 2),
        "no restock: the paid claim's units stay reserved"
    );
    let status: String =
        sqlx::query_scalar("SELECT status::text FROM stock_reservations WHERE id = $1")
            .bind(reservation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "committed", "the paid claim must stay committed");
}
