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

//! #132: `OrderService::list_orders` must honour EVERY field of
//! `order::OrderFilter` — the hand-rolled query used to apply only
//! customer_id and status, silently dropping payment_status,
//! fulfillment_status, the created_at range and order_number. These pins
//! drive the service (not the repository) against a real database so the
//! delegation cannot regress.
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; skips gracefully without it
//! (fails in CI, see `rcommerce_core::skip_db_test`).

use async_trait::async_trait;
use chrono::{Duration, Utc};
use rcommerce_core::{
    inventory::{InventoryConfig, InventoryService},
    order::{
        lifecycle::OrderEventDispatcher, FulfillmentStatus, OrderFilter, OrderService, OrderStatus,
        PaymentStatus,
    },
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

struct NullGateway;

#[async_trait]
impl PaymentGateway for NullGateway {
    fn id(&self) -> &'static str {
        "null"
    }

    fn name(&self) -> &'static str {
        "Null Gateway"
    }

    async fn create_payment(&self, _request: CreatePaymentRequest) -> Result<PaymentSession> {
        Err(Error::payment_error("list-filters test: no payment calls"))
    }

    async fn confirm_payment(&self, _payment_id: &str) -> Result<Payment> {
        Err(Error::payment_error("list-filters test: no payment calls"))
    }

    async fn capture_payment(
        &self,
        _payment_id: &str,
        _amount: Option<Decimal>,
    ) -> Result<Payment> {
        Err(Error::payment_error("list-filters test: no payment calls"))
    }

    async fn refund_payment(
        &self,
        _payment_id: &str,
        _amount: Option<Decimal>,
        _reason: &str,
    ) -> Result<Refund> {
        Err(Error::payment_error("list-filters test: no payment calls"))
    }

    async fn get_payment(&self, _payment_id: &str) -> Result<Payment> {
        Err(Error::payment_error("list-filters test: no payment calls"))
    }

    async fn handle_webhook(&self, _payload: &[u8], _signature: &str) -> Result<WebhookEvent> {
        Err(Error::payment_error("list-filters test: no payment calls"))
    }
}

fn test_db_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres@localhost:5432/rcommerce_scratch".to_string())
}

/// Three orders, distinct in every filtered field:
/// - A: confirmed/paid/pending,     number SVC132-A, alpha@example.com
/// - B: cancelled/refunded/shipped, number SVC132-B, beta@example.com
/// - C: on_hold/pending/pending,    number OTHER-C,  alpha@example.com
/// (timestamps: A now-2d, B now-1d, C now)
struct Seed {
    a: Uuid,
    b: Uuid,
    c: Uuid,
    customer_a: Uuid,
    customer_c: Uuid,
}

async fn setup() -> Option<(OrderService, Seed)> {
    let url = test_db_url();
    let pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
    {
        Ok(pool) => pool,
        Err(error) => {
            rcommerce_core::skip_db_test(format!(
                "service list-filter tests: cannot connect to {url}: {error}"
            ));
            return None;
        }
    };
    if let Err(error) = rcommerce_core::ensure_test_migrations(&pool).await {
        rcommerce_core::skip_db_test(format!(
            "service list-filter tests: migration failed: {error}"
        ));
        return None;
    }

    let seed = Seed {
        a: Uuid::new_v4(),
        b: Uuid::new_v4(),
        c: Uuid::new_v4(),
        customer_a: Uuid::new_v4(),
        customer_c: Uuid::new_v4(),
    };
    // orders.customer_id FKs customers — seed the three customer rows
    // (emails carry the id: the column is UNIQUE across runs).
    let customer_b = Uuid::new_v4();
    for (cid, email) in [
        (seed.customer_a, "alpha"),
        (customer_b, "beta"),
        (seed.customer_c, "alpha2"),
    ] {
        sqlx::query("INSERT INTO customers (id, email) VALUES ($1, $2)")
            .bind(cid)
            .bind(format!("{email}-{cid}@example.com"))
            .execute(&pool)
            .await
            .unwrap();
    }
    let insert = |id: Uuid,
                  number: String,
                  email: &'static str,
                  customer: Uuid,
                  status: &'static str,
                  payment: &'static str,
                  fulfillment: &'static str,
                  created: chrono::DateTime<Utc>| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status, created_at) VALUES ($1, $2, $3, $4, 'USD', 100, 100, $5::order_status, $6::payment_status, $7::fulfillment_status, $8)",
            )
            .bind(id)
            .bind(number)
            .bind(customer)
            .bind(email)
            .bind(status)
            .bind(payment)
            .bind(fulfillment)
            .bind(created)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    let now = Utc::now();
    insert(
        seed.a,
        format!("SVC132-A-{}", seed.a),
        "alpha@example.com",
        seed.customer_a,
        "confirmed",
        "paid",
        "pending",
        now - Duration::days(2),
    )
    .await;
    insert(
        seed.b,
        format!("SVC132-B-{}", seed.b),
        "beta@example.com",
        customer_b,
        "cancelled",
        "refunded",
        "shipped",
        now - Duration::days(1),
    )
    .await;
    insert(
        seed.c,
        format!("OTHER-C-{}", seed.c),
        "alpha@example.com",
        seed.customer_c,
        "on_hold",
        "pending",
        "pending",
        now,
    )
    .await;

    let service = OrderService::new(
        Database::new(pool.clone()),
        Box::new(NullGateway),
        InventoryService::new(Database::new(pool.clone()), InventoryConfig::default()),
        OrderEventDispatcher::new(),
    );
    Some((service, seed))
}

fn ids(orders: &[rcommerce_core::order::Order]) -> Vec<Uuid> {
    orders.iter().map(|o| o.id).collect()
}

#[tokio::test]
async fn service_list_honours_every_filter_field() {
    let Some((service, seed)) = setup().await else {
        return;
    };

    // payment_status: only A is paid.
    let got = service
        .list_orders(OrderFilter {
            payment_status: Some(PaymentStatus::Paid),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(ids(&got).contains(&seed.a), "paid filter must find A");
    assert!(
        !ids(&got).contains(&seed.b),
        "paid filter must drop B (refunded)"
    );
    assert!(
        !ids(&got).contains(&seed.c),
        "paid filter must drop C (pending)"
    );

    // fulfillment_status: only B is shipped.
    let got = service
        .list_orders(OrderFilter {
            fulfillment_status: Some(FulfillmentStatus::Shipped),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(ids(&got).contains(&seed.b), "shipped filter finds B");
    assert!(!ids(&got).contains(&seed.a) && !ids(&got).contains(&seed.c));

    // created range: after B's day only C (A, B older).
    let got = service
        .list_orders(OrderFilter {
            created_after: Some(Utc::now() - Duration::hours(12)),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(ids(&got).contains(&seed.c), "range must find C");
    assert!(!ids(&got).contains(&seed.a), "range must drop A");
    assert!(!ids(&got).contains(&seed.b), "range must drop B");

    // order_number substring (service maps it to the repository search):
    // "SVC132" finds A and B, not C.
    let got = service
        .list_orders(OrderFilter {
            order_number: Some("SVC132".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(ids(&got).contains(&seed.a) && ids(&got).contains(&seed.b));
    assert!(!ids(&got).contains(&seed.c));

    // The previously-working fields still hold: status + customer_id.
    let got = service
        .list_orders(OrderFilter {
            status: Some(OrderStatus::OnHold),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(ids(&got).contains(&seed.c), "on_hold filter finds C");
    assert!(!ids(&got).contains(&seed.a) && !ids(&got).contains(&seed.b));

    let got = service
        .list_orders(OrderFilter {
            customer_id: Some(seed.customer_a),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        ids(&got),
        vec![seed.a],
        "customer filter isolates A (customer ids are unique per run)"
    );
}
