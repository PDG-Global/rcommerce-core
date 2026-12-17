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

//! Enum binds: the unwired order/inventory repository and service methods
//! must bind their enums through `sqlx::Type` (database labels), not through
//! `format!("{:?}").to_lowercase()`. The string binds fail at runtime for
//! EVERY value: sqlx sends them as TEXT, and Postgres refuses to assign or
//! compare text against an enum column without a cast. Even with a cast, the
//! Debug spelling diverges from the label for multi-word variants (`OnHold`
//! → "onhold" vs "on_hold") and renamed ones (`Canceled` → "canceled" vs
//! "cancelled"). Every mutation back to a string bind was verified red.
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; skips gracefully without it
//! (fails in CI, see `rcommerce_core::skip_db_test`).

use async_trait::async_trait;
use chrono::{Duration, Utc};
use rcommerce_core::{
    inventory::{
        reservation::ReservationStatus, InventoryConfig, InventoryService, StockReservation,
    },
    order::{
        lifecycle::OrderEventDispatcher, FulfillmentStatus, Order, OrderFilter, OrderService,
        OrderStatus, PaymentStatus,
    },
    payment::{
        CreatePaymentRequest, Payment, PaymentGateway, PaymentMethod, PaymentSession,
        PaymentSessionStatus, PaymentStatus as GatewayPaymentStatus, Refund, WebhookEvent,
    },
    repository::{
        Database, InventoryRepository, OrderRepository, PostgresInventoryRepository,
        PostgresOrderRepository,
    },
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
            rcommerce_core::skip_db_test(format!("enum-bind tests: cannot connect to {url}: {e}"));
            return None;
        }
    };
    if let Err(e) = rcommerce_core::ensure_test_migrations(&pool).await {
        rcommerce_core::skip_db_test(format!("enum-bind tests: migration failed: {e}"));
        return None;
    }
    Some(pool)
}

/// A fresh customer per test, so filters scope to this run's rows even on a
/// reused scratch database.
async fn seed_customer(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO customers (id, email) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("enum-{id}@example.com"))
        .execute(pool)
        .await
        .unwrap();
    id
}

/// Seed one order with the given database labels.
async fn seed_order(
    pool: &PgPool,
    customer: Uuid,
    status: &str,
    payment: &str,
    fulfillment: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, \
         status, payment_status, fulfillment_status) \
         VALUES ($1, $2, $6, 'enum@example.com', 'USD', 20, 20, $3::order_status, $4::payment_status, $5::fulfillment_status)",
    )
    .bind(id)
    .bind(format!("ENUM-{id}"))
    .bind(status)
    .bind(payment)
    .bind(fulfillment)
    .bind(customer)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn labels(pool: &PgPool, id: Uuid) -> (String, String, String) {
    sqlx::query_as::<_, (String, String, String)>(
        "SELECT status::text, payment_status::text, fulfillment_status::text FROM orders WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn repo(pool: &PgPool) -> PostgresOrderRepository {
    PostgresOrderRepository::new(pool.clone())
}

struct UnusedGateway;

#[async_trait]
impl PaymentGateway for UnusedGateway {
    fn id(&self) -> &'static str {
        "unused"
    }
    fn name(&self) -> &'static str {
        "Unused Test Gateway"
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
    async fn refund_payment(&self, _id: &str, _a: Option<Decimal>, _r: &str) -> Result<Refund> {
        Err(Error::payment_error("unexpected refund"))
    }
    async fn get_payment(&self, _id: &str) -> Result<Payment> {
        Err(Error::payment_error("unexpected get"))
    }
    async fn handle_webhook(&self, _p: &[u8], _s: &str) -> Result<WebhookEvent> {
        Err(Error::payment_error("unexpected webhook"))
    }
}

fn service(pool: &PgPool) -> OrderService {
    OrderService::new(
        Database::new(pool.clone()),
        Box::new(UnusedGateway),
        InventoryService::new(Database::new(pool.clone()), InventoryConfig::default()),
        OrderEventDispatcher::new(),
    )
}

/// Gateway whose confirmation succeeds, for the process_payment pin (no
/// feature-gated mock needed).
struct SucceedingGateway;

#[async_trait]
impl PaymentGateway for SucceedingGateway {
    fn id(&self) -> &'static str {
        "mock"
    }
    fn name(&self) -> &'static str {
        "Succeeding Test Gateway"
    }
    async fn create_payment(&self, request: CreatePaymentRequest) -> Result<PaymentSession> {
        Ok(PaymentSession {
            id: format!("mock_{}", request.order_id),
            client_secret: "mock_secret".to_string(),
            status: PaymentSessionStatus::Open,
            amount: request.amount,
            currency: request.currency,
            customer_id: None,
        })
    }
    async fn confirm_payment(&self, payment_id: &str) -> Result<Payment> {
        Ok(Payment {
            id: payment_id.to_string(),
            gateway: "mock".to_string(),
            amount: Decimal::new(20, 0),
            currency: "USD".to_string(),
            status: GatewayPaymentStatus::Succeeded,
            order_id: Uuid::new_v4(),
            customer_id: None,
            payment_method: "card".to_string(),
            transaction_id: payment_id.to_string(),
            client_secret: None,
            card_brand: None,
            card_last_four: None,
            captured_at: Some(Utc::now()),
            created_at: Utc::now(),
        })
    }
    async fn capture_payment(&self, _id: &str, _a: Option<Decimal>) -> Result<Payment> {
        Err(Error::payment_error("unexpected capture"))
    }
    async fn refund_payment(&self, _id: &str, _a: Option<Decimal>, _r: &str) -> Result<Refund> {
        Err(Error::payment_error("unexpected refund"))
    }
    async fn get_payment(&self, _id: &str) -> Result<Payment> {
        Err(Error::payment_error("unexpected get"))
    }
    async fn handle_webhook(&self, _p: &[u8], _s: &str) -> Result<WebhookEvent> {
        Err(Error::payment_error("unexpected webhook"))
    }
}

fn repo_filter(
    customer: Uuid,
    status: Option<OrderStatus>,
) -> rcommerce_core::repository::OrderFilter {
    rcommerce_core::repository::OrderFilter {
        customer_id: Some(customer),
        status,
        payment_status: None,
        fulfillment_status: None,
        date_from: None,
        date_to: None,
        search: None,
    }
}

/// Repository list/count filters bind the database label: `OnHold` must
/// filter as 'on_hold', not the Debug spelling 'onhold'.
#[tokio::test]
async fn repo_list_and_count_filters_use_enum_labels() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let wanted = seed_order(&pool, customer, "on_hold", "authorized", "partial").await;
    let _other = seed_order(&pool, customer, "pending", "pending", "pending").await;

    let filter = repo_filter(customer, Some(OrderStatus::OnHold));
    let found = repo(&pool).list_orders(&filter).await.unwrap();
    assert!(
        found.iter().any(|o| o.id == wanted),
        "on_hold filter missed the order"
    );
    assert_eq!(repo(&pool).count_orders(&filter).await.unwrap(), 1);

    // Fulfillment and payment filters bind typed too (single-word labels).
    // count_orders applies the same shared filter plan as list (#104).
    let mut filter = repo_filter(customer, None);
    filter.fulfillment_status = Some(FulfillmentStatus::Partial);
    filter.payment_status = Some(PaymentStatus::Authorized);
    let found = repo(&pool).list_orders(&filter).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, wanted);
}

/// Repository create/update bind the enums: a multi-word status must land
/// as its database label, and the renamed Canceled as 'cancelled'.
#[tokio::test]
async fn repo_create_and_update_use_enum_labels() {
    let Some(pool) = pool().await else { return };
    let now = Utc::now();
    let mut order = Order {
        id: Uuid::new_v4(),
        order_number: format!("ENUMC-{}", Uuid::new_v4()),
        customer_id: None,
        customer_email: "enum@example.com".to_string(),
        billing_address_id: None,
        shipping_address_id: None,
        status: OrderStatus::OnHold,
        fulfillment_status: FulfillmentStatus::Partial,
        payment_status: PaymentStatus::Authorized,
        invoice_number: None,
        test: false,
        coupon_code: None,
        coupon_id: None,
        currency: "USD".to_string(),
        subtotal: Decimal::new(20, 0),
        tax_total: Decimal::ZERO,
        shipping_total: Decimal::ZERO,
        discount_total: Decimal::ZERO,
        total: Decimal::new(20, 0),
        notes: None,
        tags: None,
        metadata: serde_json::json!({}),
        created_at: now,
        updated_at: now,
        completed_at: None,
    };
    let created = repo(&pool).create_order(&order).await.unwrap();
    assert_eq!(
        labels(&pool, created.id).await,
        ("on_hold".into(), "authorized".into(), "partial".into())
    );

    order.status = OrderStatus::Canceled;
    repo(&pool).update_order(&order).await.unwrap();
    assert_eq!(labels(&pool, order.id).await.0, "cancelled");
}

/// Repository update_status binds the enum: OnHold and the renamed Canceled.
#[tokio::test]
async fn repo_update_status_uses_enum_labels() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let id = seed_order(&pool, customer, "pending", "pending", "pending").await;
    repo(&pool)
        .update_status(id, OrderStatus::OnHold)
        .await
        .unwrap();
    assert_eq!(labels(&pool, id).await.0, "on_hold");
    repo(&pool)
        .update_status(id, OrderStatus::Canceled)
        .await
        .unwrap();
    assert_eq!(labels(&pool, id).await.0, "cancelled");
}

/// Repository update_payment_status binds the enum (a string bind is
/// refused as text against the enum column).
#[tokio::test]
async fn repo_update_payment_status_uses_enum_labels() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let id = seed_order(&pool, customer, "confirmed", "pending", "pending").await;
    repo(&pool)
        .update_payment_status(id, PaymentStatus::Paid)
        .await
        .unwrap();
    assert_eq!(labels(&pool, id).await.1, "paid");
    repo(&pool)
        .update_payment_status(id, PaymentStatus::Refunded)
        .await
        .unwrap();
    assert_eq!(labels(&pool, id).await.1, "refunded");
}

/// Repository update_fulfillment_status binds the enum, including the
/// renamed Canceled -> 'cancelled'.
#[tokio::test]
async fn repo_update_fulfillment_status_uses_enum_labels() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let id = seed_order(&pool, customer, "confirmed", "paid", "pending").await;
    repo(&pool)
        .update_fulfillment_status(id, FulfillmentStatus::Partial)
        .await
        .unwrap();
    assert_eq!(labels(&pool, id).await.2, "partial");
    repo(&pool)
        .update_fulfillment_status(id, FulfillmentStatus::Canceled)
        .await
        .unwrap();
    assert_eq!(labels(&pool, id).await.2, "cancelled");
}

/// Service list_orders filter binds the lifecycle enum (whose Debug spelling
/// 'canceled' is not the Postgres 'cancelled'; OnHold is 'on_hold').
#[tokio::test]
async fn service_list_orders_filter_uses_enum_labels() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let wanted = seed_order(&pool, customer, "on_hold", "authorized", "partial").await;
    let _other = seed_order(&pool, customer, "pending", "pending", "pending").await;

    let filter = OrderFilter {
        customer_id: Some(customer),
        status: Some(OrderStatus::OnHold),
        ..Default::default()
    };
    let found = service(&pool).list_orders(filter).await.unwrap();
    assert!(found.iter().any(|o| o.id == wanted));

    let canceled = seed_order(&pool, customer, "cancelled", "pending", "pending").await;
    let filter = OrderFilter {
        customer_id: Some(customer),
        status: Some(OrderStatus::Canceled),
        ..Default::default()
    };
    let found = service(&pool).list_orders(filter).await.unwrap();
    assert!(found.iter().any(|o| o.id == canceled));
}

/// Service update_order_status binds the lifecycle enum: Canceled must land
/// as 'cancelled', not the Debug spelling.
#[tokio::test]
async fn service_update_status_uses_enum_labels() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let id = seed_order(&pool, customer, "confirmed", "paid", "pending").await;
    service(&pool)
        .update_order_status(id, OrderStatus::Canceled)
        .await
        .unwrap();
    assert_eq!(labels(&pool, id).await.0, "cancelled");
}

/// Service process_payment writes the resulting payment status through the
/// typed bind (a string bind is refused as text against the enum column).
#[tokio::test]
async fn service_process_payment_writes_payment_status() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let id = seed_order(&pool, customer, "pending", "pending", "pending").await;
    let svc = OrderService::new(
        Database::new(pool.clone()),
        Box::new(SucceedingGateway),
        InventoryService::new(Database::new(pool.clone()), InventoryConfig::default()),
        OrderEventDispatcher::new(),
    );
    let request = CreatePaymentRequest {
        amount: Decimal::new(20, 0),
        currency: "USD".to_string(),
        order_id: id,
        customer_id: None,
        customer_email: "enum@example.com".to_string(),
        payment_method: PaymentMethod::StripeElements,
        billing_address: None,
        payment_consent_id: None,
        merchant_initiated: None,
        metadata: serde_json::json!({}),
    };
    svc.process_payment(id, request).await.unwrap();
    let (status, payment, _) = labels(&pool, id).await;
    assert_eq!(payment, "paid");
    assert_eq!(status, "confirmed");
}

/// Inventory paths bind their enums: create_reservation, update_reservation_status
/// and record_movement (via adjust_stock). String binds are refused as text
/// against the enum columns; the typed binds write the right labels.
#[tokio::test]
async fn inventory_reservation_and_movement_paths_use_enum_labels() {
    let Some(pool) = pool().await else { return };
    let product_id = Uuid::new_v4();
    let location_id = Uuid::new_v4();
    sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'Enum Test', $2, 10, 10)")
        .bind(product_id)
        .bind(format!("enum-{product_id}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Enum WH', $2)")
        .bind(location_id)
        .bind(format!("ENM-{}", &location_id.to_string()[..8]))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO inventory_levels (product_id, location_id, available_quantity, reserved_quantity) VALUES ($1, $2, 10, 0)")
        .bind(product_id)
        .bind(location_id)
        .execute(&pool)
        .await
        .unwrap();

    let inv = PostgresInventoryRepository::new(pool.clone());

    // create_reservation binds ReservationStatus.
    let reservation = StockReservation::new(
        product_id,
        None,
        location_id,
        None,
        2,
        Utc::now() + Duration::minutes(30),
    );
    let created = inv.create_reservation(&reservation).await.unwrap();
    let stored: String =
        sqlx::query_scalar("SELECT status::text FROM stock_reservations WHERE id = $1")
            .bind(created.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, "active");

    // update_reservation_status binds ReservationStatus.
    inv.update_reservation_status(created.id, ReservationStatus::Committed)
        .await
        .unwrap();
    let stored: String =
        sqlx::query_scalar("SELECT status::text FROM stock_reservations WHERE id = $1")
            .bind(created.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, "committed");

    // adjust_stock records movements through record_movement (In/Out).
    inv.adjust_stock(product_id, location_id, 5, "enum test in")
        .await
        .unwrap();
    inv.adjust_stock(product_id, location_id, -2, "enum test out")
        .await
        .unwrap();
    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT movement_type::text FROM stock_movements WHERE product_id = $1 ORDER BY movement_type::text",
    )
    .bind(product_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(kinds, vec!["in".to_string(), "out".to_string()]);
}
