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

//! Integration tests for reserved-stock consistency on cancel, refund and fulfilment.
//!
//! The invariant under test: `inventory_levels.reserved_quantity` equals the
//! sum of COMMITTED reservation quantities per (product, location, variant),
//! and available stock is restocked exactly once when a committed claim ends.
//!
//! These tests require PostgreSQL. Point `TEST_DATABASE_URL` at a scratch
//! database (default `postgres://postgres@localhost:5432/rcommerce_scratch`);
//! unreachable database => the tests skip gracefully (or fail, in CI; see
//! `rcommerce_core::skip_db_test`).
use async_trait::async_trait;
use chrono::Duration;
use rcommerce_core::{
    inventory::{InventoryConfig, InventoryService, StockReservation},
    order::{lifecycle::OrderEventDispatcher, OrderService},
    payment::{
        CreatePaymentRequest, Payment, PaymentGateway, PaymentSession, Refund, RefundStatus,
        WebhookEvent,
    },
    repository::Database,
    Error, Result,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;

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
        Ok(p) => p,
        Err(e) => {
            rcommerce_core::skip_db_test(format!(
                "stock-drift tests: cannot connect to {url}: {e}"
            ));
            return None;
        }
    };
    if let Err(e) = rcommerce_core::ensure_test_migrations(&pool).await {
        rcommerce_core::skip_db_test(format!("stock-drift tests: migration failed: {e}"));
        return None;
    }
    Some(pool)
}

fn inventory_service(pool: &PgPool) -> InventoryService {
    InventoryService::new(Database::new(pool.clone()), InventoryConfig::default())
}

/// Seed a simple product with `available` units at one location, reserved 0.
async fn seed(pool: &PgPool, available: i32) -> (Uuid, Uuid) {
    let product_id = Uuid::new_v4();
    let location_id = Uuid::new_v4();
    sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'Drift Test', $2, 10, $3)")
        .bind(product_id)
        .bind(format!("drift-{product_id}"))
        .bind(available)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Drift WH', $2)")
        .bind(location_id)
        .bind(format!("DFT-{}", &location_id.to_string()[..8]))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO inventory_levels (product_id, location_id, available_quantity, reserved_quantity) VALUES ($1, $2, $3, 0)")
        .bind(product_id)
        .bind(location_id)
        .bind(available)
        .execute(pool)
        .await
        .unwrap();
    (product_id, location_id)
}

async fn levels(pool: &PgPool, product_id: Uuid, location_id: Uuid) -> (i32, i32) {
    sqlx::query_as::<_, (i32, i32)>(
        "SELECT available_quantity, reserved_quantity FROM inventory_levels WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL",
    )
    .bind(product_id)
    .bind(location_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn reservation_status(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar::<_, String>("SELECT status::text FROM stock_reservations WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn reservation_quantity(pool: &PgPool, id: Uuid) -> i32 {
    sqlx::query_scalar::<_, i32>("SELECT quantity FROM stock_reservations WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Reserve `qty` units (active) then commit them, returning the reservation id.
/// After commit: available -= qty, reserved += qty.
async fn reserve_and_commit(
    service: &InventoryService,
    product_id: Uuid,
    location_id: Uuid,
    qty: i32,
) -> Uuid {
    let expires = chrono::Utc::now() + Duration::minutes(30);
    let id = service
        .reserve_stock(StockReservation::new(
            product_id,
            None,
            location_id,
            None,
            qty,
            expires,
        ))
        .await
        .unwrap()
        .id;
    assert!(service.commit_reservation(id).await.unwrap());
    id
}

#[tokio::test]
async fn cancel_of_paid_claim_restocks_and_clears_reserved() {
    let Some(pool) = pool().await else { return };
    let service = inventory_service(&pool);
    let (product_id, location_id) = seed(&pool, 10).await;
    let id = reserve_and_commit(&service, product_id, location_id, 3).await;
    assert_eq!(levels(&pool, product_id, location_id).await, (7, 3));

    // Releasing the committed claim (what cancel_order does) restocks once.
    assert!(service.release_reservation(id, 3).await.unwrap());
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
    assert_eq!(reservation_status(&pool, id).await, "released");
}

#[tokio::test]
async fn partial_release_then_full_restocks_exactly_once() {
    // The quantity-aware release is service-level.
    // "Refund 1 of 3, then a full refund" must leave reserved 0 and available
    // restored exactly once.
    let Some(pool) = pool().await else { return };
    let service = inventory_service(&pool);
    let (product_id, location_id) = seed(&pool, 10).await;
    let id = reserve_and_commit(&service, product_id, location_id, 3).await;
    assert_eq!(levels(&pool, product_id, location_id).await, (7, 3));

    // Partial release of 1: restock 1, reservation stays committed for 2.
    assert!(service.release_reservation(id, 1).await.unwrap());
    assert_eq!(levels(&pool, product_id, location_id).await, (8, 2));
    assert_eq!(reservation_status(&pool, id).await, "committed");
    assert_eq!(reservation_quantity(&pool, id).await, 2);

    // Full release of the remaining 2: reserved 0, available back to 10 once.
    assert!(service.release_reservation(id, 2).await.unwrap());
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
    assert_eq!(reservation_status(&pool, id).await, "released");
}

#[tokio::test]
async fn fulfillment_ends_claim_without_restock() {
    let Some(pool) = pool().await else { return };
    let service = inventory_service(&pool);
    let (product_id, location_id) = seed(&pool, 10).await;
    let id = reserve_and_commit(&service, product_id, location_id, 3).await;
    assert_eq!(levels(&pool, product_id, location_id).await, (7, 3));

    // Fulfillment: goods leave, reserved drops, available UNCHANGED.
    assert!(service.fulfill_reservation(id, 3).await.unwrap());
    assert_eq!(levels(&pool, product_id, location_id).await, (7, 0));
    assert_eq!(reservation_status(&pool, id).await, "fulfilled");
}

#[tokio::test]
async fn double_release_is_a_noop() {
    let Some(pool) = pool().await else { return };
    let service = inventory_service(&pool);
    let (product_id, location_id) = seed(&pool, 10).await;
    let id = reserve_and_commit(&service, product_id, location_id, 3).await;
    assert!(service.release_reservation(id, 3).await.unwrap());
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));

    // Second release must not restock again.
    assert!(!service.release_reservation(id, 3).await.unwrap());
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
}

#[tokio::test]
async fn release_after_fulfillment_is_a_noop() {
    let Some(pool) = pool().await else { return };
    let service = inventory_service(&pool);
    let (product_id, location_id) = seed(&pool, 10).await;
    let id = reserve_and_commit(&service, product_id, location_id, 3).await;
    assert!(service.fulfill_reservation(id, 3).await.unwrap());
    assert_eq!(levels(&pool, product_id, location_id).await, (7, 0));

    assert!(!service.release_reservation(id, 3).await.unwrap());
    assert_eq!(levels(&pool, product_id, location_id).await, (7, 0));
}

#[tokio::test]
async fn releasing_active_reservation_does_not_move_stock() {
    // Abandon path: an ACTIVE reservation never moved stock, so releasing it
    // leaves the levels untouched.
    let Some(pool) = pool().await else { return };
    let service = inventory_service(&pool);
    let (product_id, location_id) = seed(&pool, 10).await;
    let expires = chrono::Utc::now() + Duration::minutes(30);
    let id = service
        .reserve_stock(StockReservation::new(
            product_id,
            None,
            location_id,
            None,
            3,
            expires,
        ))
        .await
        .unwrap()
        .id;
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));

    assert!(service.release_reservation(id, 3).await.unwrap());
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
    assert_eq!(reservation_status(&pool, id).await, "released");
}

// ---- Order-level wiring: cancel_order / abandon -------------------------

struct RefundingGateway;

#[async_trait]
impl PaymentGateway for RefundingGateway {
    fn id(&self) -> &'static str {
        "mock"
    }
    fn name(&self) -> &'static str {
        "Refunding Test Gateway"
    }
    async fn create_payment(&self, _r: CreatePaymentRequest) -> Result<PaymentSession> {
        Err(Error::payment_error("unexpected create"))
    }
    async fn confirm_payment(&self, _id: &str) -> Result<Payment> {
        Err(Error::payment_error("unexpected confirm"))
    }
    async fn capture_payment(&self, _id: &str, _a: Option<Decimal>) -> Result<Payment> {
        Err(Error::payment_error("unexpected capture"))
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
            amount: amount.unwrap_or(Decimal::new(20, 0)),
            currency: "USD".to_string(),
            status: RefundStatus::Succeeded,
            reason: reason.to_string(),
            created_at: chrono::Utc::now(),
        })
    }
    async fn get_payment(&self, _id: &str) -> Result<Payment> {
        Err(Error::payment_error("unexpected get"))
    }
    async fn handle_webhook(&self, _p: &[u8], _s: &str) -> Result<WebhookEvent> {
        Err(Error::payment_error("unexpected webhook"))
    }
}

fn order_service(pool: &PgPool) -> OrderService {
    OrderService::new(
        Database::new(pool.clone()),
        Box::new(RefundingGateway),
        inventory_service(pool),
        OrderEventDispatcher::new(),
    )
}

/// Seed a paid order with a COMMITTED reservation of 2 units; levels already
/// reflect the commit (available 8, reserved 2).
async fn seed_paid_order(pool: &PgPool) -> (Uuid, Uuid, Uuid, Uuid) {
    let (product_id, location_id) = seed(pool, 10).await;
    // Simulate the commit having moved stock: available 8, reserved 2.
    sqlx::query("UPDATE inventory_levels SET available_quantity = 8, reserved_quantity = 2 WHERE product_id = $1 AND location_id = $2")
        .bind(product_id)
        .bind(location_id)
        .execute(pool)
        .await
        .unwrap();
    let order_id = Uuid::new_v4();
    let reservation_id = Uuid::new_v4();
    sqlx::query("INSERT INTO orders (id, order_number, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) VALUES ($1, $2, 'drift@example.com', 'USD', 20, 20, 'confirmed', 'paid', 'pending')")
        .bind(order_id)
        .bind(format!("DRIFT-{order_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO order_items (order_id, product_id, title, quantity, price, total) VALUES ($1, $2, 'Drift Test', 2, 10, 20)")
        .bind(order_id)
        .bind(product_id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) VALUES ($1, $2, 20, 'USD', 'paid', 'mock', $3)")
        .bind(Uuid::new_v4())
        .bind(order_id)
        .bind(format!("intent_drift_{order_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO stock_reservations (id, product_id, location_id, order_id, quantity, status, expires_at) VALUES ($1, $2, $3, $4, 2, 'committed', NOW() + INTERVAL '30 minutes')")
        .bind(reservation_id)
        .bind(product_id)
        .bind(location_id)
        .bind(order_id)
        .execute(pool)
        .await
        .unwrap();
    (order_id, reservation_id, product_id, location_id)
}

#[tokio::test]
async fn cancel_order_restocks_committed_claim() {
    let Some(pool) = pool().await else { return };
    let service = order_service(&pool);
    let (order_id, reservation_id, product_id, location_id) = seed_paid_order(&pool).await;
    assert_eq!(levels(&pool, product_id, location_id).await, (8, 2));

    service
        .cancel_order(order_id, "customer request".to_string())
        .await
        .unwrap();

    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
    assert_eq!(reservation_status(&pool, reservation_id).await, "released");
}

#[tokio::test]
async fn double_cancel_does_not_double_restock() {
    let Some(pool) = pool().await else { return };
    let service = order_service(&pool);
    let (order_id, _reservation_id, product_id, location_id) = seed_paid_order(&pool).await;
    service
        .cancel_order(order_id, "first".to_string())
        .await
        .unwrap();
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));

    // Second cancel is rejected by the lifecycle guard; stock stays put.
    let second = service.cancel_order(order_id, "second".to_string()).await;
    assert!(second.is_err());
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
}

#[tokio::test]
async fn abandon_unpaid_active_reservation_leaves_levels_unchanged() {
    let Some(pool) = pool().await else { return };
    let service = order_service(&pool);
    let (product_id, location_id) = seed(&pool, 10).await;
    let order_id = Uuid::new_v4();
    let reservation_id = Uuid::new_v4();
    sqlx::query("INSERT INTO orders (id, order_number, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) VALUES ($1, $2, 'drift@example.com', 'USD', 20, 20, 'pending', 'pending', 'pending')")
        .bind(order_id)
        .bind(format!("DRIFT-{order_id}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO stock_reservations (id, product_id, location_id, order_id, quantity, status, expires_at) VALUES ($1, $2, $3, $4, 2, 'active', NOW() + INTERVAL '30 minutes')")
        .bind(reservation_id)
        .bind(product_id)
        .bind(location_id)
        .bind(order_id)
        .execute(&pool)
        .await
        .unwrap();

    service
        .cancel_order(order_id, "abandoned".to_string())
        .await
        .unwrap();

    // Active reservation never moved stock: levels unchanged.
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
    assert_eq!(reservation_status(&pool, reservation_id).await, "released");
}

#[tokio::test]
async fn fulfill_order_ends_committed_claim() {
    let Some(pool) = pool().await else { return };
    let service = order_service(&pool);
    let (order_id, reservation_id, product_id, location_id) = seed_paid_order(&pool).await;
    assert_eq!(levels(&pool, product_id, location_id).await, (8, 2));

    service.fulfill_order(order_id).await.unwrap();

    // Goods shipped: reserved drops to 0, available unchanged at 8.
    assert_eq!(levels(&pool, product_id, location_id).await, (8, 0));
    assert_eq!(reservation_status(&pool, reservation_id).await, "fulfilled");
}
// ---- Refund reconciliation ----------------------------------------------

async fn product_stock(pool: &PgPool, product_id: Uuid) -> i32 {
    sqlx::query_scalar::<_, i32>("SELECT inventory_quantity FROM products WHERE id = $1")
        .bind(product_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Mark the order's latest payment fully refunded so reconcile_order_refund
/// proceeds (payment status 'refunded' + a refunded refunds row >= amount).
async fn mark_fully_refunded(pool: &PgPool, order_id: Uuid) {
    let payment_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM payments WHERE order_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(order_id)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE payments SET status = 'refunded' WHERE id = $1")
        .bind(payment_id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO refunds (id, payment_id, order_id, amount, currency, reason, status, gateway_refund_id, settled_at, created_at, updated_at) \
         VALUES ($1, $2, $3, 20, 'USD', 'test', 'refunded', $4, NOW(), NOW(), NOW())",
    )
    .bind(Uuid::new_v4())
    .bind(payment_id)
    .bind(order_id)
    .bind(format!("refund_{order_id}"))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn full_refund_restocks_committed_claim_via_release() {
    let Some(pool) = pool().await else { return };
    let service = order_service(&pool);
    let (order_id, reservation_id, product_id, location_id) = seed_paid_order(&pool).await;
    assert_eq!(levels(&pool, product_id, location_id).await, (8, 2));
    mark_fully_refunded(&pool, order_id).await;

    assert!(service.reconcile_order_refund(order_id).await.unwrap());

    // Restocked through the release: available back to 10, reserved 0.
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
    assert_eq!(reservation_status(&pool, reservation_id).await, "released");
    assert_eq!(product_stock(&pool, product_id).await, 12);
}

#[tokio::test]
async fn full_refund_after_fulfillment_restocks_nothing() {
    let Some(pool) = pool().await else { return };
    let service = order_service(&pool);
    let (order_id, reservation_id, product_id, location_id) = seed_paid_order(&pool).await;
    service.fulfill_order(order_id).await.unwrap();
    assert_eq!(levels(&pool, product_id, location_id).await, (8, 0));
    assert_eq!(reservation_status(&pool, reservation_id).await, "fulfilled");
    mark_fully_refunded(&pool, order_id).await;

    assert!(service.reconcile_order_refund(order_id).await.unwrap());

    // Fulfilled claim: returned goods need their own decision (out of scope),
    // so no phantom stock — available and products unchanged.
    assert_eq!(levels(&pool, product_id, location_id).await, (8, 0));
    assert_eq!(product_stock(&pool, product_id).await, 10);
    assert_eq!(reservation_status(&pool, reservation_id).await, "fulfilled");
}

#[tokio::test]
async fn refund_after_cancel_restocks_once() {
    let Some(pool) = pool().await else { return };
    let service = order_service(&pool);
    let (order_id, _reservation_id, product_id, location_id) = seed_paid_order(&pool).await;
    service
        .cancel_order(order_id, "cancel".to_string())
        .await
        .unwrap();
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));

    // A full refund after cancel must not restock again (claim excludes
    // cancelled orders; the released reservation is not a fallback either).
    let _ = service.reconcile_order_refund(order_id).await.unwrap();
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
    assert_eq!(product_stock(&pool, product_id).await, 10);
}

#[tokio::test]
async fn refund_with_released_reservation_does_not_fallback_restock() {
    let Some(pool) = pool().await else { return };
    let service = order_service(&pool);
    let (order_id, reservation_id, product_id, location_id) = seed_paid_order(&pool).await;
    // Simulate an already-released claim with stock restored; order still paid.
    sqlx::query("UPDATE stock_reservations SET status = 'released' WHERE id = $1")
        .bind(reservation_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE inventory_levels SET available_quantity = 10, reserved_quantity = 0 WHERE product_id = $1 AND location_id = $2")
        .bind(product_id)
        .bind(location_id)
        .execute(&pool)
        .await
        .unwrap();
    mark_fully_refunded(&pool, order_id).await;

    assert!(service.reconcile_order_refund(order_id).await.unwrap());

    // Reservation row exists (released) => no legacy fallback, no double restock.
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
    assert_eq!(product_stock(&pool, product_id).await, 10);
}

#[tokio::test]
async fn partial_money_refund_restocks_nothing() {
    let Some(pool) = pool().await else { return };
    let service = order_service(&pool);
    let (order_id, reservation_id, product_id, location_id) = seed_paid_order(&pool).await;

    // Partial money refund (10 of 20): restocks nothing, claim stays committed.
    service
        .refund_order(order_id, Some(Decimal::new(10, 0)), "partial".to_string())
        .await
        .unwrap();

    assert_eq!(levels(&pool, product_id, location_id).await, (8, 2));
    assert_eq!(reservation_status(&pool, reservation_id).await, "committed");
    assert_eq!(product_stock(&pool, product_id).await, 10);
}

/// Two order lines for the same product and variant create two reservation
/// rows. A full refund must release EACH with its own quantity (a LIMIT 1
/// lookup would release one row twice and leave the other committed).
#[tokio::test]
async fn refund_releases_all_reservations_for_two_lines_same_product() {
    let Some(pool) = pool().await else { return };
    let service = order_service(&pool);
    let (product_id, location_id) = seed(&pool, 10).await;
    // Post-commit levels for 5 units (2 + 3) held against a seed of 10.
    sqlx::query("UPDATE inventory_levels SET available_quantity = 5, reserved_quantity = 5 WHERE product_id = $1 AND location_id = $2")
        .bind(product_id)
        .bind(location_id)
        .execute(&pool)
        .await
        .unwrap();
    let order_id = Uuid::new_v4();
    sqlx::query("INSERT INTO orders (id, order_number, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) VALUES ($1, $2, 'drift@example.com', 'USD', 50, 50, 'confirmed', 'paid', 'pending')")
        .bind(order_id)
        .bind(format!("DRIFT-{order_id}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO order_items (order_id, product_id, title, quantity, price, total) VALUES ($1, $2, 'Drift Test', 2, 10, 20)")
        .bind(order_id)
        .bind(product_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO order_items (order_id, product_id, title, quantity, price, total) VALUES ($1, $2, 'Drift Test', 3, 10, 30)")
        .bind(order_id)
        .bind(product_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) VALUES ($1, $2, 50, 'USD', 'paid', 'mock', $3)")
        .bind(Uuid::new_v4())
        .bind(order_id)
        .bind(format!("intent_drift_{order_id}"))
        .execute(&pool)
        .await
        .unwrap();
    let res_a = Uuid::new_v4();
    let res_b = Uuid::new_v4();
    sqlx::query("INSERT INTO stock_reservations (id, product_id, location_id, order_id, quantity, status, expires_at) VALUES ($1, $2, $3, $4, 2, 'committed', NOW() + INTERVAL '30 minutes')")
        .bind(res_a)
        .bind(product_id)
        .bind(location_id)
        .bind(order_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO stock_reservations (id, product_id, location_id, order_id, quantity, status, expires_at) VALUES ($1, $2, $3, $4, 3, 'committed', NOW() + INTERVAL '30 minutes')")
        .bind(res_b)
        .bind(product_id)
        .bind(location_id)
        .bind(order_id)
        .execute(&pool)
        .await
        .unwrap();
    let payment_id: Uuid =
        sqlx::query_scalar("SELECT id FROM payments WHERE order_id = $1 LIMIT 1")
            .bind(order_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("UPDATE payments SET status = 'refunded' WHERE id = $1")
        .bind(payment_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO refunds (id, payment_id, order_id, amount, currency, reason, status, gateway_refund_id, settled_at, created_at, updated_at) VALUES ($1, $2, $3, 50, 'USD', 'test', 'refunded', $4, NOW(), NOW(), NOW())")
        .bind(Uuid::new_v4())
        .bind(payment_id)
        .bind(order_id)
        .bind(format!("refund_{order_id}"))
        .execute(&pool)
        .await
        .unwrap();

    assert!(service.reconcile_order_refund(order_id).await.unwrap());

    // Both rows released, all 5 units returned once.
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
    assert_eq!(product_stock(&pool, product_id).await, 15);
    assert_eq!(reservation_status(&pool, res_a).await, "released");
    assert_eq!(reservation_status(&pool, res_b).await, "released");
}

/// Mixed lines on one product: line A (2 units) has a committed reservation,
/// line B (3 units) has none. A refund restocks only A's reservation-backed
/// units in levels, products AND movements — B was never held in reserved, so
/// it must not be counted (the old per-item path over-counted B in products
/// and movements while levels restocked only A).
#[tokio::test]
async fn mixed_lines_same_product_restock_only_reservation_backed_units() {
    let Some(pool) = pool().await else { return };
    let service = order_service(&pool);
    let (product_id, location_id) = seed(&pool, 10).await;
    sqlx::query("UPDATE inventory_levels SET available_quantity = 8, reserved_quantity = 2 WHERE product_id = $1 AND location_id = $2")
        .bind(product_id)
        .bind(location_id)
        .execute(&pool)
        .await
        .unwrap();
    let order_id = Uuid::new_v4();
    sqlx::query("INSERT INTO orders (id, order_number, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) VALUES ($1, $2, 'drift@example.com', 'USD', 50, 50, 'confirmed', 'paid', 'pending')")
        .bind(order_id)
        .bind(format!("DRIFT-{order_id}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO order_items (order_id, product_id, title, quantity, price, total) VALUES ($1, $2, 'Drift Test', 2, 10, 20)")
        .bind(order_id)
        .bind(product_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO order_items (order_id, product_id, title, quantity, price, total) VALUES ($1, $2, 'Drift Test', 3, 10, 30)")
        .bind(order_id)
        .bind(product_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) VALUES ($1, $2, 50, 'USD', 'paid', 'mock', $3)")
        .bind(Uuid::new_v4())
        .bind(order_id)
        .bind(format!("intent_drift_{order_id}"))
        .execute(&pool)
        .await
        .unwrap();
    let res_a = Uuid::new_v4();
    sqlx::query("INSERT INTO stock_reservations (id, product_id, location_id, order_id, quantity, status, expires_at) VALUES ($1, $2, $3, $4, 2, 'committed', NOW() + INTERVAL '30 minutes')")
        .bind(res_a)
        .bind(product_id)
        .bind(location_id)
        .bind(order_id)
        .execute(&pool)
        .await
        .unwrap();
    let payment_id: Uuid =
        sqlx::query_scalar("SELECT id FROM payments WHERE order_id = $1 LIMIT 1")
            .bind(order_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("UPDATE payments SET status = 'refunded' WHERE id = $1")
        .bind(payment_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO refunds (id, payment_id, order_id, amount, currency, reason, status, gateway_refund_id, settled_at, created_at, updated_at) VALUES ($1, $2, $3, 50, 'USD', 'test', 'refunded', $4, NOW(), NOW(), NOW())")
        .bind(Uuid::new_v4())
        .bind(payment_id)
        .bind(order_id)
        .bind(format!("refund_{order_id}"))
        .execute(&pool)
        .await
        .unwrap();

    assert!(service.reconcile_order_refund(order_id).await.unwrap());

    // Only A's 2 units return: levels 10/0, products 12 (not 15), movements sum 2.
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
    assert_eq!(product_stock(&pool, product_id).await, 12);
    let movement_units: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(quantity), 0) FROM stock_movements WHERE product_id = $1 AND reference = 'order_refund'")
        .bind(product_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(movement_units, 2);
    assert_eq!(reservation_status(&pool, res_a).await, "released");
}

/// A commit whose inventory_levels row is missing must leave the reservation
/// ACTIVE (not flip it to committed): release and fulfil refuse to clear a
/// claim with no level row, so committing it here would strand it committed
/// forever and the drift report would flag it permanently.
#[tokio::test]
async fn commit_with_no_level_row_stays_active() {
    let Some(pool) = pool().await else { return };
    let service = inventory_service(&pool);
    let (product_id, location_id) = seed(&pool, 10).await;
    // Remove the level row so the commit matches nothing.
    sqlx::query("DELETE FROM inventory_levels WHERE product_id = $1 AND location_id = $2")
        .bind(product_id)
        .bind(location_id)
        .execute(&pool)
        .await
        .unwrap();
    let reservation_id = Uuid::new_v4();
    sqlx::query("INSERT INTO stock_reservations (id, product_id, location_id, quantity, status, expires_at) VALUES ($1, $2, $3, 2, 'active', NOW() + INTERVAL '30 minutes')")
        .bind(reservation_id)
        .bind(product_id)
        .bind(location_id)
        .execute(&pool)
        .await
        .unwrap();

    assert!(!service.commit_reservation(reservation_id).await.unwrap());
    assert_eq!(reservation_status(&pool, reservation_id).await, "active");
}

/// The drift report's second section lists paid orders whose reservations
/// never reached 'committed' — the failed-commit case, while the claim is
/// still active AND after it expires. Normally committed claims and released
/// claims of cancelled orders must not appear.
#[tokio::test]
async fn drift_report_lists_paid_orders_whose_claims_never_committed() {
    use sqlx::Row;
    let Some(pool) = pool().await else { return };

    // A paid order whose claim is still active (commit returned false).
    let (_active_order, active_reservation_id, _, _) = seed_paid_order(&pool).await;
    sqlx::query("UPDATE stock_reservations SET status = 'active' WHERE id = $1")
        .bind(active_reservation_id)
        .execute(&pool)
        .await
        .unwrap();

    // A paid order whose claim already expired (the after-TTL shape).
    let (_expired_order, expired_reservation_id, _, _) = seed_paid_order(&pool).await;
    sqlx::query("UPDATE stock_reservations SET status = 'expired' WHERE id = $1")
        .bind(expired_reservation_id)
        .execute(&pool)
        .await
        .unwrap();

    // Controls: a normally committed claim on a paid order, and a released
    // claim on a cancelled order — neither belongs in the report.
    let (_committed_order, committed_reservation_id, _, _) = seed_paid_order(&pool).await;
    let (cancelled_order, _cancelled_reservation_id, _, _) = seed_paid_order(&pool).await;
    sqlx::query("UPDATE orders SET status = 'cancelled' WHERE id = $1")
        .bind(cancelled_order)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE stock_reservations SET status = 'released' WHERE order_id = $1")
        .bind(cancelled_order)
        .execute(&pool)
        .await
        .unwrap();

    let report = std::fs::read_to_string(format!(
        "{}/sql/reserved_drift_report.sql",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    // Execute the file's statements one by one: raw_sql over the whole file
    // would only yield the first result set that returns rows. Comment lines
    // are stripped first so a semicolon inside a comment cannot split a
    // statement.
    let sql_only = report
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut rows = Vec::new();
    for stmt in sql_only.split(';') {
        if stmt.trim().is_empty() {
            continue;
        }
        rows.extend(
            sqlx::raw_sql(sqlx::AssertSqlSafe(stmt))
                .fetch_all(&pool)
                .await
                .unwrap(),
        );
    }
    let flagged: Vec<Uuid> = rows
        .iter()
        .filter_map(|r| r.try_get::<Uuid, _>("reservation_id").ok())
        .collect();
    let flagged_orders: Vec<Uuid> = rows
        .iter()
        .filter_map(|r| r.try_get::<Uuid, _>("order_id").ok())
        .collect();

    assert!(
        flagged.contains(&active_reservation_id),
        "the paid order's active claim must be listed by the drift report"
    );
    assert!(
        flagged.contains(&expired_reservation_id),
        "the paid order's expired claim must be listed by the drift report"
    );
    assert!(
        !flagged.contains(&committed_reservation_id),
        "a committed claim is healthy and must not be listed"
    );
    assert!(
        !flagged_orders.contains(&cancelled_order),
        "a cancelled order's released claim must not be listed"
    );
}

/// The release core reports the units it actually moved under the row lock
/// (the request clamped to the claim's remainder), so callers mirroring the
/// restock use that number rather than their pre-lock snapshot.
#[tokio::test]
async fn release_core_returns_units_actually_moved() {
    let Some(pool) = pool().await else { return };
    let service = inventory_service(&pool);
    let (_order_id, reservation_id, product_id, location_id) = seed_paid_order(&pool).await;
    let mut conn = pool.acquire().await.unwrap();

    // Request more than the claim holds: clamped to the claim's 2 units.
    let outcome = service
        .release_reservation_on(reservation_id, 5, &mut conn)
        .await
        .unwrap();
    assert!(outcome.changed);
    assert_eq!(outcome.units_moved, 2);
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));

    // A second release moves nothing.
    let outcome = service
        .release_reservation_on(reservation_id, 5, &mut conn)
        .await
        .unwrap();
    assert!(!outcome.changed);
    assert_eq!(outcome.units_moved, 0);
    assert_eq!(levels(&pool, product_id, location_id).await, (10, 0));
}
