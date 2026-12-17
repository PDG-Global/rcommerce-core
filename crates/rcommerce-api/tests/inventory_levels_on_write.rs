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

//! Product/variant stock writes must reach inventory_levels — the cart gate's
//! source — in the SAME transaction as the product write.
//!
//! Before this fix, a product created through the API with inventory_quantity
//! could never be added to a cart: no route or CLI command wrote the level
//! rows the cart reads (400 "out of stock" on a product showing stock).
//!
//! Pins:
//! - create via API, then add to cart (the acceptance test); zero stock refuses
//! - update up/down reaches the cart
//! - update derives the claim from COMMITTED reservations and heals a drifted
//!   reserved counter in the same write (available = N − committed sum)
//! - N below the committed claim stores negative available; the cart refuses
//! - a real commit AFTER an update applies its delta (available+reserved = N)
//! - variant create writes the variant's level (Variable cart gate reads it)
//! - multi-location: N is the DEFAULT location's on-hand; other rows untouched
//! - the Woo importer's absolute SET after create does not double-count
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; in CI a missing database is a
//! failure, not a skip (rcommerce_core::skip_db_test).

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use rcommerce_api::middleware::{
    admin_middleware, auth_middleware, client_ip_middleware, optional_auth_middleware,
};
use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::config::RateLimitConfig;
use rcommerce_core::inventory::{InventoryConfig, InventoryService, StockReservation};
use rcommerce_core::models::{CreateVariantRequest, Currency, InventoryPolicy};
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
        std::path::PathBuf::from("./test_uploads_levels"),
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

/// The surface as server.rs mounts it: public + optional-auth, auth-required
/// cart group, and the admin product group behind admin_middleware.
fn app(state: AppState) -> Router {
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
    let admin = Router::new()
        .merge(rcommerce_api::routes::product_admin_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admin_middleware,
        ));
    Router::new()
        .nest("/api/v1", routes.merge(protected).merge(admin))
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

async fn admin_token(base: &str, pool: &PgPool) -> String {
    let email = format!("levels-admin-{}@example.com", Uuid::new_v4());
    let password = "LevelsTestPass123!";
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email, "password": password,
            "first_name": "Levels", "last_name": "Admin"
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "register: {}",
        resp.text().await.unwrap()
    );
    sqlx::query("UPDATE customers SET email_verified = true, role = 'admin' WHERE email = $1")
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
    assert!(
        resp.status().is_success(),
        "login: {}",
        resp.text().await.unwrap()
    );
    let body: Value = resp.json().await.unwrap();
    body["access_token"].as_str().unwrap().to_string()
}

fn product_json(title: &str, stock: i32, product_type: &str) -> Value {
    json!({
        "title": title,
        "slug": format!("levels-{}", Uuid::new_v4()),
        "product_type": product_type,
        "price": "10.00",
        "currency": "USD",
        "inventory_quantity": stock,
        "inventory_policy": "Deny",
        "inventory_management": true,
        "continues_selling_when_out_of_stock": false,
        "requires_shipping": true,
        "is_active": true,
        "is_featured": false
    })
}

async fn create_product_api(base: &str, token: &str, title: &str, stock: i32) -> Uuid {
    let resp = client()
        .post(format!("{base}/products"))
        .bearer_auth(token)
        .json(&product_json(title, stock, "Simple"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "create: {}", resp.text().await.unwrap());
    let body: Value = resp.json().await.unwrap();
    Uuid::parse_str(body["id"].as_str().unwrap()).unwrap()
}

async fn update_stock_api(base: &str, token: &str, product: Uuid, stock: i32) {
    let resp = client()
        .put(format!("{base}/products/{product}"))
        .bearer_auth(token)
        .json(&json!({"inventory_quantity": stock}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "update: {}",
        resp.text().await.unwrap()
    );
}

async fn guest_cart(base: &str) -> String {
    let cart: Value = client()
        .post(format!("{base}/carts/guest"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    cart["cart"]["id"].as_str().unwrap().to_string()
}

async fn add(base: &str, cart: &str, product: Uuid, quantity: i32) -> reqwest::Response {
    client()
        .post(format!("{base}/carts/{cart}/items"))
        .json(&json!({"product_id": product, "quantity": quantity}))
        .send()
        .await
        .unwrap()
}

async fn add_variant(
    base: &str,
    cart: &str,
    product: Uuid,
    variant: Uuid,
    quantity: i32,
) -> reqwest::Response {
    client()
        .post(format!("{base}/carts/{cart}/items"))
        .json(&json!({"product_id": product, "variant_id": variant, "quantity": quantity}))
        .send()
        .await
        .unwrap()
}

/// The default location exactly as the write path resolves it.
async fn default_location(pool: &PgPool) -> Uuid {
    sqlx::query_scalar(
        "SELECT id FROM inventory_locations WHERE is_active = true ORDER BY created_at LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn levels(
    pool: &PgPool,
    product: Uuid,
    variant: Option<Uuid>,
    location: Uuid,
) -> Option<(i32, i32)> {
    sqlx::query_as(
        "SELECT available_quantity, reserved_quantity FROM inventory_levels \
         WHERE product_id = $1 AND variant_id IS NOT DISTINCT FROM $2 AND location_id = $3",
    )
    .bind(product)
    .bind(variant)
    .bind(location)
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// Minimal paid order + a reservation in the given status. For 'committed'
/// the level counters are moved the way commit_reservation moves them
/// (available −q, reserved +q); callers may drift them afterwards.
async fn order_with_reservation(
    pool: &PgPool,
    product: Uuid,
    location: Uuid,
    quantity: i32,
    status: &str,
) -> Uuid {
    let customer_id = Uuid::new_v4();
    let order_id = Uuid::new_v4();
    let reservation_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency) \
         VALUES ($1, $2, 'Levels', 'Buyer', 'USD')",
    )
    .bind(customer_id)
    .bind(format!("levels-{customer_id}@example.com"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) \
         VALUES ($1, $2, $3, 'levels@example.com', 'USD', 40, 40, 'confirmed', 'paid', 'pending')",
    )
    .bind(order_id)
    .bind(format!("LVL-{order_id}"))
    .bind(customer_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO stock_reservations (id, product_id, location_id, order_id, quantity, status, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6::reservation_status, NOW() + INTERVAL '30 minutes')",
    )
    .bind(reservation_id)
    .bind(product)
    .bind(location)
    .bind(order_id)
    .bind(quantity)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    if status == "committed" {
        sqlx::query(
            "UPDATE inventory_levels SET available_quantity = available_quantity - $1, \
             reserved_quantity = reserved_quantity + $1 \
             WHERE product_id = $2 AND location_id = $3 AND variant_id IS NULL",
        )
        .bind(quantity)
        .bind(product)
        .bind(location)
        .execute(pool)
        .await
        .unwrap();
    }
    reservation_id
}

// ============================================================================
// Create
// ============================================================================

/// THE acceptance pin: a product created through the API with stock can be
/// added to a cart. Red without the level write in create_with_request.
#[tokio::test]
async fn create_via_api_then_add_to_cart() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    let product = create_product_api(&base, &token, "Levels Create", 7).await;
    let location = default_location(&pool).await;
    assert_eq!(
        levels(&pool, product, None, location).await,
        Some((7, 0)),
        "create must seed the default location's level"
    );

    let cart = guest_cart(&base).await;
    assert_eq!(add(&base, &cart, product, 3).await.status(), 200);
    // Above the seeded stock the cart still refuses (no count in the message).
    let other = guest_cart(&base).await;
    let resp = add(&base, &other, product, 8).await;
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn create_with_zero_stock_is_refused_and_writes_no_row() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    let product = create_product_api(&base, &token, "Levels Zero", 0).await;
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM inventory_levels WHERE product_id = $1")
            .bind(product)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, 0, "zero stock needs no level row");
    let cart = guest_cart(&base).await;
    assert_eq!(add(&base, &cart, product, 1).await.status(), 400);
}

// ============================================================================
// Update
// ============================================================================

/// A product created with zero stock has no level row: the first update
/// takes the INSERT path. The product-row lock serializes concurrent
/// writers there — the NULL-variant unique index cannot stop a double
/// insert on its own.
#[tokio::test]
async fn update_from_zero_stock_inserts_the_level_row() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    let product = create_product_api(&base, &token, "Levels Zero Then Stock", 0).await;
    let location = default_location(&pool).await;
    assert_eq!(levels(&pool, product, None, location).await, None);

    update_stock_api(&base, &token, product, 5).await;
    assert_eq!(
        levels(&pool, product, None, location).await,
        Some((5, 0)),
        "the first update must insert the level row"
    );
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 5)
            .await
            .status(),
        200
    );
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 6)
            .await
            .status(),
        400
    );
}

/// Two CONCURRENT first-stock updates on a product with no level row must
/// not double-insert (the NULL-variant unique index would allow it): the
/// product lock serializes the check-then-insert, leaving exactly one row.
#[tokio::test]
async fn concurrent_first_stock_updates_write_one_level_row() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    let product = create_product_api(&base, &token, "Levels Race", 0).await;
    let location = default_location(&pool).await;
    assert_eq!(levels(&pool, product, None, location).await, None);

    // Both updates race for the missing row with the same on-hand count.
    tokio::join!(
        update_stock_api(&base, &token, product, 5),
        update_stock_api(&base, &token, product, 5)
    );

    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM inventory_levels WHERE product_id = $1 AND variant_id IS NULL",
    )
    .bind(product)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows, 1,
        "concurrent first writes must not double-insert the row"
    );
    assert_eq!(levels(&pool, product, None, location).await, Some((5, 0)));
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 5)
            .await
            .status(),
        200
    );
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 6)
            .await
            .status(),
        400
    );
}

#[tokio::test]
async fn update_stock_via_api_reaches_the_cart_up_and_down() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    let product = create_product_api(&base, &token, "Levels Update", 2).await;
    let cart = guest_cart(&base).await;
    assert_eq!(add(&base, &cart, product, 2).await.status(), 200);
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 3)
            .await
            .status(),
        400
    );

    update_stock_api(&base, &token, product, 9).await;
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 9)
            .await
            .status(),
        200
    );

    update_stock_api(&base, &token, product, 1).await;
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 2)
            .await
            .status(),
        400
    );
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 1)
            .await
            .status(),
        200
    );
}

/// A reserved counter can drift far above the claim actually committed.
/// An admin stock write must derive the claim from the committed reservations
/// and heal the counter — not trust it.
#[tokio::test]
async fn update_heals_a_drifted_reserved_counter() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    let product = create_product_api(&base, &token, "Levels Drift", 10).await;
    let location = default_location(&pool).await;
    order_with_reservation(&pool, product, location, 4, "committed").await;
    // Drift the counter far above the real claim.
    sqlx::query(
        "UPDATE inventory_levels SET reserved_quantity = 999 \
         WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL",
    )
    .bind(product)
    .bind(location)
    .execute(&pool)
    .await
    .unwrap();

    update_stock_api(&base, &token, product, 10).await;
    assert_eq!(
        levels(&pool, product, None, location).await,
        Some((6, 4)),
        "available = N − committed sum; the drifted counter is healed"
    );
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 6)
            .await
            .status(),
        200
    );
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 7)
            .await
            .status(),
        400
    );
}

/// N below the committed claim is an honest oversold state: negative
/// available (no CHECK in the schema), cart refuses. No silent clamp.
#[tokio::test]
async fn update_below_committed_stores_negative_and_cart_refuses() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    let product = create_product_api(&base, &token, "Levels Oversold", 10).await;
    let location = default_location(&pool).await;
    order_with_reservation(&pool, product, location, 4, "committed").await;

    update_stock_api(&base, &token, product, 2).await;
    assert_eq!(
        levels(&pool, product, None, location).await,
        Some((-2, 4)),
        "2 on hand against a 4-unit committed claim = −2 available"
    );
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 1)
            .await
            .status(),
        400
    );
}

/// ACTIVE checkout holds are deliberately NOT subtracted: in this model
/// they never decremented available (commit is the hard claim). An admin
/// stock write with an open hold leaves available == N and the reserved
/// counter untouched — otherwise busy checkouts would quietly undersell.
#[tokio::test]
async fn update_does_not_subtract_active_holds() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    let product = create_product_api(&base, &token, "Levels Active Hold", 10).await;
    let location = default_location(&pool).await;
    // An open (uncommitted) checkout hold of 4 units.
    order_with_reservation(&pool, product, location, 4, "active").await;

    update_stock_api(&base, &token, product, 7).await;
    assert_eq!(
        levels(&pool, product, None, location).await,
        Some((7, 0)),
        "active holds are not a claim on the level row: available == N, reserved unchanged"
    );
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 7)
            .await
            .status(),
        200
    );
}

/// A real reserve+commit AFTER an admin update applies its delta on top of
/// the absolute set: available+reserved still equals the admin's on-hand.
#[tokio::test]
async fn commit_after_update_applies_its_delta() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let inventory = state.inventory_service.clone();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    let product = create_product_api(&base, &token, "Levels Commit", 10).await;
    let location = default_location(&pool).await;
    update_stock_api(&base, &token, product, 10).await;

    // A real order fixture, then the live reserve + commit path.
    let customer_id = Uuid::new_v4();
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency) \
         VALUES ($1, $2, 'Levels', 'Buyer', 'USD')",
    )
    .bind(customer_id)
    .bind(format!("levels-{customer_id}@example.com"))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) \
         VALUES ($1, $2, $3, 'levels@example.com', 'USD', 40, 40, 'confirmed', 'paid', 'pending')",
    )
    .bind(order_id)
    .bind(format!("LVL-{order_id}"))
    .bind(customer_id)
    .execute(&pool)
    .await
    .unwrap();
    let reservation = inventory
        .reserve_stock(StockReservation::new(
            product,
            None,
            location,
            Some(order_id),
            4,
            chrono::Utc::now() + chrono::Duration::minutes(30),
        ))
        .await
        .unwrap();
    assert!(inventory.commit_reservation(reservation.id).await.unwrap());

    assert_eq!(
        levels(&pool, product, None, location).await,
        Some((6, 4)),
        "commit delta lands on top of the absolute set; sum stays 10"
    );
}

// ============================================================================
// Variants
// ============================================================================

/// Variant stock is what the cart gate reads for Variable products; the
/// variant create path must seed the variant's level row.
#[tokio::test]
async fn variant_create_writes_the_variant_level() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let product_service = state.product_service.clone();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    // Variable product via the API (product-level stock 0), variant via the
    // shared service path (the CLI's path; no HTTP variant route exists).
    let resp = client()
        .post(format!("{base}/products"))
        .bearer_auth(&token)
        .json(&product_json("Levels Variable", 0, "Variable"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let body: Value = resp.json().await.unwrap();
    let product = Uuid::parse_str(body["id"].as_str().unwrap()).unwrap();

    let variant = product_service
        .create_variant(CreateVariantRequest {
            product_id: product,
            title: "Medium".to_string(),
            sku: None,
            gtin: None,
            price: rust_decimal::Decimal::new(1000, 2),
            compare_at_price: None,
            cost_price: None,
            currency: Currency::USD,
            inventory_quantity: 5,
            inventory_policy: InventoryPolicy::Deny,
            weight: None,
            weight_unit: None,
            requires_shipping: true,
            is_active: true,
            pack_size: None,
        })
        .await
        .unwrap();

    let location = default_location(&pool).await;
    assert_eq!(
        levels(&pool, product, Some(variant.id), location).await,
        Some((5, 0)),
        "variant create must seed the variant's level"
    );
    let cart = guest_cart(&base).await;
    assert_eq!(
        add_variant(&base, &cart, product, variant.id, 3)
            .await
            .status(),
        200
    );
    assert_eq!(
        add_variant(&base, &guest_cart(&base).await, product, variant.id, 6)
            .await
            .status(),
        400
    );
}

/// The importer/CLI multi-option variant path seeds levels too.
#[tokio::test]
async fn variant_with_options_create_writes_the_variant_level() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let repo = ProductRepository::new(Database::new(pool.clone()));
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    let resp = client()
        .post(format!("{base}/products"))
        .bearer_auth(&token)
        .json(&product_json("Levels Options", 0, "Variable"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let body: Value = resp.json().await.unwrap();
    let product = Uuid::parse_str(body["id"].as_str().unwrap()).unwrap();
    repo.create_option(product, "Size", 0).await.unwrap();

    let (variant, _values) = repo
        .create_variant_with_options(
            CreateVariantRequest {
                product_id: product,
                title: "Large".to_string(),
                sku: None,
                gtin: None,
                price: rust_decimal::Decimal::new(1000, 2),
                compare_at_price: None,
                cost_price: None,
                currency: Currency::USD,
                inventory_quantity: 6,
                inventory_policy: InventoryPolicy::Deny,
                weight: None,
                weight_unit: None,
                requires_shipping: true,
                is_active: true,
                pack_size: None,
            },
            &[("Size".to_string(), "Large".to_string())],
        )
        .await
        .unwrap();

    let location = default_location(&pool).await;
    assert_eq!(
        levels(&pool, product, Some(variant.id), location).await,
        Some((6, 0)),
        "with-options variant create must seed the variant's level"
    );
    assert_eq!(
        add_variant(&base, &guest_cart(&base).await, product, variant.id, 6)
            .await
            .status(),
        200
    );
    assert_eq!(
        add_variant(&base, &guest_cart(&base).await, product, variant.id, 7)
            .await
            .status(),
        400
    );
}

// ============================================================================
// Multi-location + importer interaction
// ============================================================================

/// N is the DEFAULT location's on-hand. Rows at other locations are managed
/// by inventory tools, not the product stock field, and stay untouched; the
/// cart gate sums all locations.
#[tokio::test]
async fn multi_location_update_touches_only_the_default() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    let product = create_product_api(&base, &token, "Levels Multi", 3).await;
    let default = default_location(&pool).await;

    // A second location with its own level row (5 units).
    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Levels WH2', $2)")
        .bind(other)
        .bind(format!("LV2-{}", &other.to_string()[..8]))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, incoming_quantity) \
         VALUES ($1, $2, NULL, $3, 5, 0)",
    )
    .bind(Uuid::new_v4())
    .bind(product)
    .bind(other)
    .execute(&pool)
    .await
    .unwrap();

    update_stock_api(&base, &token, product, 8).await;
    assert_eq!(levels(&pool, product, None, default).await, Some((8, 0)));
    assert_eq!(
        levels(&pool, product, None, other).await,
        Some((5, 0)),
        "other locations are untouched by the product stock field"
    );
    // Cart gate sums locations: 8 + 5 = 13.
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 13)
            .await
            .status(),
        200
    );
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 14)
            .await
            .status(),
        400
    );
}

/// The importer's level write since #97, through the REAL shared helper
/// (`set_level_on_hand_at_tx`, public for this pin — #125): derive available
/// from the committed reservations, heal reserved, product row locked first
/// (#124). Returns the level-row count for the key: 1 = the create-time row
/// was SET, not duplicated (the hand-written SQL this replaced could not
/// catch a change to the importer's actual statement).
async fn importer_shape_reimport(pool: &PgPool, product: Uuid, location: Uuid, qty: i32) -> u64 {
    let mut tx = pool.begin().await.unwrap();
    rcommerce_core::repository::postgres::product_repository::set_level_on_hand_at_tx(
        &mut tx, product, None, location, qty,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM inventory_levels \
         WHERE product_id = $1 AND variant_id IS NULL AND location_id = $2",
    )
    .bind(product)
    .bind(location)
    .fetch_one(pool)
    .await
    .unwrap() as u64
}

/// The Woo importer's level write AFTER the create's committed row
/// (woo.rs: create_with_request → create_inventory_level). The create-time row
/// must not be double-counted, and since #97 a re-import must not hand committed
/// stock back to available (oversell against paid orders).
#[tokio::test]
async fn importer_reimport_after_create_derives_from_committed() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let base = base_url(state).await;
    let token = admin_token(&base, &pool).await;

    let product = create_product_api(&base, &token, "Levels Import", 7).await;
    let location = default_location(&pool).await;

    // First import, no reservations: the create-time row is SET, not duplicated.
    let updated = importer_shape_reimport(&pool, product, location, 7).await;
    assert_eq!(updated, 1, "the create-time row must exist to be SET");
    assert_eq!(levels(&pool, product, None, location).await, Some((7, 0)));
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 7)
            .await
            .status(),
        200
    );
    assert_eq!(
        add(&base, &guest_cart(&base).await, product, 8)
            .await
            .status(),
        400
    );

    // A committed claim of 4, then re-import the same on-hand 7: available must
    // stay 7 − 4 = 3, not jump back to 7 (which would oversell against the order).
    order_with_reservation(&pool, product, location, 4, "committed").await;
    importer_shape_reimport(&pool, product, location, 7).await;
    assert_eq!(
        levels(&pool, product, None, location).await,
        Some((3, 4)),
        "re-import keeps available = on_hand − committed; reserved healed to the claim"
    );
}
