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

//! Enum labels (#106): every label of the `order_status` / `payment_status`
//! / `fulfillment_status` Postgres enums must be bindable AND decodable
//! through every sqlx enum that maps the type, in both directions across
//! the two Order structs.
//!
//! Migration 029 adds `shipped`/`delivered` to order_status (the lifecycle
//! state machine already uses them: Processing -> Shipped -> Delivered ->
//! Completed) and `partially_refunded` to payment_status. The models enums
//! gain the same variants so a row written through the repository/lifecycle
//! surface stays readable through the models-based API surfaces, and vice
//! versa. `order::PaymentStatus` gains `Cancelled`: the API's payment
//! cancellation already writes payment_status='cancelled', which the
//! repository surface could not decode before (pre-existing).
//!
//! The `*_idx` guards are exhaustive matches: adding a variant to either
//! primary enum without extending its round-trip array is a compile error.
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; skips gracefully without it
//! (fails in CI, see `rcommerce_core::skip_db_test`).

use rcommerce_core::{
    models::{
        FulfillmentStatus as ModelsFulfillmentStatus, Order as ModelsOrder,
        OrderStatus as ModelsOrderStatus, PaymentStatus as ModelsPaymentStatus,
    },
    order::{FulfillmentStatus, OrderStatus, PaymentStatus},
    repository::{OrderRepository, PostgresOrderRepository},
};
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
            rcommerce_core::skip_db_test(format!("enum-label tests: cannot connect to {url}: {e}"));
            return None;
        }
    };
    if let Err(e) = rcommerce_core::ensure_test_migrations(&pool).await {
        rcommerce_core::skip_db_test(format!("enum-label tests: migration failed: {e}"));
        return None;
    }
    Some(pool)
}

/// A fresh customer per test, so reads scope to this run's rows even on a
/// reused scratch database.
async fn seed_customer(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO customers (id, email) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("enumlabel-{id}@example.com"))
        .execute(pool)
        .await
        .unwrap();
    id
}

/// Seed one order in the base state; each test moves it via the path it pins.
async fn seed_order(pool: &PgPool, customer: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, \
         status, payment_status, fulfillment_status) \
         VALUES ($1, $2, $3, 'enumlabel@example.com', 'USD', 20, 20, \
         'pending'::order_status, 'pending'::payment_status, 'pending'::fulfillment_status)",
    )
    .bind(id)
    .bind(format!("ENUMLABEL-{id}"))
    .bind(customer)
    .execute(pool)
    .await
    .unwrap();
    id
}

fn repo(pool: &PgPool) -> PostgresOrderRepository {
    PostgresOrderRepository::new(pool.clone())
}

async fn labels(pool: &PgPool, id: Uuid) -> (String, String) {
    sqlx::query_as::<_, (String, String)>(
        "SELECT status::text, payment_status::text FROM orders WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn fulfillment_label(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT fulfillment_status::text FROM orders WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn fulfillment_idx(s: FulfillmentStatus) -> usize {
    match s {
        FulfillmentStatus::Pending => 0,
        FulfillmentStatus::Processing => 1,
        FulfillmentStatus::Partial => 2,
        FulfillmentStatus::Shipped => 3,
        FulfillmentStatus::Delivered => 4,
        FulfillmentStatus::Canceled => 5,
        FulfillmentStatus::Returned => 6,
    }
}

const FULFILLMENT_ALL: [FulfillmentStatus; 7] = [
    FulfillmentStatus::Pending,
    FulfillmentStatus::Processing,
    FulfillmentStatus::Partial,
    FulfillmentStatus::Shipped,
    FulfillmentStatus::Delivered,
    FulfillmentStatus::Canceled,
    FulfillmentStatus::Returned,
];

const MODELS_FULFILLMENT_ALL: [ModelsFulfillmentStatus; 7] = [
    ModelsFulfillmentStatus::Pending,
    ModelsFulfillmentStatus::Processing,
    ModelsFulfillmentStatus::Partial,
    ModelsFulfillmentStatus::Shipped,
    ModelsFulfillmentStatus::Delivered,
    ModelsFulfillmentStatus::Cancelled,
    ModelsFulfillmentStatus::Returned,
];

const FULFILLMENT_LABELS: [&str; 7] = [
    "pending",
    "processing",
    "partial",
    "shipped",
    "delivered",
    "cancelled",
    "returned",
];

/// The admin order route's column list (rcommerce-api routes/order.rs
/// ORDER_COLUMNS): the production decode shape for models::Order.
const MODELS_ORDER_COLUMNS: &str = "id, order_number, customer_id, customer_email, currency::text AS currency_text, order_type, subtotal, tax_total, shipping_total, discount_total, total, status, payment_status, fulfillment_status, shipping_address_id, billing_address_id, payment_method, shipping_method, notes, tags, draft, subscription_id, billing_cycle, coupon_code, coupon_id, ip_address, user_agent, metadata, shipping_address, billing_address, created_at, updated_at, completed_at, cancelled_at";

async fn models_order(pool: &PgPool, id: Uuid) -> ModelsOrder {
    let sql = format!("SELECT {MODELS_ORDER_COLUMNS} FROM orders WHERE id = $1");
    sqlx::query_as::<_, ModelsOrder>(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn lifecycle_idx(s: OrderStatus) -> usize {
    match s {
        OrderStatus::Pending => 0,
        OrderStatus::Confirmed => 1,
        OrderStatus::Processing => 2,
        OrderStatus::OnHold => 3,
        OrderStatus::Shipped => 4,
        OrderStatus::Delivered => 5,
        OrderStatus::Completed => 6,
        OrderStatus::Canceled => 7,
        OrderStatus::Refunded => 8,
    }
}

fn payment_idx(s: PaymentStatus) -> usize {
    match s {
        PaymentStatus::Pending => 0,
        PaymentStatus::Authorized => 1,
        PaymentStatus::Paid => 2,
        PaymentStatus::Failed => 3,
        PaymentStatus::Cancelled => 4,
        PaymentStatus::Refunded => 5,
        PaymentStatus::PartiallyRefunded => 6,
    }
}

const LIFECYCLE_ALL: [OrderStatus; 9] = [
    OrderStatus::Pending,
    OrderStatus::Confirmed,
    OrderStatus::Processing,
    OrderStatus::OnHold,
    OrderStatus::Shipped,
    OrderStatus::Delivered,
    OrderStatus::Completed,
    OrderStatus::Canceled,
    OrderStatus::Refunded,
];

const LIFECYCLE_LABELS: [&str; 9] = [
    "pending",
    "confirmed",
    "processing",
    "on_hold",
    "shipped",
    "delivered",
    "completed",
    "cancelled",
    "refunded",
];

const PAYMENT_ALL: [PaymentStatus; 7] = [
    PaymentStatus::Pending,
    PaymentStatus::Authorized,
    PaymentStatus::Paid,
    PaymentStatus::Failed,
    PaymentStatus::Cancelled,
    PaymentStatus::Refunded,
    PaymentStatus::PartiallyRefunded,
];

const PAYMENT_LABELS: [&str; 7] = [
    "pending",
    "authorized",
    "paid",
    "failed",
    "cancelled",
    "refunded",
    "partially_refunded",
];

const MODELS_ORDER_ALL: [ModelsOrderStatus; 9] = [
    ModelsOrderStatus::Pending,
    ModelsOrderStatus::Confirmed,
    ModelsOrderStatus::Processing,
    ModelsOrderStatus::OnHold,
    ModelsOrderStatus::Shipped,
    ModelsOrderStatus::Delivered,
    ModelsOrderStatus::Completed,
    ModelsOrderStatus::Cancelled,
    ModelsOrderStatus::Refunded,
];

const MODELS_PAYMENT_ALL: [ModelsPaymentStatus; 7] = [
    ModelsPaymentStatus::Pending,
    ModelsPaymentStatus::Authorized,
    ModelsPaymentStatus::Paid,
    ModelsPaymentStatus::Failed,
    ModelsPaymentStatus::Cancelled,
    ModelsPaymentStatus::Refunded,
    ModelsPaymentStatus::PartiallyRefunded,
];

/// Every lifecycle variant binds through the real repository update path
/// and decodes back from RETURNING * and from a fresh read. Removing any
/// ADD VALUE from migration 029 reddens Shipped/Delivered on a fresh DB.
#[tokio::test]
async fn lifecycle_order_status_round_trip_all_variants() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    for (i, s) in LIFECYCLE_ALL.iter().enumerate() {
        assert_eq!(
            lifecycle_idx(*s),
            i,
            "round-trip array covers every variant"
        );
        let id = seed_order(&pool, customer).await;
        let updated = repo(&pool).update_status(id, *s).await.unwrap();
        assert_eq!(updated.status, *s, "RETURNING * decode for {s:?}");
        let fetched = repo(&pool).find_by_id(id).await.unwrap().unwrap();
        assert_eq!(fetched.status, *s, "fresh read decode for {s:?}");
        assert_eq!(labels(&pool, id).await.0, LIFECYCLE_LABELS[i]);
        assert_eq!(
            s.as_label(),
            LIFECYCLE_LABELS[i],
            "as_label drift for {s:?}"
        );
    }
}

/// Every order::PaymentStatus variant binds through the real repository
/// update path and decodes back. PartiallyRefunded needs migration 029;
/// Cancelled decodes a label the API cancellation route already writes.
#[tokio::test]
async fn order_payment_status_round_trip_all_variants() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    for (i, s) in PAYMENT_ALL.iter().enumerate() {
        assert_eq!(payment_idx(*s), i, "round-trip array covers every variant");
        let id = seed_order(&pool, customer).await;
        repo(&pool).update_payment_status(id, *s).await.unwrap();
        let fetched = repo(&pool).find_by_id(id).await.unwrap().unwrap();
        assert_eq!(fetched.payment_status, *s, "fresh read decode for {s:?}");
        assert_eq!(labels(&pool, id).await.1, PAYMENT_LABELS[i]);
        assert_eq!(s.as_label(), PAYMENT_LABELS[i], "as_label drift for {s:?}");
    }
}

/// Every models::OrderStatus variant binds typed and decodes through the
/// admin route's models::Order shape. Shipped/Delivered need migration 029.
#[tokio::test]
async fn models_order_status_round_trip_all_variants() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    for (i, s) in MODELS_ORDER_ALL.iter().enumerate() {
        let id = seed_order(&pool, customer).await;
        sqlx::query("UPDATE orders SET status = $1 WHERE id = $2")
            .bind(*s)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let decoded = models_order(&pool, id).await;
        assert_eq!(
            std::mem::discriminant(&decoded.status),
            std::mem::discriminant(s),
            "models decode for {s:?}"
        );
        assert_eq!(labels(&pool, id).await.0, LIFECYCLE_LABELS[i]);
        assert_eq!(
            s.as_label(),
            LIFECYCLE_LABELS[i],
            "as_label drift for {s:?}"
        );
    }
}

/// Every models::PaymentStatus variant binds typed and decodes through the
/// admin route's models::Order shape. PartiallyRefunded needs migration 029.
#[tokio::test]
async fn models_payment_status_round_trip_all_variants() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    for (i, s) in MODELS_PAYMENT_ALL.iter().enumerate() {
        let id = seed_order(&pool, customer).await;
        sqlx::query("UPDATE orders SET payment_status = $1 WHERE id = $2")
            .bind(*s)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let decoded = models_order(&pool, id).await;
        assert_eq!(
            std::mem::discriminant(&decoded.payment_status),
            std::mem::discriminant(s),
            "models decode for {s:?}"
        );
        assert_eq!(labels(&pool, id).await.1, PAYMENT_LABELS[i]);
        assert_eq!(s.as_label(), PAYMENT_LABELS[i], "as_label drift for {s:?}");
    }
}

/// Every lifecycle FulfillmentStatus variant binds through the real
/// repository update path and decodes back from a fresh read. `Canceled`
/// renames to the British `cancelled` label — the two `cancelled` arms
/// had no round-trip pin before this test: an as_label drift on either
/// survived every existing check.
#[tokio::test]
async fn lifecycle_fulfillment_status_round_trip_all_variants() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    for (i, s) in FULFILLMENT_ALL.iter().enumerate() {
        assert_eq!(
            fulfillment_idx(*s),
            i,
            "round-trip array covers every variant"
        );
        let id = seed_order(&pool, customer).await;
        repo(&pool).update_fulfillment_status(id, *s).await.unwrap();
        let fetched = repo(&pool).find_by_id(id).await.unwrap().unwrap();
        assert_eq!(
            fetched.fulfillment_status, *s,
            "fresh read decode for {s:?}"
        );
        assert_eq!(fulfillment_label(&pool, id).await, FULFILLMENT_LABELS[i]);
        assert_eq!(
            s.as_label(),
            FULFILLMENT_LABELS[i],
            "as_label drift for {s:?}"
        );
    }
    // The rename trap, cross-surface: a lifecycle Canceled write decodes
    // as models Cancelled on the admin read path.
    let id = seed_order(&pool, customer).await;
    repo(&pool)
        .update_fulfillment_status(id, FulfillmentStatus::Canceled)
        .await
        .unwrap();
    assert!(matches!(
        models_order(&pool, id).await.fulfillment_status,
        ModelsFulfillmentStatus::Cancelled
    ));
}

/// Every models::FulfillmentStatus variant binds typed and decodes through
/// the admin route's models::Order shape; as_label equals the database
/// label for every arm, including `cancelled`.
#[tokio::test]
async fn models_fulfillment_status_round_trip_all_variants() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    for (i, s) in MODELS_FULFILLMENT_ALL.iter().enumerate() {
        let id = seed_order(&pool, customer).await;
        sqlx::query("UPDATE orders SET fulfillment_status = $1 WHERE id = $2")
            .bind(*s)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let decoded = models_order(&pool, id).await;
        assert_eq!(
            std::mem::discriminant(&decoded.fulfillment_status),
            std::mem::discriminant(s),
            "models decode for {s:?}"
        );
        assert_eq!(fulfillment_label(&pool, id).await, FULFILLMENT_LABELS[i]);
        assert_eq!(
            s.as_label(),
            FULFILLMENT_LABELS[i],
            "as_label drift for {s:?}"
        );
    }
}

/// A row written through one surface must stay readable through the other:
/// lifecycle writes decode as models, models writes decode as lifecycle,
/// and the lifecycle filter finds a models-written row. Dropping the new
/// variants from either models enum reddens this on the decode.
#[tokio::test]
async fn cross_surface_decode_and_filter() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;

    // Lifecycle write -> models decode (the admin read path).
    let id = seed_order(&pool, customer).await;
    repo(&pool)
        .update_status(id, OrderStatus::Shipped)
        .await
        .unwrap();
    assert!(matches!(
        models_order(&pool, id).await.status,
        ModelsOrderStatus::Shipped
    ));
    repo(&pool)
        .update_status(id, OrderStatus::Delivered)
        .await
        .unwrap();
    assert!(matches!(
        models_order(&pool, id).await.status,
        ModelsOrderStatus::Delivered
    ));
    repo(&pool)
        .update_payment_status(id, PaymentStatus::PartiallyRefunded)
        .await
        .unwrap();
    assert!(matches!(
        models_order(&pool, id).await.payment_status,
        ModelsPaymentStatus::PartiallyRefunded
    ));

    // Models write -> repository decode (the library read path), including
    // the 'cancelled' label the API payment-cancellation route writes.
    let id2 = seed_order(&pool, customer).await;
    sqlx::query("UPDATE orders SET status = $1, payment_status = $2 WHERE id = $3")
        .bind(ModelsOrderStatus::Shipped)
        .bind(ModelsPaymentStatus::Cancelled)
        .bind(id2)
        .execute(&pool)
        .await
        .unwrap();
    let fetched = repo(&pool).find_by_id(id2).await.unwrap().unwrap();
    assert_eq!(fetched.status, OrderStatus::Shipped);
    assert_eq!(fetched.payment_status, PaymentStatus::Cancelled);

    // The lifecycle filter binds the same labels: it finds the models-written
    // row, and count agrees with list.
    let filter = rcommerce_core::repository::OrderFilter {
        customer_id: Some(customer),
        status: Some(OrderStatus::Shipped),
        ..Default::default()
    };
    let listed = repo(&pool).list_orders(&filter).await.unwrap();
    assert!(listed.iter().any(|o| o.id == id2));
    assert_eq!(
        repo(&pool).count_orders(&filter).await.unwrap() as usize,
        listed.len()
    );
}

/// The enums carry exactly the expected labels in order: 029 appends the
/// new values, and fulfillment_status keeps its own shipped/delivered
/// (a distinct type that coexists with order_status).
#[tokio::test]
async fn pg_enum_labels_exact() {
    let Some(pool) = pool().await else { return };
    let rows = sqlx::query_as::<_, (String, String)>(
        "SELECT t.typname, e.enumlabel \
         FROM pg_type t JOIN pg_enum e ON e.enumtypid = t.oid \
         WHERE t.typname IN ('order_status', 'payment_status', 'fulfillment_status') \
         ORDER BY t.typname, e.enumsortorder",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let labels_of = |name: &str| -> Vec<String> {
        rows.iter()
            .filter(|(t, _)| t == name)
            .map(|(_, l)| l.clone())
            .collect()
    };
    assert_eq!(
        labels_of("order_status"),
        [
            "pending",
            "confirmed",
            "processing",
            "on_hold",
            "completed",
            "cancelled",
            "refunded",
            "shipped",
            "delivered"
        ]
    );
    assert_eq!(
        labels_of("payment_status"),
        [
            "pending",
            "authorized",
            "paid",
            "failed",
            "cancelled",
            "refunded",
            "partially_refunded"
        ]
    );
    assert_eq!(
        labels_of("fulfillment_status"),
        [
            "pending",
            "processing",
            "partial",
            "shipped",
            "delivered",
            "cancelled",
            "returned"
        ]
    );
}
