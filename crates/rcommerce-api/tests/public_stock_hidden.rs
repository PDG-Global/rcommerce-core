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

//! Public stock exposure pins: pages only ever show "In stock" /
//! "Out of stock"; exact counts are internal business data.
//!
//! - Public product list/detail/pack-options JSON carries NO `inventory_quantity`
//!   and an `in_stock` flag derived from inventory_levels (the cart's source),
//!   never from the legacy products counter.
//! - Staff (admin JWT) detail keeps the exact counts, like cost_price.
//! - Customer-facing cart errors reveal no on-hand numbers.
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; in CI a missing database is a
//! failure, not a skip (rcommerce_core::skip_db_test).

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use rcommerce_api::middleware::{client_ip_middleware, optional_auth_middleware};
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
        std::path::PathBuf::from("./test_uploads_public_stock"),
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

/// The public surface exactly as server.rs mounts it: product catalog, auth,
/// guest carts, all under optional auth.
fn public_app(state: AppState) -> Router {
    let routes = Router::new()
        .merge(rcommerce_api::routes::product_router())
        .merge(rcommerce_api::routes::auth_public_router())
        .merge(rcommerce_api::routes::cart_public_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            optional_auth_middleware,
        ));
    Router::new()
        .nest("/api/v1", routes)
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

async fn seed_product(pool: &PgPool, product_type: &str, counter: i32) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO products (id, title, slug, price, inventory_quantity, product_type, is_active) \
         VALUES ($1, $2, $3, 10.00, $4, $5::product_type, true)",
    )
    .bind(id)
    .bind(format!("Stock Hide {id}"))
    .bind(format!("stock-hide-{id}"))
    .bind(counter)
    .bind(product_type)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn seed_variant(pool: &PgPool, product_id: Uuid, counter: i32) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO product_variants (id, product_id, title, price, inventory_quantity) \
         VALUES ($1, $2, $3, 10.00, $4)",
    )
    .bind(id)
    .bind(product_id)
    .bind(format!("Variant {id}"))
    .bind(counter)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn set_levels(pool: &PgPool, product_id: Uuid, variant_id: Option<Uuid>, available: i32) {
    let location_id = Uuid::new_v4();
    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Hide WH', $2)")
        .bind(location_id)
        .bind(format!("HIDE-{}", &location_id.to_string()[..8]))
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

/// No exact-count field anywhere in a public JSON payload.
fn assert_no_count(value: &Value) {
    let text = value.to_string();
    assert!(
        !text.contains("inventory_quantity"),
        "public JSON must not carry inventory_quantity: {text}"
    );
    assert!(
        !text.contains("stock_quantity"),
        "public JSON must not carry stock_quantity: {text}"
    );
}

#[tokio::test]
async fn public_list_and_detail_hide_counts_and_flag_follows_levels() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");

    // The drift case: the legacy counter says 125, the levels say 0.
    let id = seed_product(&pool, "simple", 125).await;
    set_levels(&pool, id, None, 0).await;

    let list: Value = client()
        .get(format!("{base}/products"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_no_count(&list);
    let card = list["products"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == json!(id.to_string()))
        .expect("seeded product in list");
    assert_eq!(
        card["in_stock"],
        json!(false),
        "flag must follow levels, not the counter"
    );

    let detail: Value = client()
        .get(format!("{base}/products/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_no_count(&detail);
    let detail = &detail["product"];
    assert_eq!(detail["in_stock"], json!(false));

    // Levels move to 3 while the counter stays 125: the flag follows levels.
    sqlx::query("UPDATE inventory_levels SET available_quantity = 3 WHERE product_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let detail: Value = client()
        .get(format!("{base}/products/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_no_count(&detail);
    let detail = &detail["product"];
    assert_eq!(detail["in_stock"], json!(true));
    assert_eq!(detail["inventory_quantity"], Value::Null);
}

#[tokio::test]
async fn variant_flags_follow_levels() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");

    let id = seed_product(&pool, "variable", 99).await;
    let v1 = seed_variant(&pool, id, 50).await;
    let v2 = seed_variant(&pool, id, 50).await;
    set_levels(&pool, id, Some(v1), 0).await;
    set_levels(&pool, id, Some(v2), 5).await;

    let detail: Value = client()
        .get(format!("{base}/products/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_no_count(&detail);
    let detail = &detail["product"];
    assert_eq!(detail["in_stock"], json!(true), "any variant available");
    let variants = detail["variants"].as_array().unwrap();
    let find = |vid: Uuid| {
        variants
            .iter()
            .find(|v| v["id"] == json!(vid.to_string()))
            .unwrap()
    };
    assert_eq!(find(v1)["in_stock"], json!(false));
    assert_eq!(find(v2)["in_stock"], json!(true));
}

#[tokio::test]
async fn admin_detail_keeps_counts() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");

    let id = seed_product(&pool, "simple", 125).await;
    set_levels(&pool, id, None, 3).await;

    // Register, promote to admin, log in: the JWT carries role permissions.
    let email = format!("stock-admin-{}@example.com", Uuid::new_v4());
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email,
            "password": "TestPassword123!",
            "first_name": "Stock",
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

    let detail: Value = client()
        .get(format!("{base}/products/{id}"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let detail = &detail["product"];
    assert_eq!(
        detail["inventory_quantity"],
        json!(125),
        "staff keep the exact internal count"
    );
    assert_eq!(detail["in_stock"], json!(true));
}

#[tokio::test]
async fn cart_error_reveals_no_count() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");

    let id = seed_product(&pool, "simple", 125).await;
    // A digit-free title so the no-numbers assertion pins the stock count,
    // not characters of the product name.
    sqlx::query("UPDATE products SET title = 'Stock Hide Probe' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    set_levels(&pool, id, None, 2).await;

    let cart: Value = client()
        .post(format!("{base}/carts/guest"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let cart_id = cart["cart"]["id"].as_str().unwrap();

    let resp = client()
        .post(format!("{base}/carts/{cart_id}/items"))
        .json(&json!({"product_id": id, "quantity": 5}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    let fallback = body.to_string();
    let msg = body["error"]["message"]
        .as_str()
        .or_else(|| body["message"].as_str())
        .unwrap_or(&fallback);
    assert!(
        !msg.chars().any(|c| c.is_ascii_digit()),
        "customer stock error must carry no numbers: {msg}"
    );
    assert!(
        msg.contains("Not enough stock"),
        "unexpected message: {msg}"
    );
}

#[tokio::test]
async fn pack_options_hide_counts() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");

    // A component whose legacy counter (77) disagrees with its levels (4),
    // and a bundle pack needing 2 per pack. The flag must follow the levels
    // — the cart's source — never the counter, in either direction.
    let component = seed_product(&pool, "simple", 77).await;
    sqlx::query("UPDATE products SET inventory_management = true WHERE id = $1")
        .bind(component)
        .execute(&pool)
        .await
        .unwrap();
    set_levels(&pool, component, None, 4).await;
    let pack = seed_product(&pool, "bundle", 0).await;
    sqlx::query(
        "INSERT INTO bundle_components (bundle_product_id, component_product_id, quantity) \
         VALUES ($1, $2, 2)",
    )
    .bind(pack)
    .bind(component)
    .execute(&pool)
    .await
    .unwrap();

    let flag = |expected: bool| {
        let base = base.clone();
        async move {
            let options: Value = client()
                .get(format!("{base}/products/{component}/pack-options"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_no_count(&options);
            let opt = options["options"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["product_id"] == json!(pack.to_string()))
                .expect("pack option present");
            assert_eq!(opt["in_stock"], json!(expected));
        }
    };

    flag(true).await; // 4 level units >= 2 per pack

    // The drift case: counter still says 77, levels say 0 — the cart would
    // refuse, so the flag must be false (no fallback to the counter).
    sqlx::query("UPDATE inventory_levels SET available_quantity = 0 WHERE product_id = $1")
        .bind(component)
        .execute(&pool)
        .await
        .unwrap();
    flag(false).await;

    // One unit left: not enough for a single 2-unit pack.
    sqlx::query("UPDATE inventory_levels SET available_quantity = 1 WHERE product_id = $1")
        .bind(component)
        .execute(&pool)
        .await
        .unwrap();
    flag(false).await;

    // Exactly one pack's worth.
    sqlx::query("UPDATE inventory_levels SET available_quantity = 2 WHERE product_id = $1")
        .bind(component)
        .execute(&pool)
        .await
        .unwrap();
    flag(true).await;
}

#[tokio::test]
async fn bundle_list_and_detail_flag_follows_component_levels() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let state = build_app_state(pool.clone()).await.unwrap();
    let (addr, _h) = serve(public_app(state)).await;
    let base = format!("http://{addr}/api/v1");

    // Component counter 125 (the drift case), levels 0: the bundle must
    // read out-of-stock in both the listing and the detail, because the
    // cart gates on the component's levels, not its counter.
    let component = seed_product(&pool, "simple", 125).await;
    set_levels(&pool, component, None, 0).await;
    let bundle = seed_product(&pool, "bundle", 50).await;
    sqlx::query(
        "INSERT INTO bundle_components (bundle_product_id, component_product_id, quantity) \
         VALUES ($1, $2, 1)",
    )
    .bind(bundle)
    .bind(component)
    .execute(&pool)
    .await
    .unwrap();

    let list: Value = client()
        .get(format!("{base}/products"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_no_count(&list);
    let card = list["products"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == json!(bundle.to_string()))
        .expect("bundle in list");
    assert_eq!(card["in_stock"], json!(false));

    let detail: Value = client()
        .get(format!("{base}/products/{bundle}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_no_count(&detail);
    assert_eq!(detail["product"]["in_stock"], json!(false));

    // Levels reach the per-bundle quantity: the flag flips, counters unmoved.
    sqlx::query("UPDATE inventory_levels SET available_quantity = 1 WHERE product_id = $1")
        .bind(component)
        .execute(&pool)
        .await
        .unwrap();
    let detail: Value = client()
        .get(format!("{base}/products/{bundle}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_no_count(&detail);
    assert_eq!(detail["product"]["in_stock"], json!(true));

    // A bundle with no components is refused by the cart, so it must read
    // out-of-stock regardless of its own counter.
    let empty_bundle = seed_product(&pool, "bundle", 99).await;
    let detail: Value = client()
        .get(format!("{base}/products/{empty_bundle}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_no_count(&detail);
    assert_eq!(detail["product"]["in_stock"], json!(false));
}
