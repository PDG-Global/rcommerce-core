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

//! Cart line quantity cap + per-IP cart rate limit pins.
//!
//! Binary-search probing: with only a yes/no stock refusal, halving the
//! quantity recovers the exact on-hand level in ~log2(level) requests.
//! The cap moves the accept/refuse boundary to a fixed policy number (50
//! ordered units per product per cart), checked BEFORE any stock lookup,
//! and the per-IP budget makes sustained probing expensive.
//!
//! - Cap counts WHAT THE CUSTOMER ORDERS: packs count as packs, bundles as
//!   bundles ordered — component units a bundle expands to are exempt.
//! - Cart merge combines matching lines clamped at the cap (no duplicate
//!   lines, repeated merges cannot accumulate past 50); bundle children
//!   regenerate from the merged parent; bundle conflicts refuse atomically.
//! - Checkout initiate refuses any line forced over the cap (backstop
//!   before order creation / stock reservation).
//! - Bundle stock refusals name what was ordered, never the short component.
//! - The cap refusal is identical regardless of the on-hand level.
//! - ensure_stock / reservation messages carry no on-hand number (pins that
//!   go red if a count is put back — the route pre-check does not shadow them).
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
use rcommerce_core::inventory::{InventoryConfig, InventoryService, StockReservation};
use rcommerce_core::models::{AddToCartInput, MAX_CART_LINE_QUANTITY};
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::payment::agnostic::PaymentService;
use rcommerce_core::repository::cart_repository::PgCartRepository;
use rcommerce_core::repository::coupon_repository::PgCouponRepository;
use rcommerce_core::repository::{
    CustomerRepository, Database, PostgresApiKeyRepository, PostgresSubscriptionRepository,
    ProductRepository,
};
use rcommerce_core::services::cart_service::ProductDetails;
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
        std::path::PathBuf::from("./test_uploads_cart_cap"),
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

/// The public surface exactly as server.rs mounts it, including the
/// client-IP resolution the cart rate limiter keys on. Checkout rides the
/// optional-auth group; cart merge / carts/me ride the auth-required group.
fn public_app(state: AppState) -> Router {
    let routes = Router::new()
        .merge(rcommerce_api::routes::product_router())
        .merge(rcommerce_api::routes::auth_public_router())
        .merge(rcommerce_api::routes::cart_public_router())
        .merge(rcommerce_api::routes::checkout_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            optional_auth_middleware,
        ));
    let protected = Router::new()
        .merge(rcommerce_api::routes::cart_protected_router())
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

async fn seed_product(pool: &PgPool, product_type: &str, title: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO products (id, title, slug, price, inventory_quantity, product_type, is_active) \
         VALUES ($1, $2, $3, 10.00, 0, $4::product_type, true)",
    )
    .bind(id)
    .bind(title)
    .bind(format!("cap-{id}"))
    .bind(product_type)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn set_pack_size(pool: &PgPool, product_id: Uuid, pack_size: i32) {
    sqlx::query("UPDATE products SET pack_size = $2 WHERE id = $1")
        .bind(product_id)
        .bind(pack_size)
        .execute(pool)
        .await
        .unwrap();
}

async fn seed_variant(pool: &PgPool, product_id: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO product_variants (id, product_id, title, price, inventory_quantity) \
         VALUES ($1, $2, $3, 10.00, 0)",
    )
    .bind(id)
    .bind(product_id)
    .bind(format!("Variant {id}"))
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn set_levels(pool: &PgPool, product_id: Uuid, variant_id: Option<Uuid>, available: i32) {
    let location_id = Uuid::new_v4();
    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Cap WH', $2)")
        .bind(location_id)
        .bind(format!("CAP-{}", &location_id.to_string()[..8]))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, incoming_quantity) \
         VALUES ($1, $2, $3, $4, $5, 0)",
    )
    .bind(Uuid::new_v4())
    .bind(product_id)
    .bind(variant_id)
    .bind(location_id)
    .bind(available)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_bundle_component(pool: &PgPool, bundle: Uuid, component: Uuid, quantity: i32) {
    sqlx::query("UPDATE products SET inventory_management = true WHERE id = $1")
        .bind(component)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO bundle_components (bundle_product_id, component_product_id, quantity) \
         VALUES ($1, $2, $3)",
    )
    .bind(bundle)
    .bind(component)
    .bind(quantity)
    .execute(pool)
    .await
    .unwrap();
}

async fn guest_cart(base: &str) -> String {
    guest_cart_with_token(base).await.0
}

async fn guest_cart_with_token(base: &str) -> (String, String) {
    let cart: Value = client()
        .post(format!("{base}/carts/guest"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    (
        cart["cart"]["id"].as_str().unwrap().to_string(),
        cart["cart"]["session_token"].as_str().unwrap().to_string(),
    )
}

async fn register_and_login(base: &str, pool: &PgPool) -> String {
    let email = format!("cap-{}@example.com", Uuid::new_v4());
    let password = "CapTestPass123!";
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email, "password": password,
            "first_name": "Cap", "last_name": "Tester"
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "register failed: {}",
        resp.text().await.unwrap()
    );
    // Login requires a verified email; the test verifies it directly.
    sqlx::query("UPDATE customers SET email_verified = true WHERE email = $1")
        .bind(&email)
        .execute(pool)
        .await
        .unwrap();
    let resp = client()
        .post(format!("{base}/auth/login"))
        .json(&json!({"email": email, "password": password}))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "login failed");
    let body: Value = resp.json().await.unwrap();
    body["access_token"].as_str().unwrap().to_string()
}

async fn customer_cart(base: &str, token: &str) -> String {
    let resp = client()
        .get(format!("{base}/carts/me"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body: Value = resp.json().await.unwrap();
    assert!(status.is_success(), "carts/me failed ({status}): {body}");
    body["cart"]["id"].as_str().unwrap().to_string()
}

async fn add_as(
    base: &str,
    cart_id: &str,
    product_id: Uuid,
    quantity: i32,
    token: &str,
) -> reqwest::Response {
    client()
        .post(format!("{base}/carts/{cart_id}/items"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({"product_id": product_id, "quantity": quantity}))
        .send()
        .await
        .unwrap()
}

async fn merge(base: &str, token: &str, session_token: &str) -> reqwest::Response {
    client()
        .post(format!("{base}/carts/merge"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({"session_token": session_token}))
        .send()
        .await
        .unwrap()
}

async fn cart_items(base: &str, cart_id: &str, token: Option<&str>) -> Vec<Value> {
    let mut req = client().get(format!("{base}/carts/{cart_id}"));
    if let Some(token) = token {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    let resp = req.send().await.unwrap();
    let status = resp.status();
    let body: Value = resp.json().await.unwrap();
    assert!(status.is_success(), "get cart failed ({status}): {body}");
    body["items"].as_array().unwrap().clone()
}

fn test_address() -> Value {
    json!({
        "id": Uuid::nil(),
        "customer_id": Uuid::nil(),
        "first_name": "Cap",
        "last_name": "Tester",
        "address1": "123 Main St",
        "address2": null,
        "company": null,
        "city": "New York",
        "state": "NY",
        "country": "US",
        "zip": "10001",
        "phone": "+12125550100",
        "is_default_shipping": false,
        "is_default_billing": false,
        "created_at": "2024-01-01T00:00:00Z",
        "updated_at": "2024-01-01T00:00:00Z"
    })
}

async fn checkout_initiate(base: &str, cart_id: &str) -> reqwest::Response {
    client()
        .post(format!("{base}/checkout/initiate"))
        .json(&json!({
            "cart_id": cart_id,
            "shipping_address": test_address(),
            "currency": "USD"
        }))
        .send()
        .await
        .unwrap()
}

async fn add(base: &str, cart_id: &str, product_id: Uuid, quantity: i32) -> reqwest::Response {
    client()
        .post(format!("{base}/carts/{cart_id}/items"))
        .json(&json!({"product_id": product_id, "quantity": quantity}))
        .send()
        .await
        .unwrap()
}

async fn update(base: &str, cart_id: &str, item_id: &str, quantity: i32) -> reqwest::Response {
    client()
        .put(format!("{base}/carts/{cart_id}/items/{item_id}"))
        .json(&json!({"quantity": quantity}))
        .send()
        .await
        .unwrap()
}

fn error_message(body: &Value) -> String {
    let fallback = body.to_string();
    body["error"]["message"]
        .as_str()
        .or_else(|| body["message"].as_str())
        .unwrap_or(&fallback)
        .to_string()
}

fn cap_message(title: &str) -> String {
    format!(
        "Validation error: You can order up to {} of '{}' at a time",
        MAX_CART_LINE_QUANTITY, title
    )
}

#[tokio::test]
async fn cap_refusal_is_independent_of_stock() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");
    let cart_id = guest_cart(&base).await;

    // Same title, wildly different on-hand levels: the 51st unit must get
    // the identical fixed refusal, before any stock lookup.
    let empty = seed_product(&pool, "simple", "Cap Probe").await;
    set_levels(&pool, empty, None, 0).await;
    let deep = seed_product(&pool, "simple", "Cap Probe").await;
    set_levels(&pool, deep, None, 1_000_000).await;

    for id in [empty, deep] {
        let resp = add(&base, &cart_id, id, MAX_CART_LINE_QUANTITY + 1).await;
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(error_message(&body), cap_message("Cap Probe"));
    }

    // At exactly the cap the stock gate still applies: the empty product
    // refuses with the stock message, not the cap message.
    let resp = add(&base, &cart_id, empty, MAX_CART_LINE_QUANTITY).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    let msg = error_message(&body);
    assert!(msg.contains("out of stock"), "unexpected message: {msg}");

    // The deep product accepts exactly 50.
    let resp = add(&base, &cart_id, deep, MAX_CART_LINE_QUANTITY).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn cap_holds_across_adds_and_on_update() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");
    let cart_id = guest_cart(&base).await;

    let id = seed_product(&pool, "simple", "Cap Probe").await;
    set_levels(&pool, id, None, 1000).await;

    let resp = add(&base, &cart_id, id, 50).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let item: Value = resp.json().await.unwrap();
    let item_id = item["id"].as_str().unwrap().to_string();

    // Adding 50 twice must not reach 100: existing line + increment is capped.
    let resp = add(&base, &cart_id, id, 50).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(error_message(&body), cap_message("Cap Probe"));
    let resp = add(&base, &cart_id, id, 1).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // Update is capped too, before any stock lookup.
    let resp = update(&base, &cart_id, &item_id, 51).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(error_message(&body), cap_message("Cap Probe"));

    let resp = update(&base, &cart_id, &item_id, 50).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let resp = update(&base, &cart_id, &item_id, 49).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn cap_counts_packs_not_units() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");
    let cart_id = guest_cart(&base).await;

    // Packs of 12: 50 packs = 600 units, exactly the on-hand level.
    let id = seed_product(&pool, "simple", "Cap Probe").await;
    set_pack_size(&pool, id, 12).await;
    set_levels(&pool, id, None, 600).await;

    let resp = add(&base, &cart_id, id, 50).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let item: Value = resp.json().await.unwrap();
    let item_id = item["id"].as_str().unwrap().to_string();

    // The 51st pack is the cap refusal even though stock would also refuse:
    // the boundary is the policy number, not the level.
    let resp = add(&base, &cart_id, id, 1).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(error_message(&body), cap_message("Cap Probe"));

    let resp = update(&base, &cart_id, &item_id, 51).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(error_message(&body), cap_message("Cap Probe"));
}

#[tokio::test]
async fn bundle_cap_counts_packs_and_refusal_names_the_bundle() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");
    let cart_id = guest_cart(&base).await;

    // A 16-component pack: one pack puts 16 component units in the cart.
    let component = seed_product(&pool, "simple", "Wheel Alpha").await;
    set_levels(&pool, component, None, 1000).await;
    let pack = seed_product(&pool, "bundle", "Race Pack").await;
    seed_bundle_component(&pool, pack, component, 16).await;

    // 50 packs = 800 component units: allowed. The cap counts packs ordered,
    // not the units the bundle expands to.
    let resp = add(&base, &cart_id, pack, 50).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let parent: Value = resp.json().await.unwrap();
    let parent_id = parent["id"].as_str().unwrap().to_string();
    let component_line: Value = client()
        .get(format!("{base}/carts/{cart_id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items = component_line["items"].as_array().unwrap();
    let comp = items
        .iter()
        .find(|i| i["product_id"] == json!(component.to_string()))
        .expect("component line present");
    assert_eq!(comp["quantity"], json!(800), "component units are exempt");

    // The 51st pack is the cap refusal, naming the bundle.
    let resp = add(&base, &cart_id, pack, 1).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(error_message(&body), cap_message("Race Pack"));

    // Updating the parent past the cap is refused too.
    let resp = update(&base, &cart_id, &parent_id, 51).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(error_message(&body), cap_message("Race Pack"));

    // Short stock: the refusal names what was ordered (the pack), never the
    // short component, and carries no count. Fresh cart so the cap is not hit.
    let cart2 = guest_cart(&base).await;
    sqlx::query("UPDATE inventory_levels SET available_quantity = 100 WHERE product_id = $1")
        .bind(component)
        .execute(&pool)
        .await
        .unwrap();
    let resp = add(&base, &cart2, pack, 7).await; // 7 x 16 = 112 > 100
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    let msg = error_message(&body);
    assert_eq!(
        msg, "Validation error: Not enough stock for 'Race Pack'",
        "refusal must name the ordered bundle"
    );
    assert!(
        !msg.contains("Wheel Alpha"),
        "component name is a stock signal"
    );
    assert!(
        !msg.chars().any(|c| c.is_ascii_digit()),
        "no count in the refusal: {msg}"
    );

    // Updating the parent into short stock names the bundle as well.
    let cart3 = guest_cart(&base).await;
    let resp = add(&base, &cart3, pack, 6).await; // 96 <= 100
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let parent: Value = resp.json().await.unwrap();
    let parent_id = parent["id"].as_str().unwrap().to_string();
    let resp = update(&base, &cart3, &parent_id, 7).await; // 112 > 100
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    let msg = error_message(&body);
    assert_eq!(msg, "Validation error: Not enough stock for 'Race Pack'");
    assert!(!msg.contains("Wheel Alpha"));
}

#[tokio::test]
async fn cart_rate_limit_is_per_ip_not_per_cart() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");
    let cart_id = guest_cart(&base).await;

    let id = seed_product(&pool, "simple", "Cap Probe").await;
    set_levels(&pool, id, None, 1000).await;

    // 30 adds in the window are allowed (they merge into one line, 30 <= 50).
    for _ in 0..30 {
        let resp = add(&base, &cart_id, id, 1).await;
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
    }
    // The 31st is refused with 429 — the budget is per IP.
    let resp = add(&base, &cart_id, id, 1).await;
    assert_eq!(resp.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    // A fresh guest cart does not reset the budget: still the same IP.
    let cart2 = guest_cart(&base).await;
    let resp = add(&base, &cart2, id, 1).await;
    assert_eq!(resp.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    // Updates share the budget too.
    let cart3 = guest_cart(&base).await;
    let resp = add(&base, &cart3, id, 1).await;
    assert_eq!(resp.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    let resp = update(&base, &cart3, "00000000-0000-0000-0000-000000000000", 2).await;
    assert_eq!(resp.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn simple_flag_ignores_stray_variant_rows() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");

    // A simple product with a stray variant row holding stock: the cart
    // gates the no-variant row only, so the public flag must be false.
    let id = seed_product(&pool, "simple", "Cap Probe").await;
    let stray = seed_variant(&pool, id).await;
    set_levels(&pool, id, None, 0).await;
    set_levels(&pool, id, Some(stray), 5).await;

    let detail: Value = client()
        .get(format!("{base}/products/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["product"]["in_stock"], json!(false));

    let cart_id = guest_cart(&base).await;
    let resp = add(&base, &cart_id, id, 1).await;
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::BAD_REQUEST,
        "cart and flag must agree"
    );

    // A variable product is the mirror: variant rows count, a stray
    // no-variant row must not flip the flag.
    let var = seed_product(&pool, "variable", "Cap Variable").await;
    let v = seed_variant(&pool, var).await;
    set_levels(&pool, var, None, 5).await;
    set_levels(&pool, var, Some(v), 0).await;
    let detail: Value = client()
        .get(format!("{base}/products/{var}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["product"]["in_stock"], json!(false));
}

#[tokio::test]
async fn admin_list_keeps_counts_public_list_does_not() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");

    let id = seed_product(&pool, "simple", "Cap Probe").await;
    sqlx::query("UPDATE products SET inventory_quantity = 125 WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    set_levels(&pool, id, None, 3).await;

    // Anonymous listing: flag only, no count field.
    let list: Value = client()
        .get(format!("{base}/products"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !list.to_string().contains("inventory_quantity"),
        "public list must carry no count"
    );

    // Admin listing keeps the exact count, like the admin detail.
    let email = format!("cap-admin-{}@example.com", Uuid::new_v4());
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email,
            "password": "TestPassword123!",
            "first_name": "Cap",
            "last_name": "Admin"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    sqlx::query("UPDATE customers SET role = 'admin', email_verified = true WHERE email = $1")
        .bind(&email)
        .execute(&pool)
        .await
        .unwrap();
    let login: Value = client()
        .post(format!("{base}/auth/login"))
        .json(&json!({"email": email, "password": "TestPassword123!"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = login["access_token"].as_str().expect("admin access token");

    let list: Value = client()
        .get(format!("{base}/products"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let card = list["products"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == json!(id.to_string()))
        .expect("seeded product in admin list");
    assert_eq!(card["inventory_quantity"], json!(125));
    assert_eq!(card["in_stock"], json!(true));
}

/// Pins the ATOMIC gate's message (cart_mutation::ensure_stock), reached
/// through the service directly so the route pre-check cannot shadow it:
/// putting a count back into that message must turn this test red.
#[tokio::test]
async fn ensure_stock_message_carries_no_count() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state.clone())).await;
    let base = format!("http://{addr}/api/v1");
    let cart_id = guest_cart(&base).await;

    let id = seed_product(&pool, "simple", "Cap Probe").await;
    set_levels(&pool, id, None, 2).await;

    let err = state
        .cart_service
        .add_item(
            Uuid::parse_str(&cart_id).unwrap(),
            AddToCartInput {
                product_id: id,
                variant_id: None,
                quantity: 5,
                custom_attributes: None,
            },
            ProductDetails {
                unit_price: rust_decimal::Decimal::from(10),
                original_price: rust_decimal::Decimal::from(10),
                sku: None,
                title: "Cap Probe".to_string(),
                variant_title: None,
                image_url: None,
                requires_shipping: true,
                is_gift_card: false,
                pack_size: 1,
            },
        )
        .await
        .expect_err("5 units against a level of 2 must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("Not enough stock for 'Cap Probe'"),
        "unexpected message: {msg}"
    );
    assert!(
        !msg.chars().any(|c| c.is_ascii_digit()),
        "the atomic gate's message must carry no count: {msg}"
    );
}

/// Pins the reservation service's message: putting a count back into it
/// must turn this test red.
#[tokio::test]
async fn reservation_message_carries_no_count() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();

    let id = seed_product(&pool, "simple", "Cap Probe").await;
    let location_id = Uuid::new_v4();
    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Cap WH', $2)")
        .bind(location_id)
        .bind(format!("CAPR-{}", &location_id.to_string()[..8]))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, incoming_quantity) \
         VALUES ($1, $2, NULL, $3, 2, 0)",
    )
    .bind(Uuid::new_v4())
    .bind(id)
    .bind(location_id)
    .execute(&pool)
    .await
    .unwrap();

    let err = state
        .inventory_service
        .reserve_stock(StockReservation::new(
            id,
            None,
            location_id,
            None,
            5,
            chrono::Utc::now() + chrono::Duration::minutes(30),
        ))
        .await
        .expect_err("reserving 5 against a level of 2 must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("Not enough stock"),
        "unexpected message: {msg}"
    );
    assert!(
        !msg.chars().any(|c| c.is_ascii_digit()),
        "the reservation message must carry no count: {msg}"
    );
}

#[tokio::test]
async fn merge_clamps_at_cap_and_dedupes() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");

    let id = seed_product(&pool, "simple", "Cap Probe").await;
    set_levels(&pool, id, None, 1000).await;
    let other = seed_product(&pool, "simple", "Cap Other").await;
    set_levels(&pool, other, None, 1000).await;

    let token = register_and_login(&base, &pool).await;
    let mine = customer_cart(&base, &token).await;
    assert_eq!(
        add_as(&base, &mine, id, 50, &token).await.status(),
        reqwest::StatusCode::OK
    );

    // 50 + 50 via merge gives 50 on ONE line — not 100, not two lines.
    let (guest, session) = guest_cart_with_token(&base).await;
    assert_eq!(
        add(&base, &guest, id, 50).await.status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        add(&base, &guest, other, 30).await.status(),
        reqwest::StatusCode::OK
    );
    let resp = merge(&base, &token, &session).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let items = cart_items(&base, &mine, Some(&token)).await;
    let line = items
        .iter()
        .find(|i| i["product_id"] == json!(id.to_string()))
        .expect("merged line present");
    assert_eq!(line["quantity"], json!(50), "merge clamps at the cap");
    assert_eq!(
        items
            .iter()
            .filter(|i| i["product_id"] == json!(id.to_string()))
            .count(),
        1,
        "no duplicate lines"
    );
    let other_line = items
        .iter()
        .find(|i| i["product_id"] == json!(other.to_string()))
        .expect("guest-only line copied");
    assert_eq!(other_line["quantity"], json!(30));

    // Repeated merges (fresh guest cart each time) can never accumulate
    // past the cap: the merge oracle above 50 is closed.
    for _ in 0..2 {
        let (guest, session) = guest_cart_with_token(&base).await;
        assert_eq!(
            add(&base, &guest, id, 50).await.status(),
            reqwest::StatusCode::OK
        );
        assert_eq!(
            merge(&base, &token, &session).await.status(),
            reqwest::StatusCode::OK
        );
    }
    let items = cart_items(&base, &mine, Some(&token)).await;
    let line = items
        .iter()
        .find(|i| i["product_id"] == json!(id.to_string()))
        .unwrap();
    assert_eq!(line["quantity"], json!(50));
    assert_eq!(
        items
            .iter()
            .filter(|i| i["product_id"] == json!(id.to_string()))
            .count(),
        1
    );
}

#[tokio::test]
async fn merge_bundle_stays_consistent_under_cap() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");

    // 16-component pack: 50 packs = 800 component units.
    let component = seed_product(&pool, "simple", "Wheel Alpha").await;
    set_levels(&pool, component, None, 1000).await;
    let pack = seed_product(&pool, "bundle", "Race Pack").await;
    seed_bundle_component(&pool, pack, component, 16).await;

    let token = register_and_login(&base, &pool).await;
    let mine = customer_cart(&base, &token).await;
    assert_eq!(
        add_as(&base, &mine, pack, 30, &token).await.status(),
        reqwest::StatusCode::OK
    );
    let (guest, session) = guest_cart_with_token(&base).await;
    assert_eq!(
        add(&base, &guest, pack, 30).await.status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        merge(&base, &token, &session).await.status(),
        reqwest::StatusCode::OK
    );

    // Parent clamped at 50 packs; the component line regenerates at 800
    // units — parent and children stay consistent, no duplicate lines.
    let items = cart_items(&base, &mine, Some(&token)).await;
    assert_eq!(items.len(), 2, "one parent + one component line: {items:?}");
    let parent = items
        .iter()
        .find(|i| i["product_id"] == json!(pack.to_string()))
        .unwrap();
    assert_eq!(parent["quantity"], json!(50));
    let comp = items
        .iter()
        .find(|i| i["product_id"] == json!(component.to_string()))
        .unwrap();
    assert_eq!(comp["quantity"], json!(800));

    // A further guest merge of the same pack changes nothing past the cap.
    let (guest, session) = guest_cart_with_token(&base).await;
    assert_eq!(
        add(&base, &guest, pack, 30).await.status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        merge(&base, &token, &session).await.status(),
        reqwest::StatusCode::OK
    );
    let items = cart_items(&base, &mine, Some(&token)).await;
    assert_eq!(items.len(), 2);
    assert_eq!(
        items
            .iter()
            .find(|i| i["product_id"] == json!(pack.to_string()))
            .unwrap()["quantity"],
        json!(50)
    );
    assert_eq!(
        items
            .iter()
            .find(|i| i["product_id"] == json!(component.to_string()))
            .unwrap()["quantity"],
        json!(800)
    );

    // A bundle only the guest knows about is copied whole (under the cap),
    // children included.
    let component2 = seed_product(&pool, "simple", "Wheel Beta").await;
    set_levels(&pool, component2, None, 1000).await;
    let pack2 = seed_product(&pool, "bundle", "Street Pack").await;
    seed_bundle_component(&pool, pack2, component2, 4).await;
    let (guest, session) = guest_cart_with_token(&base).await;
    assert_eq!(
        add(&base, &guest, pack2, 20).await.status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        merge(&base, &token, &session).await.status(),
        reqwest::StatusCode::OK
    );
    let items = cart_items(&base, &mine, Some(&token)).await;
    assert_eq!(items.len(), 4);
    assert_eq!(
        items
            .iter()
            .find(|i| i["product_id"] == json!(pack2.to_string()))
            .unwrap()["quantity"],
        json!(20)
    );
    assert_eq!(
        items
            .iter()
            .find(|i| i["product_id"] == json!(component2.to_string()))
            .unwrap()["quantity"],
        json!(80)
    );
}

#[tokio::test]
async fn merge_refuses_bundle_conflicts_atomically() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");

    let component = seed_product(&pool, "simple", "Wheel Alpha").await;
    set_levels(&pool, component, None, 1000).await;
    let pack = seed_product(&pool, "bundle", "Race Pack").await;
    seed_bundle_component(&pool, pack, component, 16).await;

    let token = register_and_login(&base, &pool).await;
    let mine = customer_cart(&base, &token).await;

    // Customer holds the component as a regular line; the guest cart holds
    // the bundle. Merge refuses like the add path, and rolls back whole.
    assert_eq!(
        add_as(&base, &mine, component, 5, &token).await.status(),
        reqwest::StatusCode::OK
    );
    let (guest, session) = guest_cart_with_token(&base).await;
    assert_eq!(
        add(&base, &guest, pack, 2).await.status(),
        reqwest::StatusCode::OK
    );
    let resp = merge(&base, &token, &session).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        error_message(&body),
        "Validation error: A bundle component conflicts with an existing cart item"
    );
    let items = cart_items(&base, &mine, Some(&token)).await;
    assert_eq!(items.len(), 1, "failed merge must roll back completely");
    assert_eq!(items[0]["quantity"], json!(5));
    // The guest cart survives the refused merge (not marked converted).
    let guest_items = cart_items(&base, &guest, None).await;
    assert_eq!(guest_items.len(), 2);

    // Reverse: customer holds the bundle, guest the component as a regular
    // line — same refusal family.
    let token2 = register_and_login(&base, &pool).await;
    let mine2 = customer_cart(&base, &token2).await;
    assert_eq!(
        add_as(&base, &mine2, pack, 2, &token2).await.status(),
        reqwest::StatusCode::OK
    );
    let (guest2, session2) = guest_cart_with_token(&base).await;
    assert_eq!(
        add(&base, &guest2, component, 3).await.status(),
        reqwest::StatusCode::OK
    );
    let resp = merge(&base, &token2, &session2).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        error_message(&body),
        "Validation error: This product already belongs to a bundle in the cart"
    );
    assert_eq!(cart_items(&base, &mine2, Some(&token2)).await.len(), 2);
}

#[tokio::test]
async fn checkout_refuses_line_forced_over_cap() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");

    let id = seed_product(&pool, "simple", "Cap Probe").await;
    set_levels(&pool, id, None, 1000).await;
    let cart_id = guest_cart(&base).await;
    assert_eq!(
        add(&base, &cart_id, id, 50).await.status(),
        reqwest::StatusCode::OK
    );

    // Force the line past the cap directly in the database (legacy data /
    // direct write): checkout initiate must refuse BEFORE any order or
    // reservation exists, with the same fixed cap message.
    sqlx::query("UPDATE cart_items SET quantity = 51 WHERE cart_id = $1")
        .bind(Uuid::parse_str(&cart_id).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let resp = checkout_initiate(&base, &cart_id).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["error"].as_str().unwrap(),
        cap_message("Cap Probe"),
        "checkout backstop must use the fixed cap message"
    );
    let unconverted: bool = sqlx::query_scalar(
        "SELECT order_id IS NULL AND NOT converted_to_order FROM carts WHERE id = $1",
    )
    .bind(Uuid::parse_str(&cart_id).unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(unconverted, "no order may be created from an over-cap line");

    // Back at the cap the backstop does not fire (downstream checkout steps
    // may still refuse for their own reasons — never with the cap message).
    sqlx::query("UPDATE cart_items SET quantity = 50 WHERE cart_id = $1")
        .bind(Uuid::parse_str(&cart_id).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let resp = checkout_initiate(&base, &cart_id).await;
    let body: Value = resp.json().await.unwrap();
    let msg = body["error"].as_str().unwrap_or("");
    assert_ne!(
        msg,
        cap_message("Cap Probe"),
        "cap backstop must not fire at 50"
    );
}
