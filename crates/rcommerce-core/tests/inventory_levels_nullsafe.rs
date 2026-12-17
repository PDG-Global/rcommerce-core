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

//! Pins for the NULL-safe unique index on inventory_levels (migration 028,
//! issue #96): the database itself must refuse a second level row for the
//! same (product, variant-or-none, location), the migration must fold any
//! duplicates that accumulated before it, and the receipt/restock upserts
//! must turn a concurrent first write into an add instead of a second row
//! or a 23505 failure — for NULL and non-NULL variants alike (the old 003
//! constraint is dropped by 028: with both in place, a conflict on the
//! non-arbiter constraint is an error the upsert cannot resolve).
//!
//! These tests require PostgreSQL. Point `TEST_DATABASE_URL` at a scratch
//! database (default `postgres://postgres@localhost:5432/rcommerce_scratch`);
//! unreachable database => the tests skip gracefully (or fail, in CI; see
//! `rcommerce_core::skip_db_test`).
use async_trait::async_trait;
use chrono::Utc;
use rcommerce_core::{
    inventory::{InventoryConfig, InventoryLevel, InventoryService},
    order::{lifecycle::OrderEventDispatcher, OrderService},
    payment::{
        CreatePaymentRequest, Payment, PaymentGateway, PaymentSession, Refund, RefundStatus,
        WebhookEvent,
    },
    repository::{Database, InventoryRepository, PostgresInventoryRepository},
    Error, Result,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use std::sync::Arc;
use tokio::sync::{Barrier, Mutex};
use uuid::Uuid;

/// The dedupe test briefly drops the shared index; serialize this file's
/// tests so none of them writes while the index is down.
static FILE_LOCK: Mutex<()> = Mutex::const_new(());

const MIGRATION_SQL: &str = include_str!("../migrations/028_inventory_levels_nullsafe_unique.sql");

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
                "nullsafe-levels tests: cannot connect to {url}: {e}"
            ));
            return None;
        }
    };
    if let Err(e) = rcommerce_core::ensure_test_migrations(&pool).await {
        rcommerce_core::skip_db_test(format!("nullsafe-levels tests: migration failed: {e}"));
        return None;
    }
    Some(pool)
}

async fn run_migration(pool: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(MIGRATION_SQL))
        .execute(pool)
        .await
        .unwrap();
}

/// Seed a product and a location with NO level row.
async fn seed(pool: &PgPool) -> (Uuid, Uuid) {
    let product_id = Uuid::new_v4();
    let location_id = Uuid::new_v4();
    sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'Nullsafe Test', $2, 10, 0)")
        .bind(product_id)
        .bind(format!("nullsafe-{product_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Nullsafe WH', $2)")
        .bind(location_id)
        .bind(format!("NSF-{}", &location_id.to_string()[..8]))
        .execute(pool)
        .await
        .unwrap();
    (product_id, location_id)
}

async fn insert_variant(pool: &PgPool, product_id: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO product_variants (id, product_id, title, price) VALUES ($1, $2, 'V', 10.00)",
    )
    .bind(id)
    .bind(product_id)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn insert_level(
    pool: &PgPool,
    product_id: Uuid,
    variant_id: Option<Uuid>,
    location_id: Uuid,
    available: i32,
) {
    sqlx::query(
        "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, reserved_quantity) \
         VALUES ($1, $2, $3, $4, $5, 0)",
    )
    .bind(Uuid::new_v4())
    .bind(product_id)
    .bind(variant_id)
    .bind(location_id)
    .bind(available)
    .execute(pool)
    .await
    .unwrap();
}

/// (row count, available sum) for a key; variant matched NULL-safely.
async fn key_rows(
    pool: &PgPool,
    product_id: Uuid,
    variant_id: Option<Uuid>,
    location_id: Uuid,
) -> (i64, i64) {
    sqlx::query_as::<_, (i64, i64)>(
        "SELECT COUNT(*), COALESCE(SUM(available_quantity), 0) FROM inventory_levels \
         WHERE product_id = $1 AND variant_id IS NOT DISTINCT FROM $2 AND location_id = $3",
    )
    .bind(product_id)
    .bind(variant_id)
    .bind(location_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn new_level(
    product_id: Uuid,
    variant_id: Option<Uuid>,
    location_id: Uuid,
    available: i32,
) -> InventoryLevel {
    InventoryLevel {
        id: Uuid::new_v4(),
        product_id,
        variant_id,
        location_id,
        available_quantity: available,
        reserved_quantity: 0,
        incoming_quantity: 0,
        reorder_point: 0,
        reorder_quantity: 0,
        cost_per_unit: None,
        last_counted_at: None,
        updated_at: Utc::now(),
    }
}

/// The location the refund path restocks to (first active, oldest first —
/// the same query OrderService::get_default_location_id runs).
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
        "INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Nullsafe Default', $2)",
    )
    .bind(id)
    .bind(format!("NSD-{}", &id.to_string()[..8]))
    .execute(pool)
    .await
    .unwrap();
    id
}

/// Minimal gateway: refunds succeed, everything else is unexpected.
struct RefundGateway;

#[async_trait]
impl PaymentGateway for RefundGateway {
    fn id(&self) -> &'static str {
        "nullsafe-refund"
    }
    fn name(&self) -> &'static str {
        "Nullsafe Refund Gateway"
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

/// A paid order with NO reservation rows: its refund restocks through the
/// legacy fallback (the production path the upsert changed).
async fn seed_refund_order(pool: &PgPool, product_id: Uuid, quantity: i32) -> Uuid {
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) \
         VALUES ($1, $2, 'nullsafe@example.com', 'USD', 100, 100, 'confirmed', 'paid', 'pending')",
    )
    .bind(order_id)
    .bind(format!("NSREF-{order_id}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO order_items (order_id, product_id, title, quantity, price, total, pack_size) \
         VALUES ($1, $2, 'Nullsafe Item', $3, 10, 100, 1)",
    )
    .bind(order_id)
    .bind(product_id)
    .bind(quantity)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) \
         VALUES ($1, $2, 100, 'USD', 'paid', 'nullsafe-refund', $3)",
    )
    .bind(Uuid::new_v4())
    .bind(order_id)
    .bind(format!("intent_{order_id}"))
    .execute(pool)
    .await
    .unwrap();
    order_id
}

/// A second raw INSERT for a variant-less key must be refused by the new
/// index (the 003 constraint cannot fire with a NULL variant).
#[tokio::test]
async fn null_variant_double_insert_refused_by_index() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    insert_level(&pool, product_id, None, location_id, 5).await;

    let err = sqlx::query(
        "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, reserved_quantity) \
         VALUES ($1, $2, NULL, $3, 7, 0)",
    )
    .bind(Uuid::new_v4())
    .bind(product_id)
    .bind(location_id)
    .execute(&pool)
    .await
    .expect_err("second variant-less level row must be refused");
    match &err {
        sqlx::Error::Database(db) => {
            assert!(db.is_unique_violation(), "expected 23505, got: {err}");
            assert_eq!(
                db.constraint(),
                Some("idx_inventory_levels_unique_nullsafe"),
                "the NULL-safe index must be the refusing constraint"
            );
        }
        other => panic!("expected a database unique violation, got: {other}"),
    }
    assert_eq!(key_rows(&pool, product_id, None, location_id).await, (1, 5));
}

/// The repository maps a duplicate level (NULL or non-NULL variant) to a
/// validation error, not an internal one.
#[tokio::test]
async fn repository_create_duplicate_is_validation() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let repo = PostgresInventoryRepository::new(pool.clone());
    let (product_id, location_id) = seed(&pool).await;

    repo.create_inventory_level(&new_level(product_id, None, location_id, 5))
        .await
        .unwrap();
    let err = repo
        .create_inventory_level(&new_level(product_id, None, location_id, 7))
        .await
        .expect_err("duplicate variant-less level must be refused");
    assert!(
        matches!(&err, Error::Validation(msg) if msg.contains("already exists")),
        "expected a validation error, got: {err:?}"
    );
    assert_eq!(key_rows(&pool, product_id, None, location_id).await, (1, 5));

    let variant_id = insert_variant(&pool, product_id).await;
    repo.create_inventory_level(&new_level(product_id, Some(variant_id), location_id, 2))
        .await
        .unwrap();
    let err = repo
        .create_inventory_level(&new_level(product_id, Some(variant_id), location_id, 3))
        .await
        .expect_err("duplicate variant level must be refused");
    assert!(
        matches!(&err, Error::Validation(msg) if msg.contains("already exists")),
        "expected a validation error, got: {err:?}"
    );
    assert_eq!(
        key_rows(&pool, product_id, Some(variant_id), location_id).await,
        (1, 2)
    );
}

/// An UNRELATED unique violation (the level's own primary key) keeps the
/// old internal-error mapping — the duplicate-level mapping must match the
/// index by name, not catch any 23505.
#[tokio::test]
async fn unrelated_unique_violation_keeps_old_mapping() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let repo = PostgresInventoryRepository::new(pool.clone());
    let (product_a, location_id) = seed(&pool).await;
    let (product_b, _) = seed(&pool).await;

    let first = new_level(product_a, None, location_id, 5);
    repo.create_inventory_level(&first).await.unwrap();
    let mut clash = new_level(product_b, None, location_id, 7);
    clash.id = first.id; // same PK, different key: inventory_levels_pkey fires
    let err = repo
        .create_inventory_level(&clash)
        .await
        .expect_err("PK collision must be refused");
    assert!(
        matches!(&err, Error::Other(msg) if msg.contains("Failed to create inventory level")),
        "an unrelated unique violation must keep the old mapping, got: {err:?}"
    );
}

/// Distinct keys still coexist: NULL vs a variant, two variants, two locations.
#[tokio::test]
async fn distinct_keys_coexist() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    let v1 = insert_variant(&pool, product_id).await;
    let v2 = insert_variant(&pool, product_id).await;
    let (_, location2) = seed(&pool).await;

    insert_level(&pool, product_id, None, location_id, 1).await;
    insert_level(&pool, product_id, Some(v1), location_id, 2).await;
    insert_level(&pool, product_id, Some(v2), location_id, 3).await;
    insert_level(&pool, product_id, None, location2, 4).await;

    assert_eq!(key_rows(&pool, product_id, None, location_id).await, (1, 1));
    assert_eq!(
        key_rows(&pool, product_id, Some(v1), location_id).await,
        (1, 2)
    );
    assert_eq!(
        key_rows(&pool, product_id, Some(v2), location_id).await,
        (1, 3)
    );
    assert_eq!(key_rows(&pool, product_id, None, location2).await, (1, 4));
}

/// With the index temporarily down, seed duplicates the way the unlocked
/// write paths used to, then run migration 028: it must fold them into the
/// oldest row (summing all three quantities), leave other keys alone, and
/// restore the index. The risky section runs in a spawned task so the index
/// is ALWAYS rebuilt afterwards, even if an assertion panics mid-test.
#[tokio::test]
async fn migration_folds_reaccumulated_duplicates() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    let variant_id = insert_variant(&pool, product_id).await;
    let (_, location2) = seed(&pool).await;

    let inner_pool = pool.clone();
    let outcome = tokio::spawn(async move {
        sqlx::query("DROP INDEX IF EXISTS idx_inventory_levels_unique_nullsafe")
            .execute(&inner_pool)
            .await
            .unwrap();

        let oldest = Uuid::new_v4();
        // Two rows share the SAME created_at: the id tiebreaker must keep
        // the smaller id. A third, newer row completes the fold.
        let mut tied = [oldest, Uuid::new_v4()];
        tied.sort();
        let oldest = tied[0];
        let tie_time = Utc::now() - chrono::Duration::hours(3);
        let newer_time = Utc::now() - chrono::Duration::hours(1);
        for (id, created, available, reserved, incoming) in [
            (tied[0], tie_time, 2, 1, 0),
            (tied[1], tie_time, 3, 0, 1),
            (Uuid::new_v4(), newer_time, 4, 2, 0),
        ] {
            sqlx::query(
                "INSERT INTO inventory_levels \
                 (id, product_id, variant_id, location_id, available_quantity, reserved_quantity, incoming_quantity, created_at) \
                 VALUES ($1, $2, NULL, $3, $4, $5, $6, $7)",
            )
            .bind(id)
            .bind(product_id)
            .bind(location_id)
            .bind(available)
            .bind(reserved)
            .bind(incoming)
            .bind(created)
            .execute(&inner_pool)
            .await
            .unwrap();
        }
        // Other keys that must NOT be folded into the duplicate key.
        insert_level(&inner_pool, product_id, Some(variant_id), location_id, 6).await;
        insert_level(&inner_pool, product_id, None, location2, 7).await;
        assert_eq!(key_rows(&inner_pool, product_id, None, location_id).await.0, 3);

        run_migration(&inner_pool).await;

        let (count, id, available, reserved, incoming) = sqlx::query_as::<_, (i64, Uuid, i32, i32, i32)>(
            "SELECT COUNT(*) OVER (), id, available_quantity, reserved_quantity, incoming_quantity \
             FROM inventory_levels \
             WHERE product_id = $1 AND variant_id IS NULL AND location_id = $2",
        )
        .bind(product_id)
        .bind(location_id)
        .fetch_one(&inner_pool)
        .await
        .unwrap();
        assert_eq!(count, 1, "duplicates must be folded into one row");
        assert_eq!(id, oldest, "the oldest row per key must survive");
        assert_eq!((available, reserved, incoming), (9, 3, 1), "quantities sum");
        assert_eq!(
            key_rows(&inner_pool, product_id, Some(variant_id), location_id).await,
            (1, 6),
            "the variant row is a different key and must be untouched"
        );
        assert_eq!(
            key_rows(&inner_pool, product_id, None, location2).await,
            (1, 7),
            "the second location is a different key and must be untouched"
        );

        let index_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_indexes WHERE tablename = 'inventory_levels' AND indexname = 'idx_inventory_levels_unique_nullsafe'",
        )
        .fetch_one(&inner_pool)
        .await
        .unwrap();
        assert_eq!(index_count, 1, "the migration must (re)create the index");

        // And the restored index refuses new duplicates again.
        let err = sqlx::query(
            "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity) \
             VALUES ($1, $2, NULL, $3, 1)",
        )
        .bind(Uuid::new_v4())
        .bind(product_id)
        .bind(location_id)
        .execute(&inner_pool)
        .await
        .expect_err("index must be back in force");
        assert!(matches!(&err, sqlx::Error::Database(db) if db.is_unique_violation()));
    })
    .await;

    // Whatever happened inside, leave the shared DB with the index in force.
    run_migration(&pool).await;
    outcome.unwrap();
}

/// Two concurrent FIRST receipts for the same key must leave exactly one
/// level row holding the sum, with both movements recorded.
#[tokio::test]
async fn concurrent_first_receipts_make_one_row() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };

    for iteration in 0..8 {
        let (product_id, location_id) = seed(&pool).await;
        let variant_id = if iteration == 0 {
            Some(insert_variant(&pool, product_id).await)
        } else {
            None
        };
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for quantity in [3, 5] {
            let pool = pool.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                let service =
                    InventoryService::new(Database::new(pool), InventoryConfig::default());
                barrier.wait().await;
                service
                    .receive_stock_for_variant(product_id, variant_id, location_id, quantity, None)
                    .await
            }));
        }
        for handle in handles {
            handle
                .await
                .unwrap()
                .unwrap_or_else(|e| panic!("receipt failed on iteration {iteration}: {e}"));
        }
        assert_eq!(
            key_rows(&pool, product_id, variant_id, location_id).await,
            (1, 8),
            "iteration {iteration}: concurrent first receipts must make ONE row holding the sum"
        );
        let movements: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM stock_movements WHERE product_id = $1 AND reference = 'stock_receipt'",
        )
        .bind(product_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(movements, 2, "both receipts must be recorded as movements");
    }
}

/// The variant path under sustained concurrency: with the old 003
/// constraint still in place, a conflict on that non-arbiter index raised
/// 23505 and lost a receipt (29/200 two-writer trials). With 028 dropping
/// it, every trial must resolve to one row holding the sum.
#[tokio::test]
async fn concurrent_first_receipts_variant_many_trials() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };

    for iteration in 0..60 {
        let (product_id, location_id) = seed(&pool).await;
        let variant_id = insert_variant(&pool, product_id).await;
        let quantities: &[i32] = if iteration % 6 == 0 {
            &[3, 5, 7]
        } else {
            &[3, 5]
        };
        let expected: i64 = quantities.iter().map(|q| i64::from(*q)).sum();
        let barrier = Arc::new(Barrier::new(quantities.len()));
        let mut handles = Vec::new();
        for &quantity in quantities {
            let pool = pool.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                let service =
                    InventoryService::new(Database::new(pool), InventoryConfig::default());
                barrier.wait().await;
                service
                    .receive_stock_for_variant(
                        product_id,
                        Some(variant_id),
                        location_id,
                        quantity,
                        None,
                    )
                    .await
            }));
        }
        for handle in handles {
            handle
                .await
                .unwrap()
                .unwrap_or_else(|e| panic!("variant receipt failed on iteration {iteration}: {e}"));
        }
        assert_eq!(
            key_rows(&pool, product_id, Some(variant_id), location_id).await,
            (1, expected),
            "iteration {iteration}: concurrent variant receipts must make ONE row holding the sum"
        );
    }
}

/// Sequential receipts keep the increment semantics: an existing row is
/// added to, never replaced, never duplicated.
#[tokio::test]
async fn receipt_on_existing_row_adds() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;
    insert_level(&pool, product_id, None, location_id, 4).await;
    let service = InventoryService::new(Database::new(pool.clone()), InventoryConfig::default());

    service
        .receive_stock(product_id, location_id, 6, None)
        .await
        .unwrap();
    assert_eq!(
        key_rows(&pool, product_id, None, location_id).await,
        (1, 10)
    );
    service
        .receive_stock(product_id, location_id, 1, None)
        .await
        .unwrap();
    assert_eq!(
        key_rows(&pool, product_id, None, location_id).await,
        (1, 11)
    );
}

/// PRODUCTION refund path, missing level row: the legacy restock creates
/// exactly one row at the default location holding the item's units.
#[tokio::test]
async fn refund_restock_creates_missing_row() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let location_id = default_location(&pool).await;
    let (product_id, _) = seed(&pool).await;
    let order_id = seed_refund_order(&pool, product_id, 2).await;

    refund_service(&pool)
        .refund_order(order_id, None, "nullsafe create".to_string())
        .await
        .unwrap();

    assert_eq!(
        key_rows(&pool, product_id, None, location_id).await,
        (1, 2),
        "the refund must create ONE level row holding the restocked units"
    );
    let total: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM inventory_levels WHERE product_id = $1")
            .bind(product_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(total, 1, "no second row at any other location");
}

/// PRODUCTION refund path, existing level row: the restock ADDS to it
/// (an overwrite or DO NOTHING mutant fails here).
#[tokio::test]
async fn refund_restock_adds_to_existing_row() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let location_id = default_location(&pool).await;
    let (product_id, _) = seed(&pool).await;
    insert_level(&pool, product_id, None, location_id, 4).await;
    let order_id = seed_refund_order(&pool, product_id, 3).await;

    refund_service(&pool)
        .refund_order(order_id, None, "nullsafe add".to_string())
        .await
        .unwrap();

    assert_eq!(
        key_rows(&pool, product_id, None, location_id).await,
        (1, 7),
        "the refund must ADD to the existing row, not overwrite it"
    );
}

/// PRODUCTION refund path under concurrency: two orders for the same
/// product, refunded at the same time with no level row yet, must both
/// succeed and leave one row holding the sum (an UPDATE-then-INSERT revert
/// loses one refund to 23505). The overlap is forced: a held lock on the
/// product row parks refund 1 AFTER its level insert and BEFORE commit, so
/// refund 2 always meets the uncommitted first write.
#[tokio::test]
async fn concurrent_refunds_restock_one_row() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let location_id = default_location(&pool).await;
    let (product_id, _) = seed(&pool).await;
    let order_a = seed_refund_order(&pool, product_id, 2).await;
    let order_b = seed_refund_order(&pool, product_id, 3).await;

    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM products WHERE id = $1 FOR UPDATE")
        .bind(product_id)
        .execute(&mut *hold)
        .await
        .unwrap();

    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for order_id in [order_a, order_b] {
        let pool = pool.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            let service = refund_service(&pool);
            barrier.wait().await;
            service
                .refund_order(order_id, None, "nullsafe race".to_string())
                .await
        }));
    }
    // Both refunds reach the level write while the product row is held;
    // refund 1 then parks on the product UPDATE with its insert uncommitted.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    hold.commit().await.unwrap();

    for handle in handles {
        handle
            .await
            .unwrap()
            .expect("both concurrent refunds must succeed");
    }
    assert_eq!(
        key_rows(&pool, product_id, None, location_id).await,
        (1, 5),
        "concurrent refunds must leave ONE row holding the sum"
    );
}

/// The migration's LOCK TABLE must hold concurrent writes off for the whole
/// batch. Forced interleaving: hold the duplicate row the fold's DELETE must
/// remove, so the migration parks mid-batch (a FOR UPDATE hold takes only
/// ROW SHARE at table level — the row locks themselves serialize writers —
/// so the SHARE ROW EXCLUSIVE request grants past it and the batch parks on
/// the fold's row wait), then insert ANOTHER
/// duplicate. With the lock the late insert queues behind the granted SHARE
/// ROW EXCLUSIVE and eats 23505 from the finished index; without it the late
/// insert never queues and the staging gate panics (the unforced race would
/// otherwise fail CREATE UNIQUE INDEX on the late row).
#[tokio::test]
async fn migration_lock_blocks_concurrent_insert() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let (product_id, location_id) = seed(&pool).await;

    let inner_pool = pool.clone();
    let outcome = tokio::spawn(async move {
        sqlx::query("DROP INDEX IF EXISTS idx_inventory_levels_unique_nullsafe")
            .execute(&inner_pool)
            .await
            .unwrap();
        insert_level(&inner_pool, product_id, None, location_id, 2).await;
        insert_level(&inner_pool, product_id, None, location_id, 3).await;

        // Park the fold's DELETE on the newer duplicate.
        let mut hold = inner_pool.begin().await.unwrap();
        sqlx::query(
            "SELECT id FROM inventory_levels \
             WHERE product_id = $1 AND variant_id IS NULL AND location_id = $2 \
             ORDER BY created_at DESC LIMIT 1 FOR UPDATE",
        )
        .bind(product_id)
        .bind(location_id)
        .execute(&mut *hold)
        .await
        .unwrap();

        let mig_pool = inner_pool.clone();
        let migration = tokio::spawn(async move {
            sqlx::raw_sql(sqlx::AssertSqlSafe(MIGRATION_SQL))
                .execute(&mig_pool)
                .await
        });
        // Deterministic gate: wait until the migration parks MID-BATCH on
        // the held duplicate row (the fold's DELETE). A SELECT FOR UPDATE
        // hold takes only ROW SHARE at table level (on every PostgreSQL
        // version — the row locks themselves serialize writers), so the
        // migration's SHARE ROW EXCLUSIVE request grants past a pure row-lock
        // holder and the batch parks on the fold's row wait instead — watch
        // that wait (transactionid/tuple), not a pending table-lock request.
        // Identify the migration backend by its query text's header comment
        // (track_activity_query_size truncates before the DO block).
        // The late INSERT below still queues behind the granted SHARE ROW
        // EXCLUSIVE (RowExclusive conflicts with it). On the no-LOCK-TABLE
        // mutant the fold parks the same way, so the gate fires either way
        // and the kill comes from the late insert's outcome.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let parked: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
                 WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
                 AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
                 AND a.query ILIKE '%Migration 028%'",
            )
            .fetch_one(&inner_pool)
            .await
            .unwrap();
            if parked > 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "migration never parked on the held duplicate row — staging failed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let late_pool = inner_pool.clone();
        let late = tokio::spawn(async move {
            sqlx::query(
                "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, reserved_quantity) \
                 VALUES ($1, $2, NULL, $3, 4, 0)",
            )
            .bind(Uuid::new_v4())
            .bind(product_id)
            .bind(location_id)
            .execute(&late_pool)
            .await
        });
        // With the lock the late insert queues behind the migration: gate on
        // its RowExclusiveLock request showing not granted (only this pin's
        // migration can block table-level RowExclusive requests). Without the
        // migration lock the insert lands immediately and the gate panics at
        // its deadline. The hold must be released before either can finish.
        // #131: scope to THIS database — pg_locks is cluster-wide and test
        // databases built from the same migrations can share relation OIDs,
        // so another database's waiter could fire the gate (same class as the
        // activity-join gates fixed in #129).
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let queued: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
                 WHERE NOT l.granted AND l.relation = 'inventory_levels'::regclass \
                 AND l.mode = 'RowExclusiveLock' \
                 AND a.datname = current_database() AND a.pid <> pg_backend_pid()",
            )
            .fetch_one(&inner_pool)
            .await
            .unwrap();
            if queued > 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "late insert never queued behind the migration — staging failed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        hold.commit().await.unwrap();
        let mig_result = migration.await.unwrap();
        let late = late.await.unwrap();
        assert!(
            mig_result.is_ok(),
            "the migration must survive a concurrent insert: {mig_result:?}"
        );
        match late {
            Err(sqlx::Error::Database(db)) if db.is_unique_violation() => {}
            other => panic!("the late duplicate must be refused by the finished index, got: {other:?}"),
        }
        assert_eq!(
            key_rows(&inner_pool, product_id, None, location_id).await,
            (1, 5),
            "the fold consolidates the original duplicates; the late row never lands"
        );
    })
    .await;

    // Whatever happened inside, leave the shared DB with the index in force.
    run_migration(&pool).await;
    outcome.unwrap();
}
