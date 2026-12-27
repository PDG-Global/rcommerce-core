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

//! Two concurrent checkouts must not both reserve the last unit. The
//! reserve check used to read the level row outside any transaction and
//! ignore what ACTIVE reservations already held (levels move only at
//! commit), so both checkouts saw the unit free; both committed, and the
//! commit had no floor, so the level went negative. The check now runs
//! under the level row's FOR UPDATE lock, subtracts the active claims,
//! and the commit decrement is floored at zero.
//!
//! Pins:
//! - two concurrent reserves of a single unit: exactly one succeeds
//! - an active reservation holds its units: a second reserve of the same
//!   unit is refused while the first claim is live
//! - the commit floor: a commit whose reservation outlived its stock
//!   fails instead of driving available below zero
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; skips gracefully without it.

use chrono::Utc;
use rcommerce_core::inventory::{InventoryConfig, InventoryService, StockReservation};
use rcommerce_core::repository::Database;
use sqlx::PgPool;
use tokio::sync::Mutex;
use uuid::Uuid;

/// Concurrent reserves in one file share the products table; serialize so
/// one test's stock rows cannot be seen by another's race.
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
            rcommerce_core::skip_db_test(format!("oversell tests: cannot connect: {error}"));
            return None;
        }
    };
    if let Err(error) = rcommerce_core::ensure_test_migrations(&pool).await {
        rcommerce_core::skip_db_test(format!("oversell tests: migration failed: {error}"));
        return None;
    }
    Some(pool)
}

/// Product + location + level with `available` units on hand.
/// Returns (product_id, location_id).
async fn seed_stock(pool: &PgPool, available: i32) -> (Uuid, Uuid) {
    let product_id = Uuid::new_v4();
    sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'Oversell', $2, 50, $3)")
        .bind(product_id)
        .bind(format!("oversell-{product_id}"))
        .bind(available)
        .execute(pool)
        .await
        .unwrap();
    let location_id: Uuid = sqlx::query_scalar(
        "INSERT INTO inventory_locations (id, name, code, is_active) VALUES ($1, $2, $2, true) \
         ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(format!("oversell-loc-{}", Uuid::new_v4()))
    .fetch_optional(pool)
    .await
    .unwrap()
    .unwrap_or_else(|| unreachable!("fresh id always inserts"));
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
    (product_id, location_id)
}

/// An order row for a claim (stock_reservations.order_id references orders).
async fn seed_order(pool: &PgPool) -> Uuid {
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) \
         VALUES ($1, $2, 'oversell@example.com', 'USD', 50, 50, 'confirmed', 'paid', 'pending')",
    )
    .bind(order_id)
    .bind(format!("OVERSELL-{order_id}"))
    .execute(pool)
    .await
    .unwrap();
    order_id
}

async fn claim(
    pool: &PgPool,
    product_id: Uuid,
    location_id: Uuid,
    quantity: i32,
) -> StockReservation {
    let mut r = StockReservation::new(product_id, None, location_id, None, quantity, Utc::now());
    r.order_id = Some(seed_order(pool).await);
    r
}

async fn level(pool: &PgPool, product_id: Uuid, location_id: Uuid) -> (i32, i32) {
    sqlx::query_as::<_, (i32, i32)>(
        "SELECT available_quantity, reserved_quantity FROM inventory_levels \
         WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL",
    )
    .bind(product_id)
    .bind(location_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn two_concurrent_reserves_of_the_last_unit_let_one_through() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let db = Database::new(pool.clone());
    let service = InventoryService::new(db, InventoryConfig::default());
    let (product_id, location_id) = seed_stock(&pool, 1).await;

    let (a, b) = tokio::join!(
        service.reserve_stock(claim(&pool, product_id, location_id, 1).await),
        service.reserve_stock(claim(&pool, product_id, location_id, 1).await),
    );
    let wins = u8::from(a.is_ok()) + u8::from(b.is_ok());
    assert_eq!(
        wins, 1,
        "exactly one of two concurrent reserves may win the last unit"
    );

    // The winner's claim holds the unit; committing it must not go negative.
    let winner = a.or(b).unwrap();
    assert!(service.commit_reservation(winner.id).await.unwrap());
    let (available, reserved) = level(&pool, product_id, location_id).await;
    assert_eq!(
        (available, reserved),
        (0, 1),
        "the last unit is committed, not oversold"
    );
}

#[tokio::test]
async fn an_active_reservation_holds_its_units() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let db = Database::new(pool.clone());
    let service = InventoryService::new(db, InventoryConfig::default());
    let (product_id, location_id) = seed_stock(&pool, 1).await;

    // First claim reserves the only unit; the level row still reads 1/0
    // (units move at commit), so a naive check sees the unit free.
    assert!(service
        .reserve_stock(claim(&pool, product_id, location_id, 1).await)
        .await
        .is_ok());
    assert!(
        service
            .reserve_stock(claim(&pool, product_id, location_id, 1).await)
            .await
            .is_err(),
        "the unit is held by the live claim"
    );
    let (available, reserved) = level(&pool, product_id, location_id).await;
    assert_eq!(
        (available, reserved),
        (1, 0),
        "active claims do not move levels"
    );
}

#[tokio::test]
async fn commit_refuses_to_take_available_below_zero() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let db = Database::new(pool.clone());
    let service = InventoryService::new(db, InventoryConfig::default());
    let (product_id, location_id) = seed_stock(&pool, 2).await;

    let reservation = service
        .reserve_stock(claim(&pool, product_id, location_id, 2).await)
        .await
        .unwrap();

    // The level is corrected down between reserve and commit: only one
    // unit is really there. The commit must fail rather than take the
    // level negative, and the claim stays active (not a stuck commit).
    sqlx::query(
        "UPDATE inventory_levels SET available_quantity = 1 \
         WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL",
    )
    .bind(product_id)
    .bind(location_id)
    .execute(&pool)
    .await
    .unwrap();

    assert!(
        !service.commit_reservation(reservation.id).await.unwrap(),
        "a commit that cannot be honoured fails"
    );
    let (available, reserved) = level(&pool, product_id, location_id).await;
    assert_eq!(
        (available, reserved),
        (1, 0),
        "the floor holds available at 1"
    );
}

#[tokio::test]
async fn a_reserve_racing_a_commit_never_takes_the_last_unit_twice() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let db = Database::new(pool.clone());
    let service = InventoryService::new(db, InventoryConfig::default());

    // The level lock's own race: a reserve reads the level and the active
    // claims in two statements. A commit landing between them moves a unit
    // out of available AND out of the active sum in one step — a reserve
    // that read the level before and the claims after sees the unit free
    // twice. Repeated rounds catch the interleaving; with the level
    // FOR UPDATE the reserve always refuses.
    for round in 0..25 {
        let (product_id, location_id) = seed_stock(&pool, 1).await;
        let held = service
            .reserve_stock(claim(&pool, product_id, location_id, 1).await)
            .await
            .unwrap();

        let (commit, reserve) = tokio::join!(
            service.commit_reservation(held.id),
            service.reserve_stock(claim(&pool, product_id, location_id, 1).await),
        );
        assert!(commit.unwrap(), "round {round}: the held claim commits");
        assert!(
            reserve.is_err(),
            "round {round}: the unit moved to the committed claim; no second claim"
        );
        let (available, reserved) = level(&pool, product_id, location_id).await;
        assert_eq!(
            (available, reserved),
            (0, 1),
            "round {round}: exactly one claim holds the unit"
        );
    }
}

#[tokio::test]
async fn reserve_waits_on_the_level_row_lock() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let db = Database::new(pool.clone());
    let service = InventoryService::new(db, InventoryConfig::default());
    let (product_id, location_id) = seed_stock(&pool, 1).await;
    let reservation = claim(&pool, product_id, location_id, 1).await;

    // Hold the level row FOR UPDATE the way a committing claim does; the
    // reserve must not answer until it is free. Without the level lock the
    // reserve's two reads can straddle a commit's writes and see the same
    // unit twice.
    let mut holder = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT available_quantity FROM inventory_levels \
         WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL \
         FOR UPDATE",
    )
    .bind(product_id)
    .bind(location_id)
    .fetch_optional(&mut *holder)
    .await
    .unwrap();

    let reserve = tokio::spawn({
        let service = service.clone();
        async move { service.reserve_stock(reservation).await }
    });

    // While the row is held the reserve cannot finish.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!reserve.is_finished(), "reserve waits for the level row");

    holder.rollback().await.unwrap();
    assert!(reserve.await.unwrap().is_ok(), "reserve proceeds once free");
}
