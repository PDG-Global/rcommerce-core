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

//! Cloudflare Turnstile on the public sign-up and contact forms, through the
//! real `/api/v1` router:
//!
//! - POST /auth/register
//! - POST /contact
//!
//! `[turnstile]` is off by default: with no token the forms behave exactly as
//! before. When enabled they fail closed — a missing secret, a missing/empty
//! token, a Cloudflare refusal or a hostname off the allowlist refuses the
//! request with 400 and "Please complete the bot check and try again", and
//! nothing is stored (register) or sent (contact). A valid token passes. The
//! token travels as `turnstile_token` in the JSON body and reaches siteverify
//! as the `response` field.
//!
//! The verifier is pointed at an in-process fake siteverify (never Cloudflare)
//! via `with_turnstile_service`. Requires PostgreSQL via TEST_DATABASE_URL; in
//! CI a missing database is a failure, not a skip (rcommerce_core::skip_db_test).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{routing::post, Json, Router};
use reqwest::StatusCode;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::config::{RateLimitConfig, TurnstileConfig};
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
use rcommerce_core::turnstile::{TurnstileService, BOT_CHECK_REQUIRED};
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

async fn build_app_state(pool: PgPool, turnstile: Arc<TurnstileService>) -> AppState {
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
        std::path::PathBuf::from("./test_uploads_turnstile"),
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
    .with_turnstile_service(turnstile);

    AppState::new(params).await
}

/// A running server on the real `/api/v1` router with the given verifier.
struct TestApp {
    pool: PgPool,
    base: String,
    client: reqwest::Client,
}

impl TestApp {
    async fn start(turnstile: Arc<TurnstileService>) -> Option<Self> {
        let pool = test_pool().await?;
        let state = build_app_state(pool.clone(), turnstile).await;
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
            base: format!("http://{addr}/api/v1"),
            client,
        })
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let response = self
            .client
            .post(format!("{}{path}", self.base))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        let json = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, json)
    }
}

// =============================================================================
// Fake siteverify + verifier builders
// =============================================================================

type Calls = Arc<Mutex<Vec<Vec<(String, String)>>>>;

/// A local fake siteverify answering 200 with the given JSON body, recording
/// the form fields it received.
async fn fake_siteverify(body: &'static str) -> (String, Calls) {
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let sink = calls.clone();
    let app = Router::new().route(
        "/siteverify",
        post(
            move |axum::extract::Form(fields): axum::extract::Form<Vec<(String, String)>>| {
                let sink = sink.clone();
                async move {
                    sink.lock().unwrap().push(fields);
                    (
                        StatusCode::OK,
                        Json(serde_json::from_str::<serde_json::Value>(body).unwrap()),
                    )
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/siteverify"), calls)
}

fn enabled(secret: &str) -> TurnstileConfig {
    TurnstileConfig {
        enabled: true,
        secret: secret.to_string(),
        allowed_hostnames: Vec::new(),
    }
}

fn enabled_with_hosts(secret: &str, hosts: &[&str]) -> TurnstileConfig {
    TurnstileConfig {
        enabled: true,
        secret: secret.to_string(),
        allowed_hostnames: hosts.iter().map(|s| s.to_string()).collect(),
    }
}

/// The default off-by-default verifier (no token needed).
fn disabled() -> Arc<TurnstileService> {
    Arc::new(TurnstileService::from_config(&TurnstileConfig::default()))
}

/// An enabled verifier pointed at a fake siteverify URL.
fn enabled_at(config: &TurnstileConfig, url: String) -> Arc<TurnstileService> {
    Arc::new(TurnstileService::with_siteverify_url(config, url))
}

fn unique_email() -> String {
    format!("ts-{}@gmail.com", Uuid::new_v4().simple())
}

fn register_body(email: &str, token: Option<&str>) -> Value {
    let mut body = json!({
        "email": email,
        "password": "correct-horse-battery",
        "first_name": "Test",
        "last_name": "Customer",
    });
    if let Some(t) = token {
        body["turnstile_token"] = json!(t);
    }
    body
}

fn contact_body(email: &str, token: Option<&str>) -> Value {
    let mut body = json!({
        "topic": "other",
        "name": "Test Customer",
        "email": email,
        "message": "Hello, a question about an order.",
    });
    if let Some(t) = token {
        body["turnstile_token"] = json!(t);
    }
    body
}

async fn customer_count(pool: &PgPool, email: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM customers WHERE LOWER(email) = LOWER($1)")
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn error_message(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .or_else(|| body["error"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// The bot-check refusal: 400 and the one public sentence, nothing more.
fn assert_bot_refused(what: &str, status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: {body}");
    let message = error_message(body);
    assert!(
        message == BOT_CHECK_REQUIRED
            || message == format!("Validation error: {BOT_CHECK_REQUIRED}"),
        "{what}: unexpected message {body}"
    );
    let text = body.to_string().to_lowercase();
    for leak in [
        "secret",
        "turnstile_token",
        "siteverify",
        "cloudflare",
        "error-codes",
    ] {
        assert!(
            !text.contains(leak),
            "{what}: answer reveals {leak:?}: {body}"
        );
    }
}

// =============================================================================
// Registration
// =============================================================================

#[tokio::test]
async fn register_disabled_accepts_without_a_token() {
    let Some(app) = TestApp::start(disabled()).await else {
        return;
    };
    let email = unique_email();
    let (status, body) = app
        .post("/auth/register", register_body(&email, None))
        .await;
    assert_eq!(status, StatusCode::CREATED, "register: {body}");
    assert_eq!(customer_count(&app.pool, &email).await, 1);
}

#[tokio::test]
async fn register_enabled_missing_or_empty_token_fails_closed() {
    // Missing/empty token short-circuits before any siteverify call, so the
    // real Cloudflare URL is never contacted.
    let Some(app) = TestApp::start(enabled_at(
        &enabled("secret"),
        "https://challenges.cloudflare.com/turnstile/v0/siteverify".to_string(),
    ))
    .await
    else {
        return;
    };
    for token in [None, Some(""), Some("   ")] {
        let email = unique_email();
        let (status, body) = app
            .post("/auth/register", register_body(&email, token))
            .await;
        assert_bot_refused(&format!("register token={token:?}"), status, &body);
        assert_eq!(
            customer_count(&app.pool, &email).await,
            0,
            "stored on refusal"
        );
    }
}

#[tokio::test]
async fn register_enabled_without_a_secret_fails_closed() {
    let Some(app) = TestApp::start(enabled_at(
        &enabled("  "),
        "https://challenges.cloudflare.com/turnstile/v0/siteverify".to_string(),
    ))
    .await
    else {
        return;
    };
    let email = unique_email();
    let (status, body) = app
        .post("/auth/register", register_body(&email, Some("tok")))
        .await;
    assert_bot_refused("register no secret", status, &body);
    assert_eq!(customer_count(&app.pool, &email).await, 0);
}

#[tokio::test]
async fn register_enabled_valid_token_succeeds_and_reaches_siteverify() {
    let (url, calls) = fake_siteverify(r#"{"success":true,"hostname":"store.example.com"}"#).await;
    let Some(app) = TestApp::start(enabled_at(&enabled("the-secret"), url)).await else {
        return;
    };
    let email = unique_email();
    let (status, body) = app
        .post("/auth/register", register_body(&email, Some("tok-123")))
        .await;
    assert_eq!(status, StatusCode::CREATED, "register: {body}");
    assert_eq!(customer_count(&app.pool, &email).await, 1);

    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "exactly one siteverify call");
    let fields = &calls[0];
    assert!(fields.contains(&("secret".to_string(), "the-secret".to_string())));
    assert!(fields.contains(&("response".to_string(), "tok-123".to_string())));
    assert!(
        fields.iter().any(|(k, _)| k == "remoteip"),
        "client IP forwarded"
    );
}

#[tokio::test]
async fn register_enabled_cloudflare_refusal_fails_closed() {
    let (url, _) =
        fake_siteverify(r#"{"success":false,"error-codes":["invalid-input-response"]}"#).await;
    let Some(app) = TestApp::start(enabled_at(&enabled("secret"), url)).await else {
        return;
    };
    let email = unique_email();
    let (status, body) = app
        .post("/auth/register", register_body(&email, Some("tok")))
        .await;
    assert_bot_refused("register cloudflare refusal", status, &body);
    assert_eq!(customer_count(&app.pool, &email).await, 0);
}

#[tokio::test]
async fn register_enabled_hostname_off_allowlist_fails_closed() {
    let (url, _) = fake_siteverify(r#"{"success":true,"hostname":"evil.example.com"}"#).await;
    let Some(app) = TestApp::start(enabled_at(
        &enabled_with_hosts("secret", &["store.example.com"]),
        url,
    ))
    .await
    else {
        return;
    };
    let email = unique_email();
    let (status, body) = app
        .post("/auth/register", register_body(&email, Some("tok")))
        .await;
    assert_bot_refused("register hostname mismatch", status, &body);
    assert_eq!(customer_count(&app.pool, &email).await, 0);
}

// =============================================================================
// Contact form
// =============================================================================

#[tokio::test]
async fn contact_disabled_accepts_without_a_token() {
    let Some(app) = TestApp::start(disabled()).await else {
        return;
    };
    let (status, body) = app
        .post("/contact", contact_body(&unique_email(), None))
        .await;
    // Past the bot check: this test state has no mail transport, so the form
    // answers "unavailable" only once the input was accepted (not a 400).
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "contact: {body}");
    assert_eq!(body["error"], "Contact form unavailable", "{body}");
}

#[tokio::test]
async fn contact_enabled_missing_token_fails_closed() {
    let Some(app) = TestApp::start(enabled_at(
        &enabled("secret"),
        "https://challenges.cloudflare.com/turnstile/v0/siteverify".to_string(),
    ))
    .await
    else {
        return;
    };
    for token in [None, Some("")] {
        let (status, body) = app
            .post("/contact", contact_body(&unique_email(), token))
            .await;
        assert_bot_refused(&format!("contact token={token:?}"), status, &body);
    }
}

#[tokio::test]
async fn contact_enabled_valid_token_passes_the_gate() {
    let (url, calls) = fake_siteverify(r#"{"success":true,"hostname":"store.example.com"}"#).await;
    let Some(app) = TestApp::start(enabled_at(&enabled("secret"), url)).await else {
        return;
    };
    let (status, body) = app
        .post("/contact", contact_body(&unique_email(), Some("tok-123")))
        .await;
    // Past the bot check (no mail transport in this state): "unavailable",
    // never the 400 bot-check refusal.
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "contact: {body}");
    assert_eq!(body["error"], "Contact form unavailable", "{body}");
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains(&("response".to_string(), "tok-123".to_string())));
}

#[tokio::test]
async fn contact_enabled_cloudflare_refusal_fails_closed() {
    let (url, _) =
        fake_siteverify(r#"{"success":false,"error-codes":["timeout-or-duplicate"]}"#).await;
    let Some(app) = TestApp::start(enabled_at(&enabled("secret"), url)).await else {
        return;
    };
    let (status, body) = app
        .post("/contact", contact_body(&unique_email(), Some("tok")))
        .await;
    assert_bot_refused("contact cloudflare refusal", status, &body);
}
