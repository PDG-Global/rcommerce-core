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

//! Regression: the customers and addresses tables allow NULL
//! first_name/last_name (imports, nameless signups), but the `Customer` and
//! `Address` models require `String`. A single NULL-name row used to fail the
//! row decode and 500 every read — the admin customers list included
//! (GET /api/v1/customers). Reads now COALESCE the two name columns to ''.
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; in CI a missing database is a
//! failure, not a skip (rcommerce_core::skip_db_test).

use sqlx::PgPool;
use uuid::Uuid;

use rcommerce_core::repository::postgres::customer_repository::PostgresCustomerRepository;
use rcommerce_core::repository::postgres::PostgresDb;
use rcommerce_core::repository::traits::CustomerRepositoryTrait;

fn test_database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres@localhost:5432/rcommerce_scratch".to_string())
}

async fn test_pool() -> Option<PgPool> {
    let url = test_database_url();
    let pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
    {
        Ok(pool) => pool,
        Err(e) => {
            rcommerce_core::skip_db_test(format!("cannot connect to {url}: {e}"));
            return None;
        }
    };
    if let Err(e) = rcommerce_core::ensure_test_migrations(&pool).await {
        rcommerce_core::skip_db_test(format!("migration failed: {e}"));
        return None;
    }
    Some(pool)
}

/// Insert a customer with NULL names straight into the table (bypassing the
/// repository create, which never writes NULL), then list: the decode must
/// succeed and the row must come back with empty names, not a 500-class
/// error.
#[tokio::test]
async fn list_customers_survives_null_names() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let id = Uuid::new_v4();
    let email = format!("null-name-{id}@example.com");
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency) \
         VALUES ($1, $2, NULL, NULL, 'USD')",
    )
    .bind(id)
    .bind(&email)
    .execute(&pool)
    .await
    .expect("insert NULL-name customer");

    let repo = PostgresCustomerRepository::new(PostgresDb::new(pool.clone()));
    let customers = repo
        .list()
        .await
        .expect("list must not fail on a NULL-name customer");
    let row = customers
        .iter()
        .find(|c| c.id == id)
        .expect("inserted customer appears in the list");
    assert_eq!(row.first_name, "");
    assert_eq!(row.last_name, "");

    // find_by_email and find_by_id take the same decode path.
    let by_email = repo
        .find_by_email(&email)
        .await
        .expect("find_by_email must not fail on a NULL-name customer")
        .expect("found");
    assert_eq!(by_email.first_name, "");

    sqlx::query("DELETE FROM customers WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

/// Same treatment on the address read path (addresses.first_name/last_name
/// are nullable too): a NULL-name address must list/decode cleanly.
#[tokio::test]
async fn list_addresses_survives_null_names() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let customer_id = Uuid::new_v4();
    let email = format!("null-addr-{customer_id}@example.com");
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency) \
         VALUES ($1, $2, 'Addr', 'Owner', 'USD')",
    )
    .bind(customer_id)
    .bind(&email)
    .execute(&pool)
    .await
    .expect("insert customer");
    let address_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO addresses (id, customer_id, first_name, last_name, address1, city, country, zip) \
         VALUES ($1, $2, NULL, NULL, '1 Main St', 'Town', 'HK', '0000')",
    )
    .bind(address_id)
    .bind(customer_id)
    .execute(&pool)
    .await
    .expect("insert NULL-name address");

    let repo = PostgresCustomerRepository::new(PostgresDb::new(pool.clone()));
    let addresses = repo
        .find_addresses(customer_id)
        .await
        .expect("address list must not fail on a NULL-name address");
    let row = addresses
        .iter()
        .find(|a| a.id == address_id)
        .expect("inserted address appears");
    assert_eq!(row.first_name, "");
    assert_eq!(row.last_name, "");

    sqlx::query("DELETE FROM customers WHERE id = $1")
        .bind(customer_id)
        .execute(&pool)
        .await
        .expect("cleanup (addresses cascade)");
}

/// The address write paths decode their own `RETURNING` row: create and
/// update an address through the repository and both must succeed (a bogus
/// column in the RETURNING list fails every create/update, which read-only
/// tests never see).
#[tokio::test]
async fn create_and_update_address_round_trip() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let customer_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency) \
         VALUES ($1, $2, 'Addr', 'Owner', 'USD')",
    )
    .bind(customer_id)
    .bind(format!("addr-rw-{customer_id}@example.com"))
    .execute(&pool)
    .await
    .expect("insert customer");

    let repo = PostgresCustomerRepository::new(PostgresDb::new(pool.clone()));
    let new_address = rcommerce_core::models::Address {
        id: Uuid::nil(),
        customer_id,
        first_name: "Ada".to_string(),
        last_name: "Lovelace".to_string(),
        company: None,
        phone: None,
        address1: "12 Analytical Way".to_string(),
        address2: None,
        city: "London".to_string(),
        state: None,
        country: "GB".to_string(),
        zip: "EC1".to_string(),
        is_default_shipping: false,
        is_default_billing: false,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    let created = repo
        .create_address(customer_id, new_address)
        .await
        .expect("create_address must succeed (INSERT ... RETURNING)");
    assert_eq!(created.first_name, "Ada");

    let mut edited = created.clone();
    edited.address1 = "13 Analytical Way".to_string();
    let updated = repo
        .update_address(customer_id, edited)
        .await
        .expect("update_address must succeed (UPDATE ... RETURNING)");
    assert_eq!(updated.address1, "13 Analytical Way");

    sqlx::query("DELETE FROM customers WHERE id = $1")
        .bind(customer_id)
        .execute(&pool)
        .await
        .expect("cleanup (addresses cascade)");
}

/// Order creation resolves the saved shipping/billing address through
/// `OrderService`: a nameless saved address must not fail the decode (it
/// used to fail order creation with the same NULL-name decode error).
#[tokio::test]
async fn create_order_from_nameless_address() {
    use rcommerce_core::inventory::{InventoryConfig, InventoryService};
    use rcommerce_core::order::lifecycle::OrderEventDispatcher;
    use rcommerce_core::order::service::OrderService;
    use rcommerce_core::order::CreateOrderRequest;
    use rcommerce_core::payment::gateways::stripe::StripeGateway;
    use rcommerce_core::repository::Database;

    let Some(pool) = test_pool().await else {
        return;
    };
    let customer_id = Uuid::new_v4();
    let email = format!("null-addr-order-{customer_id}@example.com");
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency) \
         VALUES ($1, $2, 'Order', 'Owner', 'USD')",
    )
    .bind(customer_id)
    .bind(&email)
    .execute(&pool)
    .await
    .expect("insert customer");
    let address_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO addresses (id, customer_id, first_name, last_name, address1, city, country, zip) \
         VALUES ($1, $2, NULL, NULL, '1 Main St', 'Town', 'HK', '0000')",
    )
    .bind(address_id)
    .bind(customer_id)
    .execute(&pool)
    .await
    .expect("insert NULL-name address");

    let db = Database::new(pool.clone());
    let order_service = OrderService::new(
        db,
        Box::new(StripeGateway::new(
            "sk_test_dummy".to_string(),
            "whsec_dummy".to_string(),
        )),
        InventoryService::new(
            rcommerce_core::repository::Database::new(pool.clone()),
            InventoryConfig::default(),
        ),
        OrderEventDispatcher::new(),
    );
    let order = order_service
        .create_order(CreateOrderRequest {
            customer_id: Some(customer_id),
            customer_email: email.clone(),
            billing_address_id: Some(address_id),
            shipping_address_id: Some(address_id),
            billing_address: None,
            shipping_address: None,
            items: vec![],
            currency: "USD".to_string(),
            subtotal: rust_decimal::Decimal::ZERO,
            tax_total: rust_decimal::Decimal::ZERO,
            shipping_total: rust_decimal::Decimal::ZERO,
            discount_total: rust_decimal::Decimal::ZERO,
            total: rust_decimal::Decimal::ZERO,
            notes: None,
            tags: None,
            metadata: serde_json::Value::Null,
            coupon_code: None,
            coupon_id: None,
            test: true,
        })
        .await
        .expect("order creation must not fail on a NULL-name saved address");
    assert_eq!(order.shipping_address_id, Some(address_id));
    assert_eq!(order.billing_address_id, Some(address_id));

    sqlx::query("DELETE FROM customers WHERE id = $1")
        .bind(customer_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}
