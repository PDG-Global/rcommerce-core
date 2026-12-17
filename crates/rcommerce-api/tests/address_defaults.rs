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

//! Address defaults are atomic: claiming a default (shipping or billing)
//! clears the flag on the customer's OTHER addresses in the SAME
//! transaction, so there is never more than one default per kind.
//!
//! Before this fix the storefront had to make two calls (clear the old
//! default, then set the new one); a failure or a race between them left
//! two defaults or none.
//!
//! Pins:
//! - a second default-shipping create clears the first (exactly one)
//! - billing and shipping defaults are independent
//! - update-to-default clears the others; un-defaulting promotes nobody
//! - non-default writes leave the existing default alone
//! - two CONCURRENT default creates leave exactly one default
//! - another customer's defaults are untouched
//! - HTTP acceptance: POST /customers/me/addresses twice with
//!   is_default_shipping=true, then PUT the first back to default
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; in CI a missing database is a
//! failure, not a skip (rcommerce_core::skip_db_test).

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use rcommerce_api::middleware::{auth_middleware, client_ip_middleware, optional_auth_middleware};
use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::config::RateLimitConfig;
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::models::Address;
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::payment::agnostic::PaymentService;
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

async fn seed_customer(pool: &PgPool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO customers (email, first_name, last_name, currency) \
         VALUES ($1, 'Addr', 'Tester', 'USD') RETURNING id",
    )
    .bind(format!("addr-{}@example.com", Uuid::new_v4()))
    .fetch_one(pool)
    .await
    .unwrap()
}

fn addr(customer_id: Uuid, shipping: bool, billing: bool) -> Address {
    Address {
        id: Uuid::new_v4(),
        customer_id,
        first_name: "Addr".into(),
        last_name: "Tester".into(),
        company: None,
        phone: Some("+15550001111".into()),
        address1: "1 Test St".into(),
        address2: None,
        city: "Test City".into(),
        state: None,
        country: "US".into(),
        zip: "12345".into(),
        is_default_shipping: shipping,
        is_default_billing: billing,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

async fn default_count(pool: &PgPool, customer: Uuid, shipping: bool) -> i64 {
    if shipping {
        sqlx::query_scalar(
            "SELECT count(*) FROM addresses WHERE customer_id = $1 AND is_default_shipping = true",
        )
        .bind(customer)
        .fetch_one(pool)
        .await
        .unwrap()
    } else {
        sqlx::query_scalar(
            "SELECT count(*) FROM addresses WHERE customer_id = $1 AND is_default_billing = true",
        )
        .bind(customer)
        .fetch_one(pool)
        .await
        .unwrap()
    }
}

async fn flag(pool: &PgPool, address: Uuid, shipping: bool) -> bool {
    if shipping {
        sqlx::query_scalar("SELECT is_default_shipping FROM addresses WHERE id = $1")
            .bind(address)
            .fetch_one(pool)
            .await
            .unwrap()
    } else {
        sqlx::query_scalar("SELECT is_default_billing FROM addresses WHERE id = $1")
            .bind(address)
            .fetch_one(pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn second_default_shipping_create_clears_the_first() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let repo = CustomerRepository::new(Database::new(pool.clone()));
    let customer = seed_customer(&pool).await;

    let first = repo
        .create_address(customer, addr(customer, true, false))
        .await
        .unwrap();
    let second = repo
        .create_address(customer, addr(customer, true, false))
        .await
        .unwrap();

    assert!(!flag(&pool, first.id, true).await);
    assert!(flag(&pool, second.id, true).await);
    assert_eq!(default_count(&pool, customer, true).await, 1);
}

#[tokio::test]
async fn billing_default_is_independent_of_shipping() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let repo = CustomerRepository::new(Database::new(pool.clone()));
    let customer = seed_customer(&pool).await;

    // First address is default for BOTH kinds.
    let first = repo
        .create_address(customer, addr(customer, true, true))
        .await
        .unwrap();
    // Second claims only shipping: billing must stay with the first.
    let second = repo
        .create_address(customer, addr(customer, true, false))
        .await
        .unwrap();

    assert!(!flag(&pool, first.id, true).await);
    assert!(flag(&pool, first.id, false).await);
    assert!(flag(&pool, second.id, true).await);
    assert!(!flag(&pool, second.id, false).await);
    assert_eq!(default_count(&pool, customer, true).await, 1);
    assert_eq!(default_count(&pool, customer, false).await, 1);

    // A third address claims BILLING: the first must lose it, and the
    // shipping default (second) must stay untouched.
    let third = repo
        .create_address(customer, addr(customer, false, true))
        .await
        .unwrap();
    assert!(!flag(&pool, first.id, false).await);
    assert!(flag(&pool, third.id, false).await);
    assert!(flag(&pool, second.id, true).await);
    assert_eq!(default_count(&pool, customer, false).await, 1);
    assert_eq!(default_count(&pool, customer, true).await, 1);
}

#[tokio::test]
async fn update_to_default_clears_the_other_addresses() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let repo = CustomerRepository::new(Database::new(pool.clone()));
    let customer = seed_customer(&pool).await;

    let first = repo
        .create_address(customer, addr(customer, true, true))
        .await
        .unwrap();
    let mut second = repo
        .create_address(customer, addr(customer, false, false))
        .await
        .unwrap();

    second.is_default_shipping = true;
    second.is_default_billing = true;
    repo.update_address(customer, second.clone()).await.unwrap();

    assert!(!flag(&pool, first.id, true).await);
    assert!(!flag(&pool, first.id, false).await);
    assert!(flag(&pool, second.id, true).await);
    assert!(flag(&pool, second.id, false).await);
    assert_eq!(default_count(&pool, customer, true).await, 1);
    assert_eq!(default_count(&pool, customer, false).await, 1);
}

#[tokio::test]
async fn un_defaulting_promotes_nobody() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let repo = CustomerRepository::new(Database::new(pool.clone()));
    let customer = seed_customer(&pool).await;

    let mut first = repo
        .create_address(customer, addr(customer, true, false))
        .await
        .unwrap();
    let second = repo
        .create_address(customer, addr(customer, false, false))
        .await
        .unwrap();

    first.is_default_shipping = false;
    repo.update_address(customer, first.clone()).await.unwrap();

    assert!(!flag(&pool, first.id, true).await);
    assert!(!flag(&pool, second.id, true).await);
    assert_eq!(default_count(&pool, customer, true).await, 0);
}

#[tokio::test]
async fn non_default_writes_leave_the_default_alone() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let repo = CustomerRepository::new(Database::new(pool.clone()));
    let customer = seed_customer(&pool).await;

    let first = repo
        .create_address(customer, addr(customer, true, true))
        .await
        .unwrap();
    let mut second = repo
        .create_address(customer, addr(customer, false, false))
        .await
        .unwrap();
    second.city = "Elsewhere".into();
    repo.update_address(customer, second.clone()).await.unwrap();

    assert!(flag(&pool, first.id, true).await);
    assert!(flag(&pool, first.id, false).await);
    assert_eq!(default_count(&pool, customer, true).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_default_creates_leave_exactly_one_default() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let repo = CustomerRepository::new(Database::new(pool.clone()));

    // Several rounds on fresh customers: without the customer-row lock the
    // two clear-then-insert transactions can interleave and BOTH commit a
    // default. One round can win the race by luck; five rarely do.
    for _ in 0..5 {
        let customer = seed_customer(&pool).await;
        let r1 = repo.clone();
        let r2 = repo.clone();
        let a = tokio::spawn(async move {
            r1.create_address(customer, addr(customer, true, false))
                .await
        });
        let b = tokio::spawn(async move {
            r2.create_address(customer, addr(customer, true, false))
                .await
        });
        a.await.unwrap().unwrap();
        b.await.unwrap().unwrap();
        assert_eq!(default_count(&pool, customer, true).await, 1);
    }
}

#[tokio::test]
async fn other_customers_defaults_are_untouched() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let repo = CustomerRepository::new(Database::new(pool.clone()));
    let mine = seed_customer(&pool).await;
    let other = seed_customer(&pool).await;

    let other_default = repo
        .create_address(other, addr(other, true, true))
        .await
        .unwrap();
    repo.create_address(mine, addr(mine, true, true))
        .await
        .unwrap();
    let mut mine_second = repo
        .create_address(mine, addr(mine, false, false))
        .await
        .unwrap();
    mine_second.is_default_shipping = true;
    mine_second.is_default_billing = true;
    repo.update_address(mine, mine_second.clone())
        .await
        .unwrap();

    assert!(flag(&pool, other_default.id, true).await);
    assert!(flag(&pool, other_default.id, false).await);
    assert_eq!(default_count(&pool, other, true).await, 1);
}

// ---- HTTP acceptance (the storefront account-page flow) ----

async fn build_app_state(pool: PgPool) -> anyhow::Result<AppState> {
    let db = Database::new(pool.clone());
    let mut core_config = Config::default();
    core_config.security.jwt.secret = "test-secret-do-not-use-in-production-32-bytes".to_string();

    let product_service = ProductService::new(ProductRepository::new(db.clone()));
    let customer_service = CustomerService::new(CustomerRepository::new(db.clone()));
    let auth_service = AuthService::new(core_config);

    let cart_repo: Arc<dyn rcommerce_core::repository::CartRepository> =
        Arc::new(PgCartRepository::new(pool.clone()));
    let coupon_repo: Arc<dyn rcommerce_core::repository::CouponRepository> =
        Arc::new(PgCouponRepository::new(pool.clone()));
    let coupon_service = CouponService::new(coupon_repo.clone(), cart_repo.clone());
    let bundle_service = Arc::new(rcommerce_core::BundleService::new(db.clone()));
    let cart_service = Arc::new(
        CartService::new(
            cart_repo.clone(),
            coupon_repo.clone(),
            Arc::new(coupon_service.clone()),
        )
        .with_bundle_service(bundle_service)
        .with_database(db.clone()),
    );
    let payment_service = PaymentService::new("mock".to_string());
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
    let mut shipping_factory = ShippingProviderFactory::new();
    shipping_factory.register(Box::new(
        rcommerce_core::shipping::carriers::ManualProvider::new(),
    ));
    let shipping_factory = Arc::new(shipping_factory);
    let checkout_service = Arc::new(CheckoutService::new(
        cart_service.clone(),
        tax_service.clone(),
        order_service.clone(),
        Arc::new(rcommerce_core::payment::gateways::MockPaymentGateway::new()),
        shipping_factory.clone(),
        CheckoutConfig::default(),
    ));
    let file_upload_service = FileUploadService::new_local(
        std::path::PathBuf::from("./test_uploads_addr"),
        "http://localhost:8080/uploads".to_string(),
    )?;

    let params = AppStateParams::new(
        product_service,
        customer_service,
        auth_service,
        db,
        None,
        PostgresApiKeyRepository::new(pool.clone()),
        PostgresSubscriptionRepository::new(pool.clone()),
        coupon_service,
        payment_service,
        file_upload_service,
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
    )
    .with_rate_limiting(RateLimitConfig::default());

    Ok(AppState::new(params).await)
}

/// Public + auth-required groups as server.rs mounts them; the address
/// routes live behind auth_middleware only.
fn app(state: AppState) -> Router {
    let routes = Router::new()
        .merge(rcommerce_api::routes::auth_public_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            optional_auth_middleware,
        ));
    let protected = Router::new()
        .merge(rcommerce_api::routes::customer_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));
    Router::new()
        .nest("/api/v1", routes.merge(protected))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            client_ip_middleware,
        ))
        .with_state(state)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .no_proxy()
        .build()
        .unwrap()
}

async fn serve(app: Router) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (addr, handle)
}

/// Register + verify + login; returns (customer_id, token).
async fn customer_token(base: &str, pool: &PgPool) -> (Uuid, String) {
    let email = format!("addr-http-{}@example.com", Uuid::new_v4());
    let password = "AddrTestPass123!";
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email, "password": password,
            "first_name": "Addr", "last_name": "Tester"
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "register: {}",
        resp.text().await.unwrap()
    );
    let id: Uuid = sqlx::query_scalar("SELECT id FROM customers WHERE email = $1")
        .bind(&email)
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE customers SET email_verified = true WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    let resp = client()
        .post(format!("{base}/auth/login"))
        .json(&json!({"email": email, "password": password}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "login: {}",
        resp.text().await.unwrap()
    );
    let body: Value = resp.json().await.unwrap();
    (id, body["access_token"].as_str().unwrap().to_string())
}

fn address_json(shipping: bool) -> Value {
    json!({
        "first_name": "Addr", "last_name": "Tester",
        "phone": "+15550001111",
        "address1": "1 Test St", "city": "Test City",
        "country": "US", "zip": "12345",
        "is_default_shipping": shipping, "is_default_billing": false
    })
}

#[tokio::test]
async fn http_default_address_flow() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(app(state)).await;
    let base = format!("http://{addr}/api/v1");
    let (customer, token) = customer_token(&base, &pool).await;

    // Two creates both claiming the shipping default.
    let mut ids = Vec::new();
    for _ in 0..2 {
        let resp = client()
            .post(format!("{base}/customers/me/addresses"))
            .bearer_auth(&token)
            .json(&address_json(true))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());
        let body: Value = resp.json().await.unwrap();
        ids.push(body["id"].as_str().unwrap().to_string());
    }
    assert_eq!(default_count(&pool, customer, true).await, 1);

    // The list the account page renders shows exactly one default.
    let resp = client()
        .get(format!("{base}/customers/me/addresses"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let body: Value = resp.json().await.unwrap();
    let defaults = body["addresses"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["is_default_shipping"].as_bool() == Some(true))
        .count();
    assert_eq!(defaults, 1);

    // PUT the FIRST address back to default: the second must lose it.
    let resp = client()
        .put(format!("{base}/customers/me/addresses/{}", ids[0]))
        .bearer_auth(&token)
        .json(&address_json(true))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    let first_id: Uuid = ids[0].parse().unwrap();
    let second_id: Uuid = ids[1].parse().unwrap();
    assert!(flag(&pool, first_id, true).await);
    assert!(!flag(&pool, second_id, true).await);
    assert_eq!(default_count(&pool, customer, true).await, 1);
}
