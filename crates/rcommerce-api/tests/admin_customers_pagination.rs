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

//! The admin customers list (GET /api/v1/customers) used to ignore the
//! query string entirely and always answer page 1 with per_page 20, so the
//! admin app could never reach customers past the first twenty. The route
//! now parses page/per_page (default 1/20, per_page capped at 50 like the
//! orders list) and the service's in-memory paging clamps a past-end page
//! to an empty page instead of panicking on the slice.
//!
//! Service-level pins (the route is a thin validate-and-delegate):
//! - page/per_page are honoured (page 2 of 2-per-page returns the 3rd row)
//! - meta carries the real total and echo of page/per_page
//! - a page past the end returns an empty page, no panic
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; in CI a missing database is a
//! failure, not a skip (rcommerce_core::skip_db_test).

use sqlx::PgPool;
use uuid::Uuid;

use rcommerce_core::repository::{CustomerRepository, Database};
use rcommerce_core::services::{CustomerService, PaginationParams};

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

async fn seed_customers(pool: &PgPool, prefix: &str, n: usize) -> Vec<Uuid> {
    let mut ids = Vec::new();
    for i in 0..n {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO customers (id, email, first_name, last_name, currency) \
             VALUES ($1, $2, 'Page', 'Test', 'USD')",
        )
        .bind(id)
        .bind(format!("{prefix}-{i}-{id}@example.com"))
        .execute(pool)
        .await
        .expect("seed customer");
        ids.push(id);
    }
    ids
}

#[tokio::test]
async fn customer_list_pages_and_clamps_past_end() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let prefix = format!("paging-{}", Uuid::new_v4());
    let ids = seed_customers(&pool, &prefix, 3).await;

    let service = CustomerService::new(CustomerRepository::new(Database::new(pool.clone())));

    // Newest first: our three seeded rows head the list.
    let page1 = service
        .list_customers(PaginationParams {
            page: 1,
            per_page: 2,
        })
        .await
        .expect("page 1");
    assert_eq!(page1.customers.len(), 2);
    assert!(page1.pagination.total >= 3);
    assert_eq!(page1.pagination.page, 1);
    assert_eq!(page1.pagination.per_page, 2);
    assert_eq!(page1.customers[0].id, ids[2]);
    assert_eq!(page1.customers[1].id, ids[1]);

    let page2 = service
        .list_customers(PaginationParams {
            page: 2,
            per_page: 2,
        })
        .await
        .expect("page 2");
    assert!(!page2.customers.is_empty());
    assert_eq!(page2.customers[0].id, ids[0]);

    // A page past the end: empty page, not a slice panic.
    let far = service
        .list_customers(PaginationParams {
            page: 999_999,
            per_page: 50,
        })
        .await
        .expect("past-end page must not fail");
    assert!(far.customers.is_empty());

    for id in ids {
        sqlx::query("DELETE FROM customers WHERE id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .expect("cleanup");
    }
}

// ---- HTTP-level route validation pins ----

use std::sync::Arc;

use axum::Router;
use serde_json::json;

use rcommerce_api::middleware::{auth_middleware, client_ip_middleware, optional_auth_middleware};
use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::config::RateLimitConfig;
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::order::service::OrderService;
use rcommerce_core::payment::agnostic::PaymentService;
use rcommerce_core::repository::cart_repository::PgCartRepository;
use rcommerce_core::repository::coupon_repository::PgCouponRepository;
use rcommerce_core::repository::{
    PostgresApiKeyRepository, PostgresSubscriptionRepository, ProductRepository,
};
use rcommerce_core::services::{
    AuthService, CartService, CheckoutConfig, CheckoutService, CouponService, ProductService,
};
use rcommerce_core::shipping::ShippingProviderFactory;
use rcommerce_core::{Config, FileUploadService, StripeGateway};

const PASSWORD: &str = "PagingTestPass123!";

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
        std::path::PathBuf::from("./test_uploads_paging"),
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
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap()
}

async fn base_url(state: AppState) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app(state).into_make_service())
            .await
            .unwrap();
    });
    format!("http://{addr}/api/v1")
}

/// Register, promote to admin, log in; returns the bearer token.
async fn admin_token(base: &str, pool: &PgPool) -> String {
    let email = format!("paging-admin-{}@example.com", Uuid::new_v4());
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email, "password": PASSWORD,
            "first_name": "Paging", "last_name": "Admin"
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "register: {}",
        resp.text().await.unwrap()
    );
    sqlx::query(
        "UPDATE customers SET email_verified = true, role = 'admin'::customer_role \
         WHERE email = $1",
    )
    .bind(&email)
    .execute(pool)
    .await
    .unwrap();
    let resp = client()
        .post(format!("{base}/auth/login"))
        .json(&json!({"email": email, "password": PASSWORD}))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let body: serde_json::Value = resp.json().await.unwrap();
    body["access_token"].as_str().expect("token").to_string()
}

/// The route validates the query string BEFORE touching the database:
/// out-of-range per_page/page and an offset that would overflow are 400,
/// the 50 cap itself is accepted, and the defaults stay 1/20.
#[tokio::test]
async fn customer_list_query_validation() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    for q in [
        "?per_page=51",
        "?per_page=0",
        "?page=0",
        "?page=-1",
        "?per_page=10&page=99999999999999999999",
    ] {
        let resp = client()
            .get(format!("{base}/customers{q}"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert!(
            resp.status().is_client_error(),
            "{q} gave {}",
            resp.status()
        );
    }

    // The cap itself is accepted and echoed.
    let resp = client()
        .get(format!("{base}/customers?per_page=50"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["meta"]["per_page"], 50);

    // Defaults unchanged: no query string still answers page 1, 20 per page.
    let resp = client()
        .get(format!("{base}/customers"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["meta"]["page"], 1);
    assert_eq!(body["meta"]["per_page"], 20);
}
