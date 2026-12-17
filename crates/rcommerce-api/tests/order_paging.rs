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

//! Customer order list: real SQL paging, scoped totals, visible item counts.
//!
//! Before this change the list ignored paging (always LIMIT 50, meta said
//! "page 1 of 50" whatever the caller asked) and meta.total was the returned
//! page's length, so a storefront could not render "Showing 11-20 of 47".
//!
//! Pins:
//! - page/per_page slice newest-first; meta.total is the FULL scoped count
//! - defaults (page 1, 10 per page); per_page capped at 50; invalid params 400
//! - a page past the end is an empty list with the real meta, not an error
//! - the customer scope is a bound WHERE clause: other customers' orders
//!   never appear and never count
//! - item_count counts VISIBLE lines (bundle components left out), and the
//!   items carry is_bundle_component so the page can filter the same way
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

/// Public + auth-required groups as server.rs mounts them; the order list
/// lives behind auth_middleware only.
fn app(state: AppState) -> Router {
    let routes = Router::new()
        .merge(rcommerce_api::routes::auth_public_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            optional_auth_middleware,
        ));
    let protected = Router::new()
        .merge(rcommerce_api::routes::order_router())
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

async fn base_url(state: AppState) -> String {
    let (addr, _h) = serve(app(state)).await;
    format!("http://{addr}/api/v1")
}

/// Register + verify + login; returns (customer_id, token).
async fn customer_token(base: &str, pool: &PgPool) -> (Uuid, String) {
    let email = format!("paging-{}@example.com", Uuid::new_v4());
    let password = "PagingTestPass123!";
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email, "password": password,
            "first_name": "Paging", "last_name": "Tester"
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

/// One product to hang order items on.
async fn seed_product(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO products (id, title, slug, price, inventory_quantity) \
         VALUES ($1, 'Paging Product', $2, 10, 0)",
    )
    .bind(id)
    .bind(format!("paging-{id}"))
    .execute(pool)
    .await
    .unwrap();
    id
}

/// `count` paid orders for the customer, created_at staggered one minute
/// apart (oldest first), so newest-first paging is deterministic.
async fn seed_orders(pool: &PgPool, customer: Uuid, product: Uuid, count: i32) -> Vec<Uuid> {
    let mut ids = Vec::new();
    for i in 0..count {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status, created_at) \
             VALUES ($1, $2, $3, 'paging@example.com', 'USD', 10, 10, 'confirmed', 'paid', 'pending', NOW() - ($4 || ' minutes')::interval)",
        )
        .bind(id)
        .bind(format!("PG-{id}"))
        .bind(customer)
        .bind((count - i).to_string())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO order_items (order_id, product_id, title, quantity, price, total) \
             VALUES ($1, $2, 'Paging Product', 1, 10, 10)",
        )
        .bind(id)
        .bind(product)
        .execute(pool)
        .await
        .unwrap();
        ids.push(id);
    }
    ids
}

async fn get_orders(base: &str, token: &str, query: &str) -> reqwest::Response {
    client()
        .get(format!("{base}/orders{query}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

async fn body(resp: reqwest::Response) -> Value {
    assert_eq!(resp.status(), 200);
    resp.json().await.unwrap()
}

#[tokio::test]
async fn paging_slices_newest_first_with_real_totals() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let (customer, token) = customer_token(&base, &pool).await;
    let product = seed_product(&pool).await;
    // 25 orders: ids[0] oldest ... ids[24] newest.
    let ids = seed_orders(&pool, customer, product, 25).await;

    let page2 = body(get_orders(&base, &token, "?page=2&per_page=10").await).await;
    assert_eq!(page2["meta"]["total"], 25);
    assert_eq!(page2["meta"]["page"], 2);
    assert_eq!(page2["meta"]["per_page"], 10);
    assert_eq!(page2["meta"]["total_pages"], 3);
    let got: Vec<Uuid> = page2["orders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| Uuid::parse_str(o["id"].as_str().unwrap()).unwrap())
        .collect();
    // Newest first: page 2 is ids[14..5] reversed (10 rows).
    let want: Vec<Uuid> = ids[5..15].iter().rev().copied().collect();
    assert_eq!(
        got, want,
        "page 2 must be the 11th-20th newest, newest first"
    );

    let page3 = body(get_orders(&base, &token, "?page=3&per_page=10").await).await;
    assert_eq!(page3["orders"].as_array().unwrap().len(), 5);
    assert_eq!(page3["meta"]["total"], 25);

    // Past the end: empty list, real meta, not an error.
    let page4 = body(get_orders(&base, &token, "?page=4&per_page=10").await).await;
    assert!(page4["orders"].as_array().unwrap().is_empty());
    assert_eq!(page4["meta"]["total"], 25);
    assert_eq!(page4["meta"]["total_pages"], 3);

    // Defaults: page 1, 10 per page.
    let default = body(get_orders(&base, &token, "").await).await;
    assert_eq!(default["meta"]["page"], 1);
    assert_eq!(default["meta"]["per_page"], 10);
    assert_eq!(default["orders"].as_array().unwrap().len(), 10);
    assert_eq!(default["orders"][0]["id"], ids[24].to_string());
}

#[tokio::test]
async fn paging_params_are_validated_and_capped() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let (_customer, token) = customer_token(&base, &pool).await;

    for q in [
        "?per_page=51",
        "?per_page=0",
        "?page=0",
        "?page=-1",
        "?page=abc",
        "?per_page=10&page=99999999999999999999",
    ] {
        let resp = get_orders(&base, &token, q).await;
        assert!(
            resp.status().is_client_error(),
            "{q} gave {}",
            resp.status()
        );
    }
    // The cap itself is accepted.
    let ok = body(get_orders(&base, &token, "?per_page=50").await).await;
    assert_eq!(ok["meta"]["per_page"], 50);
}

#[tokio::test]
async fn list_is_scoped_to_the_signed_in_customer() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let (alice, alice_token) = customer_token(&base, &pool).await;
    let (bob, bob_token) = customer_token(&base, &pool).await;
    let product = seed_product(&pool).await;
    seed_orders(&pool, alice, product, 3).await;
    seed_orders(&pool, bob, product, 7).await;

    let a = body(get_orders(&base, &alice_token, "?per_page=50").await).await;
    assert_eq!(
        a["meta"]["total"], 3,
        "another customer's orders must not count"
    );
    for o in a["orders"].as_array().unwrap() {
        assert_eq!(o["customer_id"], alice.to_string());
    }
    let b = body(get_orders(&base, &bob_token, "?per_page=50").await).await;
    assert_eq!(b["meta"]["total"], 7);
}

#[tokio::test]
async fn item_count_skips_bundle_components() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let (customer, token) = customer_token(&base, &pool).await;
    let product = seed_product(&pool).await;
    let ids = seed_orders(&pool, customer, product, 1).await;
    let order = ids[0];

    // Turn the seeded line into a bundle parent + two component lines.
    sqlx::query("UPDATE order_items SET title = 'Race Pack' WHERE order_id = $1")
        .bind(order)
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        sqlx::query(
            "INSERT INTO order_items (order_id, product_id, title, quantity, price, total, is_bundle_component) \
             VALUES ($1, $2, 'Component', 2, 0, 0, true)",
        )
        .bind(order)
        .bind(product)
        .execute(&pool)
        .await
        .unwrap();
    }

    let list = body(get_orders(&base, &token, "").await).await;
    let o = &list["orders"][0];
    assert_eq!(
        o["item_count"], 1,
        "a 2-component bundle reads as 1 visible item"
    );
    let items = o["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "all lines are still returned");
    let components: Vec<&Value> = items
        .iter()
        .filter(|i| i["is_bundle_component"] == json!(true))
        .collect();
    assert_eq!(
        components.len(),
        2,
        "the flag lets the page filter like the invoice"
    );

    // A plain multi-line order counts every line.
    let ids2 = seed_orders(&pool, customer, product, 1).await;
    // Make it strictly newest (the first order has the same stagger offset).
    sqlx::query("UPDATE orders SET created_at = NOW() WHERE id = $1")
        .bind(ids2[0])
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO order_items (order_id, product_id, title, quantity, price, total) \
         VALUES ($1, $2, 'Second line', 1, 10, 10)",
    )
    .bind(ids2[0])
    .bind(product)
    .execute(&pool)
    .await
    .unwrap();
    let list = body(get_orders(&base, &token, "").await).await;
    let newest = &list["orders"][0];
    assert_eq!(newest["id"], ids2[0].to_string());
    assert_eq!(newest["item_count"], 2);
}

/// #137: API statuses serialize as their database labels, underscores
/// intact. Debug-lowercase used to return "onhold" / "partiallyrefunded",
/// which no client matching the real value could match (the storefront
/// admin badge keys on 'on_hold'). Covers the list and single-order
/// surfaces; reverting any cluster to Debug-lowercase reddens this.
#[tokio::test]
async fn status_labels_keep_their_underscores() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let (customer, token) = customer_token(&base, &pool).await;
    let product = seed_product(&pool).await;
    let ids = seed_orders(&pool, customer, product, 1).await;
    sqlx::query(
        "UPDATE orders SET status = 'on_hold', payment_status = 'partially_refunded', \
         fulfillment_status = 'partial' WHERE id = $1",
    )
    .bind(ids[0])
    .execute(&pool)
    .await
    .unwrap();

    let list = body(get_orders(&base, &token, "").await).await;
    let o = &list["orders"][0];
    assert_eq!(o["id"], ids[0].to_string());
    assert_eq!(o["status"], "on_hold", "list: {o}");
    assert_eq!(o["payment_status"], "partially_refunded", "list: {o}");
    assert_eq!(o["fulfillment_status"], "partial", "list: {o}");

    let single = body(
        client()
            .get(format!("{base}/orders/{}", ids[0]))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(single["status"], "on_hold", "single: {single}");
    assert_eq!(
        single["payment_status"], "partially_refunded",
        "single: {single}"
    );
    assert_eq!(single["fulfillment_status"], "partial", "single: {single}");
}
