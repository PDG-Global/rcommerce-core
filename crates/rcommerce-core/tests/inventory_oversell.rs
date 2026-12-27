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
//! - a missing stock row is zero stock: a claim is refused, not unlimited
//! - an expired claim holds nothing: the unit is claimable again, and the
//!   expired claim's late commit cannot steal a unit a live claim holds
//!   (it still takes a genuinely free unit)
//! - a failed multi-line order releases the holds its earlier lines took:
//!   they have no order to cancel and would pin their units forever
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; skips gracefully without it.

use chrono::Utc;
use rcommerce_core::inventory::{InventoryConfig, InventoryService, StockReservation};
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::order::{CreateOrderItem, CreateOrderRequest, OrderService};
use rcommerce_core::payment::{
    CreatePaymentRequest, Payment, PaymentGateway, PaymentSession, Refund, WebhookEvent,
};
use rcommerce_core::repository::Database;
use rcommerce_core::Result;
use rust_decimal::Decimal;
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

/// Force a claim past its hold deadline.
async fn expire(pool: &PgPool, reservation_id: Uuid) {
    sqlx::query(
        "UPDATE stock_reservations SET expires_at = NOW() - INTERVAL '1 hour' WHERE id = $1",
    )
    .bind(reservation_id)
    .execute(pool)
    .await
    .unwrap();
}

/// The location `create_order` reserves at: its `get_default_location_id`
/// picks the first active row and creates a default warehouse when the
/// table is empty, so mirror both halves and the ordering.
async fn first_active_location(pool: &PgPool) -> Uuid {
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
        "INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Default Warehouse', $2)",
    )
    .bind(id)
    .bind(format!("MAIN-{}", &id.to_string()[..8]))
    .execute(pool)
    .await
    .unwrap();
    id
}

/// Product + level row at a given location.
async fn seed_stock_at(pool: &PgPool, location_id: Uuid, available: i32) -> Uuid {
    let product_id = Uuid::new_v4();
    sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'Oversell', $2, 50, $3)")
        .bind(product_id)
        .bind(format!("oversell-{product_id}"))
        .bind(available)
        .execute(pool)
        .await
        .unwrap();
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
    product_id
}

/// A missing inventory_levels row is zero stock: the claim is refused
/// rather than served from an imaginary unlimited pile.
#[tokio::test]
async fn a_missing_stock_row_is_zero_stock() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let db = Database::new(pool.clone());
    let service = InventoryService::new(db, InventoryConfig::default());

    // Product and location exist; the level row does not.
    let product_id = Uuid::new_v4();
    sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'No Level', $2, 50, 0)")
        .bind(product_id)
        .bind(format!("nolevel-{product_id}"))
        .execute(&pool)
        .await
        .unwrap();
    let location_id = Uuid::new_v4();
    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'No Level WH', $2)")
        .bind(location_id)
        .bind(format!("NL-{}", &location_id.to_string()[..8]))
        .execute(&pool)
        .await
        .unwrap();

    let outcome = service
        .reserve_stock(claim(&pool, product_id, location_id, 1).await)
        .await;
    let err = outcome.expect_err("no level row must mean no stock");
    assert!(err.to_string().contains("Not enough stock"), "{err}");
}

/// An expired claim holds nothing: the unit is claimable again, and the
/// level row is still untouched (levels move only at commit).
#[tokio::test]
async fn an_expired_hold_stops_holding_its_unit() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let db = Database::new(pool.clone());
    let service = InventoryService::new(db, InventoryConfig::default());
    let (product_id, location_id) = seed_stock(&pool, 1).await;

    let stale = service
        .reserve_stock(claim(&pool, product_id, location_id, 1).await)
        .await
        .unwrap();
    expire(&pool, stale.id).await;

    let fresh = service
        .reserve_stock(claim(&pool, product_id, location_id, 1).await)
        .await;
    assert!(
        fresh.is_ok(),
        "an expired hold must not pin the unit: {fresh:?}"
    );
    assert_eq!(
        level(&pool, product_id, location_id).await,
        (1, 0),
        "levels move only at commit"
    );
}

/// The late commit of an expired hold cannot steal a unit a fresher live
/// claim holds; the live claim commits instead.
#[tokio::test]
async fn a_late_commit_of_an_expired_hold_loses_to_a_live_claim() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let db = Database::new(pool.clone());
    let service = InventoryService::new(db, InventoryConfig::default());
    let (product_id, location_id) = seed_stock(&pool, 1).await;

    let stale = service
        .reserve_stock(claim(&pool, product_id, location_id, 1).await)
        .await
        .unwrap();
    expire(&pool, stale.id).await;
    let fresh = service
        .reserve_stock(claim(&pool, product_id, location_id, 1).await)
        .await
        .unwrap();

    assert!(
        !service.commit_reservation(stale.id).await.unwrap(),
        "the expired claim must not take the unit the live claim holds"
    );
    assert_eq!(
        level(&pool, product_id, location_id).await,
        (1, 0),
        "a refused commit moves nothing"
    );
    assert!(service.commit_reservation(fresh.id).await.unwrap());
    assert_eq!(
        level(&pool, product_id, location_id).await,
        (0, 1),
        "the live claim commits"
    );
}

/// The same late commit does take a genuinely free unit: the customer
/// paid for it and nobody else holds it.
#[tokio::test]
async fn a_late_commit_of_an_expired_hold_takes_a_free_unit() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let db = Database::new(pool.clone());
    let service = InventoryService::new(db, InventoryConfig::default());
    let (product_id, location_id) = seed_stock(&pool, 1).await;

    let stale = service
        .reserve_stock(claim(&pool, product_id, location_id, 1).await)
        .await
        .unwrap();
    expire(&pool, stale.id).await;

    assert!(service.commit_reservation(stale.id).await.unwrap());
    assert_eq!(
        level(&pool, product_id, location_id).await,
        (0, 1),
        "a free unit is still handed to the payer"
    );
}

/// OrderService needs a payment gateway handle; create_order never calls it.
#[derive(Clone)]
struct NoGateway;

#[async_trait::async_trait]
impl PaymentGateway for NoGateway {
    fn id(&self) -> &'static str {
        "none"
    }
    fn name(&self) -> &'static str {
        "No Gateway"
    }
    async fn create_payment(&self, _request: CreatePaymentRequest) -> Result<PaymentSession> {
        Err(rcommerce_core::Error::payment_error("unused"))
    }
    async fn confirm_payment(&self, _payment_id: &str) -> Result<Payment> {
        Err(rcommerce_core::Error::payment_error("unused"))
    }
    async fn capture_payment(
        &self,
        _payment_id: &str,
        _amount: Option<Decimal>,
    ) -> Result<Payment> {
        Err(rcommerce_core::Error::payment_error("unused"))
    }
    async fn refund_payment(
        &self,
        _payment_id: &str,
        _amount: Option<Decimal>,
        _reason: &str,
    ) -> Result<Refund> {
        Err(rcommerce_core::Error::payment_error("unused"))
    }
    async fn get_payment(&self, _payment_id: &str) -> Result<Payment> {
        Err(rcommerce_core::Error::payment_error("unused"))
    }
    async fn handle_webhook(&self, _payload: &[u8], _signature: &str) -> Result<WebhookEvent> {
        Err(rcommerce_core::Error::payment_error("unused"))
    }
}

/// When a later line of a multi-line order fails, the holds the earlier
/// lines took must be released again: they have no order to cancel and
/// would pin their units forever.
#[tokio::test]
async fn a_failed_second_line_releases_the_first_lines_hold() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let db = Database::new(pool.clone());
    let service = InventoryService::new(db.clone(), InventoryConfig::default());
    let orders = OrderService::new(
        db,
        Box::new(NoGateway),
        service.clone(),
        OrderEventDispatcher::new(),
    );
    // create_order reserves at the first active location; seed there so
    // line 1 really takes the unit before line 2 fails.
    let location_id = first_active_location(&pool).await;
    let product_id = seed_stock_at(&pool, location_id, 1).await;

    let request = CreateOrderRequest {
        customer_id: None,
        customer_email: "multi@example.com".to_string(),
        billing_address_id: None,
        shipping_address_id: None,
        billing_address: None,
        shipping_address: None,
        items: vec![
            CreateOrderItem::new(product_id, None, 1, Decimal::new(10, 0), Decimal::ZERO),
            // Line 2 names a product that does not exist: the order fails
            // after line 1 has already reserved its unit.
            CreateOrderItem::new(Uuid::new_v4(), None, 1, Decimal::new(10, 0), Decimal::ZERO),
        ],
        currency: "USD".to_string(),
        subtotal: Decimal::new(20, 0),
        tax_total: Decimal::ZERO,
        shipping_total: Decimal::ZERO,
        discount_total: Decimal::ZERO,
        total: Decimal::new(20, 0),
        notes: None,
        tags: None,
        metadata: serde_json::json!({}),
        coupon_code: None,
        coupon_id: None,
        test: false,
    };
    assert!(
        orders.create_order(request).await.is_err(),
        "the missing second product must fail the order"
    );

    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM stock_reservations WHERE product_id = $1 AND status = 'active'",
    )
    .bind(product_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active, 0, "no order-less hold may survive a failed order");
    assert_eq!(
        level(&pool, product_id, location_id).await,
        (1, 0),
        "the first line's unit is free again"
    );
    assert!(
        service
            .reserve_stock(claim(&pool, product_id, location_id, 1).await)
            .await
            .is_ok(),
        "the unit is claimable again at once"
    );
}

/// A late commit must not slip past a hold that is being taken at the
/// same time. The reserve path locks the level row FOR UPDATE before it
/// inserts its hold; a commit whose level update wakes up under that lock
/// must still SEE the fresh hold. Without the commit taking the level
/// lock itself, its free check keeps the snapshot the update started
/// with, the fresh hold is invisible, and the expired claim steals the
/// unit the fresh hold was promised.
#[tokio::test]
async fn a_late_commit_cannot_slip_past_a_hold_being_taken() {
    let _guard = FILE_LOCK.lock().await;
    let Some(pool) = pool().await else { return };
    let db = Database::new(pool.clone());
    let service = InventoryService::new(db, InventoryConfig::default());
    let (product_id, location_id) = seed_stock(&pool, 1).await;

    let stale = service
        .reserve_stock(claim(&pool, product_id, location_id, 1).await)
        .await
        .unwrap();
    expire(&pool, stale.id).await;

    // What reserve does, kept open across the commit attempt: lock the
    // level row and insert a live hold in one transaction.
    let mut rival = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT available_quantity FROM inventory_levels \
         WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL \
         FOR UPDATE",
    )
    .bind(product_id)
    .bind(location_id)
    .fetch_optional(&mut *rival)
    .await
    .unwrap();
    let fresh_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO stock_reservations \
         (id, product_id, variant_id, location_id, order_id, quantity, expires_at, status) \
         VALUES ($1, $2, NULL, $3, NULL, 1, NOW() + INTERVAL '30 minutes', 'active')",
    )
    .bind(fresh_id)
    .bind(product_id)
    .bind(location_id)
    .execute(&mut *rival)
    .await
    .unwrap();

    // The late commit now waits on the level row the rival holds.
    let stale_id = stale.id;
    let commit = tokio::spawn({
        let service = service.clone();
        async move { service.commit_reservation(stale_id).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!commit.is_finished(), "the commit waits for the level row");

    // The fresh hold lands first; the late commit must then refuse.
    rival.commit().await.unwrap();
    assert!(
        !commit.await.unwrap().unwrap(),
        "the expired claim must not take the unit the fresh hold holds"
    );
    assert_eq!(
        level(&pool, product_id, location_id).await,
        (1, 0),
        "the refused commit moves nothing"
    );
    assert!(
        service.commit_reservation(fresh_id).await.unwrap(),
        "the fresh hold commits"
    );
    assert_eq!(
        level(&pool, product_id, location_id).await,
        (0, 1),
        "the unit goes to the fresh hold"
    );
}
