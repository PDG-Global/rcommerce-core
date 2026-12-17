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

//! Route-level test: a real shipment through the admin fulfillment route ends
//! the committed stock claim, and a later full refund does not restock goods
//! that already shipped (available must not rise).
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; skips gracefully without it.
use std::sync::Arc;

use axum::{extract::State, Extension, Json};
use rcommerce_api::middleware::JwtAuth;
use rcommerce_api::routes::order::{create_fulfillment, CreateFulfillmentRequest};
use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::payment::agnostic::PaymentService;
use rcommerce_core::payment::gateways::MockPaymentGateway;
use rcommerce_core::repository::cart_repository::PgCartRepository;
use rcommerce_core::repository::coupon_repository::PgCouponRepository;
use rcommerce_core::repository::{
    CustomerRepository, Database, PostgresApiKeyRepository, PostgresSubscriptionRepository,
    ProductRepository,
};
use rcommerce_core::services::{
    AuthService, CartService, CheckoutConfig, CheckoutService, CouponService, CustomerService,
    OrderService, ProductService,
};
use rcommerce_core::shipping::ShippingProviderFactory;
use rcommerce_core::{Config, FileUploadService, StripeGateway};
use sqlx::PgPool;
use uuid::Uuid;

fn test_db_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres@localhost:5432/rcommerce_scratch".to_string())
}

async fn test_pool() -> Option<PgPool> {
    let url = test_db_url();
    let pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Skipping fulfillment-stock test: cannot connect to {url}: {e}");
            return None;
        }
    };
    if let Err(e) = rcommerce_core::ensure_test_migrations(&pool).await {
        eprintln!("Skipping fulfillment-stock test: migration failed: {e}");
        return None;
    }
    Some(pool)
}

async fn test_app_state(pool: PgPool, payment_service: PaymentService) -> AppState {
    let db = Database::new(pool.clone());
    let product_service = ProductService::new(ProductRepository::new(db.clone()));
    let customer_service = CustomerService::new(CustomerRepository::new(db.clone()));
    let auth_service = AuthService::new(Config::default());
    let cart_repo: Arc<dyn rcommerce_core::repository::CartRepository> =
        Arc::new(PgCartRepository::new(pool.clone()));
    let coupon_repo: Arc<dyn rcommerce_core::repository::CouponRepository> =
        Arc::new(PgCouponRepository::new(pool.clone()));
    let coupon_service_arc = Arc::new(CouponService::new(coupon_repo.clone(), cart_repo.clone()));
    let cart_service = Arc::new(
        CartService::new(
            cart_repo.clone(),
            coupon_repo.clone(),
            coupon_service_arc.clone(),
        )
        .with_bundle_service(Arc::new(rcommerce_core::BundleService::new(db.clone())))
        .with_database(db.clone()),
    );
    let inventory_service = Arc::new(InventoryService::new(
        db.clone(),
        InventoryConfig::default(),
    ));
    let order_service = Arc::new(OrderService::new(
        db.clone(),
        Box::new(StripeGateway::new(
            "sk_test_dummy".to_string(),
            "whsec_dummy".to_string(),
        )),
        inventory_service.as_ref().clone(),
        OrderEventDispatcher::new(),
    ));
    let tax_service = Arc::new(rcommerce_core::tax::DefaultTaxService::new(pool.clone()));
    let shipping_factory = Arc::new(ShippingProviderFactory::new());
    let payment_gateway: Arc<dyn rcommerce_core::PaymentGateway> = Arc::new(StripeGateway::new(
        "sk_test_dummy".to_string(),
        "whsec_dummy".to_string(),
    ));
    let checkout_service = Arc::new(CheckoutService::new(
        cart_service.clone(),
        tax_service.clone(),
        order_service.clone(),
        payment_gateway,
        shipping_factory.clone(),
        CheckoutConfig::default(),
    ));

    AppState::new(AppStateParams::new(
        product_service,
        customer_service,
        auth_service,
        db,
        None,
        PostgresApiKeyRepository::new(pool.clone()),
        PostgresSubscriptionRepository::new(pool),
        CouponService::new(coupon_repo, cart_repo),
        payment_service,
        FileUploadService::new_local(
            std::path::PathBuf::from("./test_uploads"),
            "http://localhost:8080/uploads".to_string(),
        )
        .unwrap(),
        cart_service,
        order_service,
        tax_service,
        shipping_factory,
        checkout_service,
        None,
        inventory_service,
        None,
        None,
        None,
        Default::default(),
        Default::default(),
        "USD".to_string(),
        None,
    ))
    .await
}

fn admin() -> JwtAuth {
    JwtAuth {
        customer_id: Uuid::new_v4(),
        email: "admin@example.com".to_string(),
        permissions: vec!["admin".to_string()],
    }
}

async fn levels(pool: &PgPool, product_id: Uuid, location_id: Uuid) -> (i32, i32) {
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
async fn ship_through_admin_route_then_full_refund_does_not_restock() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let mut payment_service = PaymentService::new("mock".to_string());
    payment_service.register_gateway("mock".to_string(), Box::new(MockPaymentGateway::new()));
    let state = test_app_state(pool.clone(), payment_service).await;

    // Seed a product/location with 10 units, a paid order of 2 units, and a
    // committed reservation; levels reflect the commit (available 8, reserved 2).
    let product_id = Uuid::new_v4();
    let location_id = Uuid::new_v4();
    let order_id = Uuid::new_v4();
    let reservation_id = Uuid::new_v4();
    let customer_id = Uuid::new_v4();
    sqlx::query("INSERT INTO customers (id, email, first_name, last_name, currency) VALUES ($1, $2, 'Test', 'Buyer', 'USD')")
        .bind(customer_id)
        .bind(format!("fulfill-{customer_id}@example.com"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'Fulfill Test', $2, 10, 10)")
        .bind(product_id)
        .bind(format!("fulfill-{product_id}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Fulfill WH', $2)")
        .bind(location_id)
        .bind(format!("FUL-{}", &location_id.to_string()[..8]))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO inventory_levels (product_id, location_id, available_quantity, reserved_quantity) VALUES ($1, $2, 8, 2)")
        .bind(product_id)
        .bind(location_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) VALUES ($1, $2, $3, 'fulfill@example.com', 'USD', 20, 20, 'confirmed', 'paid', 'pending')")
        .bind(order_id)
        .bind(format!("FUL-{order_id}"))
        .bind(customer_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO order_items (order_id, product_id, title, quantity, price, total) VALUES ($1, $2, 'Fulfill Test', 2, 10, 20)")
        .bind(order_id)
        .bind(product_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) VALUES ($1, $2, 20, 'USD', 'paid', 'mock', $3)")
        .bind(Uuid::new_v4())
        .bind(order_id)
        .bind(format!("intent_fulfill_{order_id}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO stock_reservations (id, product_id, location_id, order_id, quantity, status, expires_at) VALUES ($1, $2, $3, $4, 2, 'committed', NOW() + INTERVAL '30 minutes')")
        .bind(reservation_id)
        .bind(product_id)
        .bind(location_id)
        .bind(order_id)
        .execute(&pool)
        .await
        .unwrap();

    // Real shipment through the admin route.
    let (status, _body) = create_fulfillment(
        State(state.clone()),
        Extension(admin()),
        rcommerce_api::admin_audit::AuditContext::default(),
        axum::extract::Path(order_id),
        Json(CreateFulfillmentRequest {
            carrier: "dhl".to_string(),
            tracking_number: "1234567890".to_string(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(status, axum::http::StatusCode::CREATED);

    // Shipping ended the claim: reserved 0, available unchanged at 8.
    assert_eq!(levels(&pool, product_id, location_id).await, (8, 0));
    let res_status: String =
        sqlx::query_scalar("SELECT status::text FROM stock_reservations WHERE id = $1")
            .bind(reservation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(res_status, "fulfilled");

    // A later full refund must NOT restock shipped goods: available stays 8.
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
    sqlx::query("INSERT INTO refunds (id, payment_id, order_id, amount, currency, reason, status, gateway_refund_id, settled_at, created_at, updated_at) VALUES ($1, $2, $3, 20, 'USD', 'test', 'refunded', $4, NOW(), NOW(), NOW())")
        .bind(Uuid::new_v4())
        .bind(payment_id)
        .bind(order_id)
        .bind(format!("refund_fulfill_{order_id}"))
        .execute(&pool)
        .await
        .unwrap();
    let _ = state
        .order_service
        .reconcile_order_refund(order_id)
        .await
        .unwrap();

    assert_eq!(levels(&pool, product_id, location_id).await, (8, 0));
    let product_stock: i32 =
        sqlx::query_scalar("SELECT inventory_quantity FROM products WHERE id = $1")
            .bind(product_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(product_stock, 10);
}

/// Two orders sharing products A and B in OPPOSITE line order, fulfilled
/// concurrently through the real admin route (one transaction each). The
/// reservation SELECT's ORDER BY (product_id, variant_id, location_id, id)
/// makes both transactions lock level rows in the same global order; without
/// it the staged overlap below deadlocks (40P01 -> HTTP 500). Pre-existing
/// hazard, fixed with #124's lock-order sweep.
#[tokio::test]
async fn concurrent_fulfillments_opposite_line_order_no_deadlock() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let mut payment_service = PaymentService::new("mock".to_string());
    payment_service.register_gateway("mock".to_string(), Box::new(MockPaymentGateway::new()));
    let state = test_app_state(pool.clone(), payment_service).await;

    for iteration in 0..3 {
        let customer_id = Uuid::new_v4();
        let product_a = Uuid::new_v4();
        let product_b = Uuid::new_v4();
        let location_id = Uuid::new_v4();
        let order1 = Uuid::new_v4();
        let order2 = Uuid::new_v4();
        sqlx::query("INSERT INTO customers (id, email, first_name, last_name, currency) VALUES ($1, $2, 'Race', 'Buyer', 'USD')")
            .bind(customer_id)
            .bind(format!("fulfill-race-{customer_id}@example.com"))
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Race WH', $2)")
            .bind(location_id)
            .bind(format!("FRACE-{}", &location_id.to_string()[..8]))
            .execute(&pool)
            .await
            .unwrap();
        for (pid, tag) in [(product_a, "A"), (product_b, "B")] {
            sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, $2, $3, 10, 10)")
                .bind(pid)
                .bind(format!("Fulfill Race {tag}"))
                .bind(format!("fulfill-race-{pid}"))
                .execute(&pool).await.unwrap();
            // 2 units committed per order x 2 orders = reserved 4.
            sqlx::query("INSERT INTO inventory_levels (product_id, location_id, available_quantity, reserved_quantity) VALUES ($1, $2, 8, 4)")
                .bind(pid).bind(location_id)
                .execute(&pool).await.unwrap();
        }
        // order1 lines [A, B]; order2 lines [B, A]. Reservations are inserted
        // in line order so the unsorted SELECT returns them in opposite
        // orders for the two transactions.
        for (oid, lines) in [
            (order1, [product_a, product_b]),
            (order2, [product_b, product_a]),
        ] {
            sqlx::query("INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) VALUES ($1, $2, $3, 'race@example.com', 'USD', 40, 40, 'confirmed', 'paid', 'pending')")
                .bind(oid).bind(format!("FRACE-{oid}")).bind(customer_id)
                .execute(&pool).await.unwrap();
            for pid in lines {
                sqlx::query("INSERT INTO order_items (order_id, product_id, title, quantity, price, total) VALUES ($1, $2, 'Race item', 2, 10, 20)")
                    .bind(oid).bind(pid)
                    .execute(&pool).await.unwrap();
                sqlx::query("INSERT INTO stock_reservations (id, product_id, location_id, order_id, quantity, status, expires_at) VALUES ($1, $2, $3, $4, 2, 'committed', NOW() + INTERVAL '30 minutes')")
                    .bind(Uuid::new_v4()).bind(pid).bind(location_id).bind(oid)
                    .execute(&pool).await.unwrap();
            }
        }

        // Stage the overlap: hold level A's row, start order1's fulfilment
        // (its first line is A, so it parks on the hold), then order2's.
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM inventory_levels WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL FOR UPDATE")
            .bind(product_a).bind(location_id)
            .execute(&mut *hold).await.unwrap();
        let (s1, s2) = (state.clone(), state.clone());
        let f1 = tokio::spawn(async move {
            create_fulfillment(
                State(s1),
                Extension(admin()),
                rcommerce_api::admin_audit::AuditContext::default(),
                axum::extract::Path(order1),
                Json(CreateFulfillmentRequest {
                    carrier: "dhl".to_string(),
                    tracking_number: "1234567890".to_string(),
                }),
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let f2 = tokio::spawn(async move {
            create_fulfillment(
                State(s2),
                Extension(admin()),
                rcommerce_api::admin_audit::AuditContext::default(),
                axum::extract::Path(order2),
                Json(CreateFulfillmentRequest {
                    carrier: "dhl".to_string(),
                    tracking_number: "0987654321".to_string(),
                }),
            )
            .await
        });

        // Without the ORDER BY, order2 takes level B before parking on A:
        // detect that with a NOWAIT probe (55P03 = someone holds B). With the
        // ORDER BY both transactions queue on the same first product and B
        // stays free until the hold releases; the deadline then falls through.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            let probe = sqlx::query("SELECT id FROM inventory_levels WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL FOR UPDATE NOWAIT")
                .bind(product_b).bind(location_id)
                .execute(&pool).await;
            if matches!(&probe, Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("55P03"))
            {
                break;
            }
            if std::time::Instant::now() >= deadline || (f1.is_finished() && f2.is_finished()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        hold.commit().await.unwrap();

        let r1 = f1.await.unwrap();
        let r2 = f2.await.unwrap();
        assert!(
            r1.is_ok(),
            "fulfilment 1 deadlocked (iteration {iteration}): {r1:?}"
        );
        assert!(
            r2.is_ok(),
            "fulfilment 2 deadlocked (iteration {iteration}): {r2:?}"
        );
        assert_eq!(r1.unwrap().0, axum::http::StatusCode::CREATED);
        assert_eq!(r2.unwrap().0, axum::http::StatusCode::CREATED);
        // Both claims ended: reserved 0, available unchanged.
        assert_eq!(levels(&pool, product_a, location_id).await, (8, 0));
        assert_eq!(levels(&pool, product_b, location_id).await, (8, 0));
    }
}

/// Refund vs fulfilment on shared products, staged overlap (#124 review
/// Medium): the refund's legacy-fallback restock used to walk items in
/// created_at order and its reservation releases ran as a separate phase,
/// so a refund touching (hi, lo) opposed a fulfilment's sorted (lo, hi)
/// pass and deadlocked (40P01, 60/60 forced in review). The refund now
/// walks reservation AND legacy keys in ONE sorted pass.
///
/// Three scenarios: legacy items only, reservation-backed, and mixed
/// (reservation on hi + legacy line on lo — the case per-phase sorting
/// cannot fix). Staging: hold level hi's row; the refund starts first and
/// parks on hi (mutant) or takes lo then parks on hi (fixed); the
/// fulfilment starts second. pg_locks tuple-wait counts gate both arrivals
/// deterministically. Removing the merged sort reddens legacy + mixed;
/// removing the reservation read's ORDER BY as well reddens all three.
#[tokio::test]
async fn refund_races_fulfilment_shared_products_no_deadlock() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let mut payment_service = PaymentService::new("mock".to_string());
    payment_service.register_gateway("mock".to_string(), Box::new(MockPaymentGateway::new()));
    let state = test_app_state(pool.clone(), payment_service).await;

    // scenario: (reservation on hi?, reservation on lo?, legacy restock)
    for scenario in ["legacy", "reservation", "mixed"] {
        for iteration in 0..2 {
            let customer_id = Uuid::new_v4();
            let (mut lo, mut hi) = (Uuid::new_v4(), Uuid::new_v4());
            if lo > hi {
                std::mem::swap(&mut lo, &mut hi);
            }
            let refund_order = Uuid::new_v4();
            let fulfil_order = Uuid::new_v4();
            sqlx::query("INSERT INTO customers (id, email, first_name, last_name, currency) VALUES ($1, $2, 'Race', 'Buyer', 'USD')")
                .bind(customer_id)
                .bind(format!("rf-race-{customer_id}@example.com"))
                .execute(&pool).await.unwrap();
            // The legacy restock targets the DEFAULT location (first active
            // by created_at) — race on that one, creating it only if absent.
            let location_id: Uuid = match sqlx::query_scalar(
                "SELECT id FROM inventory_locations WHERE is_active = true ORDER BY created_at LIMIT 1",
            )
            .fetch_optional(&pool).await.unwrap()
            {
                Some(id) => id,
                None => {
                    let id = Uuid::new_v4();
                    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'RF Race WH', $2)")
                        .bind(id)
                        .bind(format!("RFR-{}", &id.to_string()[..8]))
                        .execute(&pool).await.unwrap();
                    id
                }
            };
            for pid in [lo, hi] {
                sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'RF Race', $2, 10, 10)")
                    .bind(pid).bind(format!("rf-race-{pid}"))
                    .execute(&pool).await.unwrap();
            }
            // Fulfilment order: items + committed reservations on lo and hi.
            sqlx::query("INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) VALUES ($1, $2, $3, 'rf@example.com', 'USD', 20, 20, 'confirmed', 'paid', 'pending')")
                .bind(fulfil_order).bind(format!("RFR-F-{fulfil_order}")).bind(customer_id)
                .execute(&pool).await.unwrap();
            // Refund order: items seeded hi FIRST (created_at order is the
            // unsorted legacy walk), fully refunded payment + refund record.
            sqlx::query("INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) VALUES ($1, $2, $3, 'rf@example.com', 'USD', 20, 20, 'confirmed', 'paid', 'pending')")
                .bind(refund_order).bind(format!("RFR-R-{refund_order}")).bind(customer_id)
                .execute(&pool).await.unwrap();
            for (oid, pids) in [(fulfil_order, [lo, hi]), (refund_order, [hi, lo])] {
                for (i, pid) in pids.into_iter().enumerate() {
                    sqlx::query("INSERT INTO order_items (order_id, product_id, title, quantity, price, total, pack_size, created_at) VALUES ($1, $2, 'RF item', 1, 10, 10, 1, NOW() - $3::interval)")
                        .bind(oid).bind(pid)
                        .bind(format!("{} seconds", 10 - i))
                        .execute(&pool).await.unwrap();
                }
            }
            let mut reserved = [1i32, 1i32]; // fulfilment claims on lo, hi
            let seed_res = |pid: Uuid, oid: Uuid| {
                let pool = pool.clone();
                async move {
                    sqlx::query("INSERT INTO stock_reservations (id, product_id, location_id, order_id, quantity, status, expires_at) VALUES ($1, $2, $3, $4, 1, 'committed', NOW() + INTERVAL '30 minutes')")
                        .bind(Uuid::new_v4()).bind(pid).bind(location_id).bind(oid)
                        .execute(&pool).await.unwrap();
                }
            };
            seed_res(lo, fulfil_order).await;
            seed_res(hi, fulfil_order).await;
            match scenario {
                "reservation" => {
                    seed_res(hi, refund_order).await;
                    seed_res(lo, refund_order).await;
                    reserved = [2, 2];
                }
                "mixed" => {
                    seed_res(hi, refund_order).await;
                    reserved = [1, 2];
                }
                _ => {}
            }
            for (pid, res) in [(lo, reserved[0]), (hi, reserved[1])] {
                sqlx::query("INSERT INTO inventory_levels (product_id, location_id, available_quantity, reserved_quantity) VALUES ($1, $2, 8, $3)")
                    .bind(pid).bind(location_id).bind(res)
                    .execute(&pool).await.unwrap();
            }
            let payment_id = Uuid::new_v4();
            sqlx::query("INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) VALUES ($1, $2, 20, 'USD', 'refunded', 'mock', $3)")
                .bind(payment_id).bind(refund_order).bind(format!("intent_rfr_{refund_order}"))
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO refunds (id, payment_id, order_id, amount, currency, reason, status, gateway_refund_id, settled_at, created_at, updated_at) VALUES ($1, $2, $3, 20, 'USD', 'race', 'refunded', $4, NOW(), NOW(), NOW())")
                .bind(Uuid::new_v4()).bind(payment_id).bind(refund_order).bind(format!("refund_rfr_{refund_order}"))
                .execute(&pool).await.unwrap();

            // Stage: hold level hi; refund first, fulfilment second.
            let mut hold = pool.begin().await.unwrap();
            sqlx::query("SELECT id FROM inventory_levels WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL FOR UPDATE")
                .bind(hi).bind(location_id)
                .execute(&mut *hold).await.unwrap();
            let svc = state.order_service.clone();
            let rf = tokio::spawn(async move { svc.reconcile_order_refund(refund_order).await });
            // Row-lock waits surface as transactionid ShareLock requests;
            // identify the waiters by their current inventory_levels query.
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
                "staging gate timed out: refund not queued on the held level row — the race below would not be forced"
            );
            let (s2, fo) = (state.clone(), fulfil_order);
            let ff = tokio::spawn(async move {
                create_fulfillment(
                    State(s2),
                    Extension(admin()),
                    rcommerce_api::admin_audit::AuditContext::default(),
                    axum::extract::Path(fo),
                    Json(CreateFulfillmentRequest {
                        carrier: "dhl".to_string(),
                        tracking_number: "1234567890".to_string(),
                    }),
                )
                .await
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while waits().await < 2 && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(
                waits().await >= 2,
                "staging gate timed out: fulfilment not queued behind the refund — the race below would not be forced"
            );
            hold.commit().await.unwrap();

            let rr = rf.await.unwrap();
            let fr = ff.await.unwrap();
            assert!(
                matches!(rr, Ok(true)),
                "refund deadlocked ({scenario} #{iteration}): {rr:?}"
            );
            assert!(
                fr.is_ok(),
                "fulfilment deadlocked ({scenario} #{iteration}): {fr:?}"
            );
            assert_eq!(fr.unwrap().0, axum::http::StatusCode::CREATED);
            // Restock +1 available per product, all claims ended.
            assert_eq!(
                levels(&pool, lo, location_id).await,
                (9, 0),
                "{scenario} #{iteration} lo"
            );
            assert_eq!(
                levels(&pool, hi, location_id).await,
                (9, 0),
                "{scenario} #{iteration} hi"
            );
        }
    }
}

/// #128 review: the within-PRODUCT sort order was unpinned — sorting the
/// refund's merged pass by product only, or with variant NULLs FIRST, passed
/// every suite but deadlocked 20/20 on same-product NULL+variant shapes in
/// review probes, because the old pins only used NULL-variant lines on
/// DIFFERENT products. Shape: refund = committed reservation on (P, NULL) +
/// legacy line (P, V), NULL item inserted first; fulfilment = reservations
/// on (P, V) and (P, NULL). The fixed pass takes V first (NULLs last,
/// matching every fulfilment ORDER BY); product-only and NULLs-first sorts
/// take NULL first and cycle with the fulfilment's sorted pass. Staging:
/// hold the NULL level row; refund first, fulfilment second; pg_locks wait
/// gates.
#[tokio::test]
async fn refund_races_fulfilment_same_product_null_variant_no_deadlock() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let mut payment_service = PaymentService::new("mock".to_string());
    payment_service.register_gateway("mock".to_string(), Box::new(MockPaymentGateway::new()));
    let state = test_app_state(pool.clone(), payment_service).await;

    for iteration in 0..2 {
        let customer_id = Uuid::new_v4();
        let product_id = Uuid::new_v4();
        let variant_id = Uuid::new_v4();
        let refund_order = Uuid::new_v4();
        let fulfil_order = Uuid::new_v4();
        sqlx::query("INSERT INTO customers (id, email, first_name, last_name, currency) VALUES ($1, $2, 'Race', 'Buyer', 'USD')")
            .bind(customer_id)
            .bind(format!("sp-race-{customer_id}@example.com"))
            .execute(&pool).await.unwrap();
        let location_id: Uuid = match sqlx::query_scalar(
            "SELECT id FROM inventory_locations WHERE is_active = true ORDER BY created_at LIMIT 1",
        )
        .fetch_optional(&pool)
        .await
        .unwrap()
        {
            Some(id) => id,
            None => {
                let id = Uuid::new_v4();
                sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'SP Race WH', $2)")
                    .bind(id)
                    .bind(format!("SPR-{}", &id.to_string()[..8]))
                    .execute(&pool).await.unwrap();
                id
            }
        };
        sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'SP Race', $2, 10, 10)")
            .bind(product_id).bind(format!("sp-race-{product_id}"))
            .execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO product_variants (id, product_id, title, price) VALUES ($1, $2, 'V', 10)",
        )
        .bind(variant_id)
        .bind(product_id)
        .execute(&pool)
        .await
        .unwrap();
        for oid in [fulfil_order, refund_order] {
            sqlx::query("INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) VALUES ($1, $2, $3, 'sp@example.com', 'USD', 20, 20, 'confirmed', 'paid', 'pending')")
                .bind(oid).bind(format!("SPR-{oid}")).bind(customer_id)
                .execute(&pool).await.unwrap();
        }
        // Refund items: NULL first (created_at order opposes the sorted pass).
        for (i, var) in [None, Some(variant_id)].into_iter().enumerate() {
            sqlx::query("INSERT INTO order_items (order_id, product_id, variant_id, title, quantity, price, total, pack_size, created_at) VALUES ($1, $2, $3, 'SP item', 1, 10, 10, 1, NOW() - $4::interval)")
                .bind(refund_order).bind(product_id).bind(var)
                .bind(format!("{} seconds", 10 - i))
                .execute(&pool).await.unwrap();
        }
        // Fulfil items: both keys.
        for var in [Some(variant_id), None] {
            sqlx::query("INSERT INTO order_items (order_id, product_id, variant_id, title, quantity, price, total, pack_size) VALUES ($1, $2, $3, 'SP item', 1, 10, 10, 1)")
                .bind(fulfil_order).bind(product_id).bind(var)
                .execute(&pool).await.unwrap();
        }
        // Refund: reservation on the NULL key ONLY (the V line is legacy).
        sqlx::query("INSERT INTO stock_reservations (id, product_id, variant_id, location_id, order_id, quantity, status, expires_at) VALUES ($1, $2, NULL, $3, $4, 1, 'committed', NOW() + INTERVAL '30 minutes')")
            .bind(Uuid::new_v4()).bind(product_id).bind(location_id).bind(refund_order)
            .execute(&pool).await.unwrap();
        // Fulfil: reservations on BOTH keys, V seeded first.
        for var in [Some(variant_id), None] {
            sqlx::query("INSERT INTO stock_reservations (id, product_id, variant_id, location_id, order_id, quantity, status, expires_at) VALUES ($1, $2, $3, $4, $5, 1, 'committed', NOW() + INTERVAL '30 minutes')")
                .bind(Uuid::new_v4()).bind(product_id).bind(var).bind(location_id).bind(fulfil_order)
                .execute(&pool).await.unwrap();
        }
        // Level rows: NULL key res 2 (refund + fulfil claims), V key res 1
        // (fulfil claim; the refund's V line is legacy, never reserved).
        for (var, res) in [(None, 2i32), (Some(variant_id), 1)] {
            sqlx::query("INSERT INTO inventory_levels (product_id, variant_id, location_id, available_quantity, reserved_quantity) VALUES ($1, $2, $3, 8, $4)")
                .bind(product_id).bind(var).bind(location_id).bind(res)
                .execute(&pool).await.unwrap();
        }
        let payment_id = Uuid::new_v4();
        sqlx::query("INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) VALUES ($1, $2, 20, 'USD', 'refunded', 'mock', $3)")
            .bind(payment_id).bind(refund_order).bind(format!("intent_spr_{refund_order}"))
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO refunds (id, payment_id, order_id, amount, currency, reason, status, gateway_refund_id, settled_at, created_at, updated_at) VALUES ($1, $2, $3, 20, 'USD', 'race', 'refunded', $4, NOW(), NOW(), NOW())")
            .bind(Uuid::new_v4()).bind(payment_id).bind(refund_order).bind(format!("refund_spr_{refund_order}"))
            .execute(&pool).await.unwrap();

        // Stage: hold the NULL level row (sorts LAST); refund first.
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM inventory_levels WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL FOR UPDATE")
            .bind(product_id).bind(location_id)
            .execute(&mut *hold).await.unwrap();
        let svc = state.order_service.clone();
        let rf = tokio::spawn(async move { svc.reconcile_order_refund(refund_order).await });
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
            "staging gate timed out: refund not queued on the held NULL row #{iteration}"
        );
        let (s2, fo) = (state.clone(), fulfil_order);
        let ff = tokio::spawn(async move {
            create_fulfillment(
                State(s2),
                Extension(admin()),
                rcommerce_api::admin_audit::AuditContext::default(),
                axum::extract::Path(fo),
                Json(CreateFulfillmentRequest {
                    carrier: "dhl".to_string(),
                    tracking_number: "1234567890".to_string(),
                }),
            )
            .await
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while waits().await < 2 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            waits().await >= 2,
            "staging gate timed out: fulfilment not queued behind the refund #{iteration}"
        );
        hold.commit().await.unwrap();

        let rr = rf.await.unwrap();
        let fr = ff.await.unwrap();
        assert!(
            matches!(rr, Ok(true)),
            "refund deadlocked (same-product #{iteration}): {rr:?}"
        );
        assert!(
            fr.is_ok(),
            "fulfilment deadlocked (same-product #{iteration}): {fr:?}"
        );
        assert_eq!(fr.unwrap().0, axum::http::StatusCode::CREATED);
        // Both keys: refund restocks its NULL claim (+1), fulfilment ends both
        // of its claims; reserved back to 0 everywhere.
        for (var, label) in [(None, "NULL"), (Some(variant_id), "V")] {
            let row: (i32, i32) = sqlx::query_as(
                "SELECT available_quantity, reserved_quantity FROM inventory_levels \
                 WHERE product_id = $1 AND location_id = $2 AND variant_id IS NOT DISTINCT FROM $3",
            )
            .bind(product_id)
            .bind(location_id)
            .bind(var)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(row, (9, 0), "same-product #{iteration} {label} key");
        }
    }
}
