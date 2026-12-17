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

//! Disposable e-mail domains are refused wherever a customer offers a new
//! address, through the real `/api/v1` router:
//!
//! - POST /auth/register
//! - POST /checkout/complete (guest and signed-in, for a new address)
//! - POST /newsletter/subscribe
//! - POST /contact
//!
//! Each refusal is a 400 carrying only "Please use a permanent email
//! address", and nothing is stored. Normal providers pass. Not refused, by
//! design: password-reset requests (same generic answer for every address),
//! a signed-in customer reusing the address already on their account, and
//! operators (admin JWT) at checkout. `[disposable_email]` is honoured: the
//! switch, the extra blocklist and the allowlist (which wins).
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; in CI a missing database is a
//! failure, not a skip (rcommerce_core::skip_db_test).

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use reqwest::StatusCode;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::config::{DisposableEmailConfig, RateLimitConfig};
use rcommerce_core::disposable_email::PERMANENT_EMAIL_REQUIRED;
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::models::CustomerRole;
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

/// Disposable addresses: listed domains, a subdomain, odd case and the
/// full-width (IDNA-mapped) form. Trailing-dot domains are covered by the
/// unit tests; most of these routes already refuse them as malformed.
const BLOCKED: &[&str] = &[
    "mailinator.com",
    "inbox.mailinator.com",
    "GuerrillaMail.COM",
    "yopmail.com",
    "ｍａｉｌｉｎａｔｏｒ。ｃｏｍ",
];

/// Everyday providers that must keep working.
const NORMAL: &[&str] = &["gmail.com", "outlook.com", "qq.com", "163.com"];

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

async fn build_app_state(pool: PgPool, policy: DisposableEmailConfig) -> AppState {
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
        std::path::PathBuf::from("./test_uploads_disposable_email"),
        "http://localhost:8080/uploads".to_string(),
    )
    .unwrap();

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
    .with_rate_limiting(RateLimitConfig::default())
    .with_disposable_email(policy);

    AppState::new(params).await
}

/// A running server on the real `/api/v1` router with the given policy.
struct TestApp {
    pool: PgPool,
    state: AppState,
    base: String,
    client: reqwest::Client,
}

impl TestApp {
    async fn start(policy: DisposableEmailConfig) -> Option<Self> {
        let pool = test_pool().await?;
        let state = build_app_state(pool.clone(), policy).await;
        let app: Router = Router::new()
            .nest("/api/v1", rcommerce_api::server::api_routes(state.clone()))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .no_proxy()
            .build()
            .unwrap();
        Some(Self {
            pool,
            state,
            base: format!("http://{addr}/api/v1"),
            client,
        })
    }

    async fn post(&self, path: &str, body: Value, bearer: Option<&str>) -> (StatusCode, Value) {
        let mut request = self.client.post(format!("{}{path}", self.base)).json(&body);
        if let Some(token) = bearer {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        let json = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, json)
    }
}

fn unique_local() -> String {
    format!("de-{}", Uuid::new_v4().simple())
}

fn error_message(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .or_else(|| body["error"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// The refusal: 400, the one public sentence, and nothing more.
fn assert_refused(what: &str, status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: {body}");
    let message = error_message(body);
    assert!(
        message == PERMANENT_EMAIL_REQUIRED
            || message == format!("Validation error: {PERMANENT_EMAIL_REQUIRED}"),
        "{what}: unexpected message {body}"
    );
    let text = body.to_string().to_lowercase();
    for leak in [
        "disposable",
        "blocklist",
        "allowlist",
        "mailinator",
        "guerrilla",
        "yopmail",
    ] {
        assert!(
            !text.contains(leak),
            "{what}: answer reveals {leak:?}: {body}"
        );
    }
}

fn assert_not_refused(what: &str, body: &Value) {
    assert!(
        !error_message(body).contains(PERMANENT_EMAIL_REQUIRED),
        "{what}: refused a normal address: {body}"
    );
}

async fn customer_count(pool: &PgPool, email: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM customers WHERE LOWER(email) = LOWER($1)")
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap()
}

// =============================================================================
// Registration
// =============================================================================

async fn register(app: &TestApp, email: &str) -> (StatusCode, Value) {
    app.post(
        "/auth/register",
        json!({
            "email": email,
            "password": "correct-horse-battery",
            "first_name": "Test",
            "last_name": "Customer",
        }),
        None,
    )
    .await
}

#[tokio::test]
async fn registration_refuses_disposable_domains_and_accepts_normal_ones() {
    let Some(app) = TestApp::start(DisposableEmailConfig::default()).await else {
        return;
    };

    for domain in BLOCKED {
        let email = format!("{}@{domain}", unique_local());
        let (status, body) = register(&app, &email).await;
        assert_refused(&format!("register {email}"), status, &body);
        assert_eq!(customer_count(&app.pool, &email).await, 0, "{email} stored");
    }

    for domain in NORMAL {
        let email = format!("{}@{domain}", unique_local());
        let (status, body) = register(&app, &email).await;
        assert_eq!(status, StatusCode::CREATED, "register {email}: {body}");
        assert_eq!(customer_count(&app.pool, &email).await, 1);
    }
}

// =============================================================================
// Newsletter
// =============================================================================

#[tokio::test]
async fn newsletter_refuses_disposable_domains_and_accepts_normal_ones() {
    let Some(app) = TestApp::start(DisposableEmailConfig::default()).await else {
        return;
    };
    let subscribed = |email: String| {
        let pool = app.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM newsletter_subscribers WHERE LOWER(email) = LOWER($1)",
            )
            .bind(email)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };

    for domain in BLOCKED {
        let email = format!("{}@{domain}", unique_local());
        let (status, body) = app
            .post("/newsletter/subscribe", json!({ "email": email }), None)
            .await;
        assert_refused(&format!("newsletter {email}"), status, &body);
        assert_eq!(subscribed(email.clone()).await, 0, "{email} stored");
    }

    for domain in NORMAL {
        let email = format!("{}@{domain}", unique_local());
        let (status, body) = app
            .post("/newsletter/subscribe", json!({ "email": email }), None)
            .await;
        assert_eq!(status, StatusCode::OK, "newsletter {email}: {body}");
        assert_eq!(subscribed(email).await, 1);
    }
}

// =============================================================================
// Contact form
// =============================================================================

fn contact_body(email: &str) -> Value {
    json!({
        "topic": "other",
        "name": "Test Customer",
        "email": email,
        "message": "Hello, a question about an order.",
    })
}

#[tokio::test]
async fn contact_form_refuses_disposable_domains() {
    // The contact form allows 5 submissions per IP per hour, and every
    // request in this test comes from 127.0.0.1 — one app per test keeps
    // the budgets apart.
    let Some(app) = TestApp::start(DisposableEmailConfig::default()).await else {
        return;
    };
    for domain in BLOCKED {
        let email = format!("{}@{domain}", unique_local());
        let (status, body) = app.post("/contact", contact_body(&email), None).await;
        assert_refused(&format!("contact {email}"), status, &body);
    }
}

#[tokio::test]
async fn contact_form_accepts_normal_domains() {
    let Some(app) = TestApp::start(DisposableEmailConfig::default()).await else {
        return;
    };
    for domain in NORMAL {
        let email = format!("{}@{domain}", unique_local());
        let (status, body) = app.post("/contact", contact_body(&email), None).await;
        // Past every input check: this test state has no mail transport, so
        // the form answers "unavailable" only once the input was accepted.
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "contact {email}: {body}"
        );
        assert_eq!(body["error"], "Contact form unavailable", "{body}");
    }
}

// =============================================================================
// Checkout (order creation)
// =============================================================================

fn address() -> Value {
    json!({
        "id": Uuid::nil(),
        "customer_id": Uuid::nil(),
        "first_name": "Test",
        "last_name": "Buyer",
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

async fn seed_stocked_product(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO products (id, title, slug, price, inventory_quantity, product_type, is_active) \
         VALUES ($1, $2, $3, 10.00, 1000, 'simple'::product_type, true)",
    )
    .bind(id)
    .bind(format!("Disposable Email Test {id}"))
    .bind(format!("disposable-email-test-{id}"))
    .execute(pool)
    .await
    .unwrap();
    // Orders reserve stock at the first active location.
    let existing: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM inventory_locations WHERE is_active = true ORDER BY created_at LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .unwrap();
    let location_id = match existing {
        Some(id) => id,
        None => {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'DE WH', $2)",
            )
            .bind(id)
            .bind(format!("DE-{}", &id.simple().to_string()[..8]))
            .execute(pool)
            .await
            .unwrap();
            id
        }
    };
    sqlx::query(
        "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, incoming_quantity) \
         VALUES ($1, $2, NULL, $3, 1000, 0)",
    )
    .bind(Uuid::new_v4())
    .bind(id)
    .bind(location_id)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// A guest cart holding one item, initiated, with its first shipping rate.
async fn ready_cart(app: &TestApp, product_id: Uuid) -> (Uuid, Value) {
    let (status, cart) = app.post("/carts/guest", json!({}), None).await;
    assert!(status.is_success(), "{cart}");
    let cart_id: Uuid = cart["cart"]["id"].as_str().unwrap().parse().unwrap();

    let (status, body) = app
        .post(
            &format!("/carts/{cart_id}/items"),
            json!({"product_id": product_id, "quantity": 1}),
            None,
        )
        .await;
    assert!(status.is_success(), "{body}");

    let (status, body) = app
        .post(
            "/checkout/initiate",
            json!({
                "cart_id": cart_id,
                "shipping_address": address(),
                "billing_address": null,
                "currency": "USD"
            }),
            None,
        )
        .await;
    assert!(status.is_success(), "{body}");
    let rate = body["available_shipping_rates"][0].clone();
    assert!(!rate.is_null(), "{body}");
    (cart_id, rate)
}

async fn complete(
    app: &TestApp,
    cart_id: Uuid,
    rate: &Value,
    email: &str,
    bearer: Option<&str>,
) -> (StatusCode, Value) {
    app.post(
        "/checkout/complete",
        json!({
            "cart_id": cart_id,
            "shipping_address": address(),
            "billing_address": null,
            "payment_method": {"type": "stripe_elements"},
            "customer_email": email,
            "selected_shipping_rate": rate,
        }),
        bearer,
    )
    .await
}

async fn order_count(pool: &PgPool, email: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM orders WHERE LOWER(customer_email) = LOWER($1)")
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A verified customer seeded directly (as if created before the check
/// existed), with an access token.
async fn seeded_customer(app: &TestApp, email: &str, role: CustomerRole) -> String {
    let id = Uuid::new_v4();
    let role_name = match role {
        CustomerRole::Admin => "admin",
        CustomerRole::Manager => "manager",
        CustomerRole::Customer => "customer",
    };
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency, email_verified, role) \
         VALUES ($1, $2, 'Existing', 'Customer', 'USD', true, $3::customer_role)",
    )
    .bind(id)
    .bind(email)
    .bind(role_name)
    .execute(&app.pool)
    .await
    .unwrap();
    app.state
        .auth_service
        .generate_access_token(id, email, &role)
        .unwrap()
}

#[tokio::test]
async fn guest_checkout_refuses_disposable_domains_and_accepts_normal_ones() {
    let Some(app) = TestApp::start(DisposableEmailConfig::default()).await else {
        return;
    };
    let product_id = seed_stocked_product(&app.pool).await;

    for domain in BLOCKED {
        let (cart_id, rate) = ready_cart(&app, product_id).await;
        let email = format!("{}@{domain}", unique_local());
        let (status, body) = complete(&app, cart_id, &rate, &email, None).await;
        assert_refused(&format!("checkout {email}"), status, &body);
        assert_eq!(order_count(&app.pool, &email).await, 0, "{email} ordered");
    }

    for domain in NORMAL {
        let (cart_id, rate) = ready_cart(&app, product_id).await;
        let email = format!("{}@{domain}", unique_local());
        let (status, body) = complete(&app, cart_id, &rate, &email, None).await;
        assert!(status.is_success(), "checkout {email}: {status} {body}");
        assert_eq!(order_count(&app.pool, &email).await, 1, "{email}: {body}");
    }
}

#[tokio::test]
async fn signed_in_checkout_keeps_the_account_address_but_refuses_a_new_disposable_one() {
    let Some(app) = TestApp::start(DisposableEmailConfig::default()).await else {
        return;
    };
    let product_id = seed_stocked_product(&app.pool).await;

    // An account that predates the check, on a disposable domain.
    let existing = format!("{}@mailinator.com", unique_local());
    let token = seeded_customer(&app, &existing, CustomerRole::Customer).await;

    // Its own stored address (any case) still checks out.
    let (cart_id, rate) = ready_cart(&app, product_id).await;
    let (status, body) =
        complete(&app, cart_id, &rate, &existing.to_uppercase(), Some(&token)).await;
    assert!(status.is_success(), "own address: {status} {body}");
    assert_eq!(order_count(&app.pool, &existing).await, 1);

    // A different disposable address is new input and is refused.
    let other = format!("{}@yopmail.com", unique_local());
    let (cart_id, rate) = ready_cart(&app, product_id).await;
    let (status, body) = complete(&app, cart_id, &rate, &other, Some(&token)).await;
    assert_refused("signed-in, new disposable address", status, &body);
    assert_eq!(order_count(&app.pool, &other).await, 0);

    // A signed-in customer on a normal domain is refused a disposable one.
    let normal = format!("{}@gmail.com", unique_local());
    let token = seeded_customer(&app, &normal, CustomerRole::Customer).await;
    let other = format!("{}@foo.mailinator.com", unique_local());
    let (cart_id, rate) = ready_cart(&app, product_id).await;
    let (status, body) = complete(&app, cart_id, &rate, &other, Some(&token)).await;
    assert_refused(
        "signed-in normal account, disposable address",
        status,
        &body,
    );
}

#[tokio::test]
async fn operator_checkout_may_use_any_address() {
    let Some(app) = TestApp::start(DisposableEmailConfig::default()).await else {
        return;
    };
    let product_id = seed_stocked_product(&app.pool).await;
    let admin = format!("{}@example.com", unique_local());
    let token = seeded_customer(&app, &admin, CustomerRole::Admin).await;

    let email = format!("{}@mailinator.com", unique_local());
    let (cart_id, rate) = ready_cart(&app, product_id).await;
    let (status, body) = complete(&app, cart_id, &rate, &email, Some(&token)).await;
    assert!(status.is_success(), "admin checkout: {status} {body}");
    assert_eq!(order_count(&app.pool, &email).await, 1);
}

// =============================================================================
// Password reset: deliberately not refused, and no new signal
// =============================================================================

#[tokio::test]
async fn password_reset_answers_disposable_addresses_like_any_other() {
    let Some(app) = TestApp::start(DisposableEmailConfig::default()).await else {
        return;
    };
    let unknown_normal = format!("{}@gmail.com", unique_local());
    let (normal_status, normal_body) = app
        .post(
            "/auth/password-reset",
            json!({ "email": unknown_normal }),
            None,
        )
        .await;
    assert_eq!(normal_status, StatusCode::OK, "{normal_body}");

    for domain in BLOCKED {
        let email = format!("{}@{domain}", unique_local());
        let (status, body) = app
            .post("/auth/password-reset", json!({ "email": email }), None)
            .await;
        assert_eq!(status, normal_status, "{email}: {body}");
        assert_eq!(
            body, normal_body,
            "{email}: answer differs from a normal one"
        );
    }

    // An account on a disposable domain that predates the check can still
    // recover access.
    let existing = format!("{}@mailinator.com", unique_local());
    seeded_customer(&app, &existing, CustomerRole::Customer).await;
    let (status, body) = app
        .post("/auth/password-reset", json!({ "email": existing }), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["message"], normal_body["message"]);
}

// =============================================================================
// Operator configuration
// =============================================================================

#[tokio::test]
async fn switched_off_policy_accepts_disposable_domains() {
    let Some(app) = TestApp::start(DisposableEmailConfig {
        enabled: false,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let email = format!("{}@mailinator.com", unique_local());
    let (status, body) = register(&app, &email).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let email = format!("{}@yopmail.com", unique_local());
    let (status, body) = app
        .post("/newsletter/subscribe", json!({ "email": email }), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn operator_lists_extend_and_override_the_builtin_list() {
    let Some(app) = TestApp::start(DisposableEmailConfig {
        enabled: true,
        blocked_domains: vec!["burner.example".to_string()],
        allowed_domains: vec!["mailinator.com".to_string()],
    })
    .await
    else {
        return;
    };

    // Extra blocklist entry, and its subdomains.
    for domain in ["burner.example", "mx.burner.example"] {
        let email = format!("{}@{domain}", unique_local());
        let (status, body) = register(&app, &email).await;
        assert_refused(&format!("register {email}"), status, &body);
    }

    // Allowlisted: accepted although the built-in list names it.
    let email = format!("{}@mailinator.com", unique_local());
    let (status, body) = register(&app, &email).await;
    assert_not_refused("allowlisted register", &body);
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // The rest of the built-in list still applies.
    let email = format!("{}@yopmail.com", unique_local());
    let (status, body) = register(&app, &email).await;
    assert_refused(&format!("register {email}"), status, &body);
}
