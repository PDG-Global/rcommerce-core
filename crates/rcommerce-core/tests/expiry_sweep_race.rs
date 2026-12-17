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

//! #130: the expiry sweep must never end a claim that committed between
//! its unlocked list and its per-row lock. The sweep lists expired-active
//! reservations unlocked; a payment commit landing in that gap used to be
//! restocked-and-released by the sweep — a paid claim cancelled, its units
//! back on sale while the order expects them. The sweep now releases only
//! rows still active/expired under the row lock.
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; skips gracefully without it.

use chrono::Utc;
use rcommerce_core::{
    inventory::{InventoryConfig, InventoryService},
    repository::Database,
};
use sqlx::PgPool;
use tokio::sync::Mutex;
use uuid::Uuid;

/// The tests in this file all drive the same expiry sweep; without
/// serialization one test's sweep can release another's freshly seeded
/// reservation mid-test (observed flake: the gap test's claim swept
/// before its commit).
static FILE_LOCK: Mutex<()> = Mutex::const_new(());

fn test_db_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres@localhost:5432/rcommerce_scratch".to_string())
}

async fn pool() -> Option<PgPool> {
    let url = test_db_url();
    let pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
    {
        Ok(pool) => pool,
        Err(error) => {
            rcommerce_core::skip_db_test(format!("expiry-sweep tests: cannot connect: {error}"));
            return None;
        }
    };
    if let Err(error) = rcommerce_core::ensure_test_migrations(&pool).await {
        rcommerce_core::skip_db_test(format!("expiry-sweep tests: migration failed: {error}"));
        return None;
    }
    Some(pool)
}

/// Product + location + level + order + one already-expired ACTIVE
/// reservation. Units move available -> reserved at COMMIT, so an active
/// reservation's level row is (1, 0); after commit_reservation it is
/// (0, 1). Returns (product, reservation).
async fn seed_expired(pool: &PgPool) -> (Uuid, Uuid) {
    let product_id = Uuid::new_v4();
    sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'Sweep Race', $2, 50, 10)")
        .bind(product_id)
        .bind(format!("sweep-{product_id}"))
        .execute(pool)
        .await
        .unwrap();
    let location_id: Uuid = sqlx::query_scalar(
        "INSERT INTO inventory_locations (id, name, code, is_active) VALUES ($1, $2, $2, true) \
         ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(format!("sweep-loc-{}", Uuid::new_v4()))
    .fetch_optional(pool)
    .await
    .unwrap()
    .unwrap_or_else(|| unreachable!("fresh id always inserts"));
    sqlx::query(
        "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, reserved_quantity) \
         VALUES ($1, $2, NULL, $3, 1, 0)",
    )
    .bind(Uuid::new_v4())
    .bind(product_id)
    .bind(location_id)
    .execute(pool)
    .await
    .unwrap();
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) \
         VALUES ($1, $2, 'sweep@example.com', 'USD', 50, 50, 'confirmed', 'paid', 'pending')",
    )
    .bind(order_id)
    .bind(format!("SWEEP-{order_id}"))
    .execute(pool)
    .await
    .unwrap();
    let reservation_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO stock_reservations (id, product_id, variant_id, location_id, order_id, quantity, status, expires_at) \
         VALUES ($1, $2, NULL, $3, $4, 1, 'active', NOW() - INTERVAL '1 minute')",
    )
    .bind(reservation_id)
    .bind(product_id)
    .bind(location_id)
    .bind(order_id)
    .execute(pool)
    .await
    .unwrap();
    (product_id, reservation_id)
}

async fn reservation_status(pool: &PgPool, reservation_id: Uuid) -> String {
    sqlx::query_scalar("SELECT status::text FROM stock_reservations WHERE id = $1")
        .bind(reservation_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn reserved_units(pool: &PgPool, product_id: Uuid) -> i32 {
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(reserved_quantity), 0)::int FROM inventory_levels WHERE product_id = $1",
    )
    .bind(product_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The gap: sweep lists the expired-active row, a payment commits the
/// claim, THEN the sweep's per-row release runs. The claim must stay
/// committed and its units must stay reserved.
#[tokio::test]
async fn sweep_skips_claim_committed_in_the_gap() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let (product_id, reservation_id) = seed_expired(&pool).await;
    let service = InventoryService::new(Database::new(pool.clone()), InventoryConfig::default());

    // The sweep's list sees the row (it is expired + active)...
    let listed = service.get_expired_reservations().await.unwrap();
    assert!(listed.iter().any(|r| r.id == reservation_id));

    // ...then the payment commits the claim (the gap)...
    assert!(service.commit_reservation(reservation_id).await.unwrap());
    assert_eq!(reservation_status(&pool, reservation_id).await, "committed");

    // ...then the sweep acts on its stale list entry: it must skip.
    let released = service.cleanup_expired_reservations().await.unwrap();
    assert_eq!(
        reservation_status(&pool, reservation_id).await,
        "committed",
        "a claim committed in the gap is the fulfilment/refund lane's, not the sweep's"
    );
    assert_eq!(
        reserved_units(&pool, product_id).await,
        1,
        "no restock: the committed claim keeps its units"
    );
    // The sweep may have released other rows from earlier tests in this
    // scratch database; what matters is OUR row was not among them.
    let _ = released;
}

/// Normal path still works: an untouched expired reservation is released.
#[tokio::test]
async fn sweep_releases_still_expired_claim() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let (_product_id, reservation_id) = seed_expired(&pool).await;
    let service = InventoryService::new(Database::new(pool.clone()), InventoryConfig::default());

    let released = service.cleanup_expired_reservations().await.unwrap();
    assert!(released >= 1);
    assert_eq!(reservation_status(&pool, reservation_id).await, "released");
}

/// Direct unit pin on the guard: releasing a committed reservation via the
/// sweep variant is a no-op.
#[tokio::test]
async fn sweep_release_refuses_committed_directly() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let (product_id, reservation_id) = seed_expired(&pool).await;
    let service = InventoryService::new(Database::new(pool.clone()), InventoryConfig::default());
    assert!(service.commit_reservation(reservation_id).await.unwrap());

    let changed = service
        .release_expired_reservation(reservation_id)
        .await
        .unwrap();
    assert!(
        !changed,
        "sweep release on a committed claim changes nothing"
    );
    assert_eq!(reservation_status(&pool, reservation_id).await, "committed");
    assert_eq!(reserved_units(&pool, product_id).await, 1);
}
