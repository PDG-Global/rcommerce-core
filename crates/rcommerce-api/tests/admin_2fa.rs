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

//! Admin two-factor sign-in, account lockout and re-confirmation before money
//! moves (migration 032; services/admin_two_factor.rs, admin_lockout.rs,
//! admin_operator.rs; routes/admin_session.rs; admin_session::require_reconfirm).
//!
//! Pins:
//! - enrolment: start returns a base32 secret and an otpauth URI (stored only
//!   sealed); a wrong code does not confirm; the right one returns ten
//!   recovery codes once (only hashes stored), rotates this session's token
//!   and ends every other session; starting again is 409; without
//!   `admin.totp_key` enrolment is 503 `two_factor_unavailable`
//! - sign-in of an enrolled admin answers `code_required` with a 5-minute
//!   session that every other route refuses (401 `code_required`); the right
//!   code rotates the token and gives the 30 min / 8 h limits; a replayed
//!   code is refused; the 5th wrong code revokes the pending session
//! - a recovery code signs in exactly once
//! - with `admin.require_2fa` an admin without a second factor gets an
//!   `enrol_required` session refused elsewhere with 403
//!   `two_factor_required`, until enrolment completes
//! - lockout: 10 attempts lock an admin e-mail and an unknown e-mail alike
//!   (identical 429), a right password included; codes count too; bearer
//!   login is never locked
//! - refunds, cancelling a paid order and confirming an unpaid order through
//!   a cookie need a fresh re-confirmation (403 `reconfirm_required`), which
//!   one action uses up and which expires; the kind must fit the account;
//!   bearer callers are unchanged
//! - `rcommerce admin reset-2fa|promote|demote` (service level): reset removes
//!   the second factor and ends sessions; role changes end sessions; each
//!   writes an audit row with actor `cli`
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; in CI a missing database is a
//! failure, not a skip (rcommerce_core::skip_db_test).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use chrono::Utc;
use reqwest::Method;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use rcommerce_api::middleware::{
    admin_middleware, auth_middleware, client_ip_middleware, optional_auth_middleware,
};
use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::config::{AdminConfig, RateLimitConfig};
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::payment::agnostic::PaymentService;
use rcommerce_core::payment::{
    CreatePaymentRequest, Payment, PaymentGateway, PaymentSession, Refund, RefundStatus,
    WebhookEvent,
};
use rcommerce_core::repository::cart_repository::PgCartRepository;
use rcommerce_core::repository::coupon_repository::PgCouponRepository;
use rcommerce_core::repository::{
    CustomerRepository, Database, PostgresApiKeyRepository, PostgresSubscriptionRepository,
    ProductRepository,
};
use rcommerce_core::services::admin_operator::{self, RoleChange, TwoFactorReset};
use rcommerce_core::services::admin_two_factor::{self, ConfirmOutcome, TotpKey};
use rcommerce_core::services::{
    AuthService, CartService, CheckoutConfig, CheckoutService, CouponService, CustomerService,
    OrderService, ProductService,
};
use rcommerce_core::shipping::ShippingProviderFactory;
use rcommerce_core::{Config, FileUploadService};
use rust_decimal::Decimal;

const PASSWORD: &str = "TwoFactorTestPass123!";
const USER_AGENT: &str = "admin-2fa-test/1.0";
const COOKIE: &str = "__Host-rc_admin";
const CSRF: (&str, &str) = ("X-Requested-With", "rcommerce-admin");
const ADMIN_ORIGIN: &str = "https://admin.example.com";
/// 32 bytes of 0x2a, base64
const TOTP_KEY: &str = "KioqKioqKioqKioqKioqKioqKioqKioqKioqKioqKio=";
const STORE_NAME: &str = "Example Shop";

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

fn key() -> TotpKey {
    TotpKey::from_base64(TOTP_KEY).unwrap()
}

/// Legacy-gateway double for the order service: records every refund call
/// and refunds what was asked (100 when no amount is given).
#[derive(Clone, Default)]
struct RecordingGateway {
    refunds: Arc<Mutex<Vec<Option<Decimal>>>>,
}

impl RecordingGateway {
    fn refund_calls(&self) -> usize {
        self.refunds.lock().unwrap().len()
    }
}

#[async_trait::async_trait]
impl PaymentGateway for RecordingGateway {
    fn id(&self) -> &'static str {
        "mock"
    }

    fn name(&self) -> &'static str {
        "Recording Gateway"
    }

    async fn create_payment(
        &self,
        _request: CreatePaymentRequest,
    ) -> rcommerce_core::Result<PaymentSession> {
        Err(rcommerce_core::Error::payment_error("unexpected create"))
    }

    async fn confirm_payment(&self, _payment_id: &str) -> rcommerce_core::Result<Payment> {
        Err(rcommerce_core::Error::payment_error("unexpected confirm"))
    }

    async fn capture_payment(
        &self,
        _payment_id: &str,
        _amount: Option<Decimal>,
    ) -> rcommerce_core::Result<Payment> {
        Err(rcommerce_core::Error::payment_error("unexpected capture"))
    }

    async fn refund_payment(
        &self,
        payment_id: &str,
        amount: Option<Decimal>,
        reason: &str,
    ) -> rcommerce_core::Result<Refund> {
        self.refunds.lock().unwrap().push(amount);
        Ok(Refund {
            id: format!("re_{}", Uuid::new_v4()),
            payment_id: payment_id.to_string(),
            amount: amount.unwrap_or(Decimal::new(100, 0)),
            currency: "USD".to_string(),
            status: RefundStatus::Succeeded,
            reason: reason.to_string(),
            created_at: Utc::now(),
        })
    }

    async fn get_payment(&self, _payment_id: &str) -> rcommerce_core::Result<Payment> {
        Err(rcommerce_core::Error::payment_error("unexpected get"))
    }

    async fn handle_webhook(
        &self,
        _payload: &[u8],
        _signature: &str,
    ) -> rcommerce_core::Result<WebhookEvent> {
        Err(rcommerce_core::Error::payment_error("unexpected webhook"))
    }
}

/// `[admin]` of the test servers: origin set, key set
fn admin_config() -> AdminConfig {
    AdminConfig {
        origin: Some(ADMIN_ORIGIN.to_string()),
        totp_key: Some(TOTP_KEY.to_string()),
        ..AdminConfig::default()
    }
}

async fn build_app_state(
    pool: PgPool,
    admin: AdminConfig,
    gateway: RecordingGateway,
) -> anyhow::Result<AppState> {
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
        Box::new(gateway),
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
        std::path::PathBuf::from("./test_uploads_admin_2fa"),
        "http://localhost:8080/uploads".to_string(),
    )?;
    let accounting = rcommerce_core::config::AccountingConfig {
        store_name: Some(STORE_NAME.to_string()),
        ..Default::default()
    };

    // Generous login budgets, so the per-account lockout (and not the
    // per-IP / per-pair throttle) is what these tests observe.
    let rate_limiting = RateLimitConfig {
        login_ip_max_attempts: 10_000,
        login_pair_max_failures: 10_000,
        ..RateLimitConfig::default()
    };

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
        accounting,
        "USD".to_string(),
        None,
    )
    .with_rate_limiting(rate_limiting)
    .with_admin(admin);

    Ok(AppState::new(params).await)
}

/// The route groups as server.rs mounts them.
fn app(state: AppState) -> Router {
    let public = Router::new()
        .merge(rcommerce_api::routes::auth_public_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            optional_auth_middleware,
        ));
    let protected = Router::new()
        .merge(rcommerce_api::routes::order_router())
        .merge(rcommerce_api::routes::payment_router())
        .merge(rcommerce_api::routes::customer_router())
        .merge(rcommerce_api::routes::auth_protected_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));
    let admin = Router::new()
        .merge(rcommerce_api::routes::admin_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admin_middleware,
        ));
    let sessions = rcommerce_api::routes::admin_session_router();
    Router::new()
        .nest(
            "/api/v1",
            public.merge(protected).merge(admin).merge(sessions),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            client_ip_middleware,
        ))
        .with_state(state)
}

async fn serve(state: AppState) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{addr}/api/v1")
}

/// A test server with the default test `[admin]` (origin + key)
async fn base_url(pool: &PgPool) -> String {
    base_url_with(pool, admin_config(), RecordingGateway::default()).await
}

async fn base_url_with(pool: &PgPool, admin: AdminConfig, gateway: RecordingGateway) -> String {
    serve(build_app_state(pool.clone(), admin, gateway).await.unwrap()).await
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(USER_AGENT)
        .no_proxy()
        .build()
        .unwrap()
}

/// Register + verify an account with `role`; returns (customer_id, email).
async fn create_account(base: &str, pool: &PgPool, role: &str) -> (Uuid, String) {
    let email = format!("twofactor-{}@example.com", Uuid::new_v4());
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email, "password": PASSWORD,
            "first_name": "Two", "last_name": "Factor"
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "register: {}",
        resp.text().await.unwrap()
    );
    let id: Uuid = sqlx::query_scalar(
        "UPDATE customers SET email_verified = true, role = $2::customer_role \
         WHERE email = $1 RETURNING id",
    )
    .bind(&email)
    .bind(role)
    .fetch_one(pool)
    .await
    .unwrap();
    (id, email)
}

/// Enrol `customer` directly through the service, confirmed with a code from
/// ten minutes ago, so every current code is still unused. Returns the
/// secret and the recovery codes.
async fn enrol_directly(pool: &PgPool, customer: Uuid) -> (Vec<u8>, Vec<String>) {
    let secret = admin_two_factor::begin_enrolment(pool, &key(), customer)
        .await
        .unwrap()
        .expect("not enrolled yet");
    let past = Utc::now() - chrono::Duration::minutes(10);
    let code = admin_two_factor::totp_code(&secret, admin_two_factor::time_step(past));
    let mut tx = pool.begin().await.unwrap();
    let outcome = admin_two_factor::confirm_enrolment(&mut tx, &key(), customer, &code, past)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let ConfirmOutcome::Confirmed { recovery_codes } = outcome else {
        panic!("enrolment not confirmed: {outcome:?}");
    };
    (secret.to_vec(), recovery_codes)
}

/// The TOTP code for now + `offset` steps
fn code(secret: &[u8], offset: i64) -> String {
    admin_two_factor::totp_code(secret, admin_two_factor::time_step(Utc::now()) + offset)
}

fn sign_in_request(base: &str, email: &str, password: &str) -> reqwest::RequestBuilder {
    client()
        .post(format!("{base}/admin/session"))
        .header(reqwest::header::ORIGIN, ADMIN_ORIGIN)
        .header(CSRF.0, CSRF.1)
        .json(&json!({"email": email, "password": password}))
}

async fn sign_in_raw(base: &str, email: &str, password: &str) -> reqwest::Response {
    sign_in_request(base, email, password).send().await.unwrap()
}

fn set_cookie(resp: &reqwest::Response) -> Option<String> {
    resp.headers()
        .get(reqwest::header::SET_COOKIE)
        .map(|v| v.to_str().unwrap().to_string())
}

/// The token of a `Set-Cookie` that sets the session cookie
fn token_of(resp: &reqwest::Response) -> String {
    let cookie = set_cookie(resp).expect("sets the cookie");
    let (pair, _) = cookie.split_once(';').unwrap();
    let (name, token) = pair.split_once('=').unwrap();
    assert_eq!(name, COOKIE);
    assert!(!token.is_empty(), "cookie is set, not cleared: {cookie}");
    token.to_string()
}

fn max_age(resp: &reqwest::Response) -> i64 {
    let cookie = set_cookie(resp).unwrap();
    cookie
        .split(';')
        .find_map(|a| a.trim().strip_prefix("Max-Age="))
        .unwrap()
        .parse()
        .unwrap()
}

fn assert_cleared(resp: &reqwest::Response) {
    let cookie = set_cookie(resp).expect("cookie is cleared");
    assert!(cookie.starts_with(&format!("{COOKIE}=;")), "{cookie}");
}

/// Sign in; returns (state, token, body)
async fn sign_in(base: &str, email: &str) -> (String, String, Value) {
    let resp = sign_in_raw(base, email, PASSWORD).await;
    assert_eq!(resp.status(), 200, "sign-in");
    let token = token_of(&resp);
    let body: Value = resp.json().await.unwrap();
    (body["state"].as_str().unwrap().to_string(), token, body)
}

/// A request from the admin app carrying the session cookie
fn with_cookie(method: Method, url: String, token: &str) -> reqwest::RequestBuilder {
    let builder = client()
        .request(method.clone(), url)
        .header(reqwest::header::COOKIE, format!("{COOKIE}={token}"))
        .header(reqwest::header::ORIGIN, ADMIN_ORIGIN);
    if method == Method::GET {
        builder
    } else {
        builder.header(CSRF.0, CSRF.1)
    }
}

async fn post_json(base: &str, token: &str, path: &str, body: Value) -> reqwest::Response {
    with_cookie(Method::POST, format!("{base}/{path}"), token)
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn submit_code(base: &str, token: &str, code: &str) -> reqwest::Response {
    post_json(base, token, "admin/session/code", json!({ "code": code })).await
}

/// Sign an enrolled admin in with a current code; returns the full token.
async fn sign_in_with_code(base: &str, email: &str, code: &str) -> String {
    let (state, pending, _) = sign_in(base, email).await;
    assert_eq!(state, "code_required");
    let resp = submit_code(base, &pending, code).await;
    assert_eq!(resp.status(), 200, "code step");
    token_of(&resp)
}

async fn error_code(resp: reqwest::Response) -> (u16, String) {
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    (
        status,
        body["error"]["code"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    )
}

async fn bearer(base: &str, email: &str) -> reqwest::Response {
    client()
        .post(format!("{base}/auth/login"))
        .json(&json!({"email": email, "password": PASSWORD}))
        .send()
        .await
        .unwrap()
}

async fn bearer_token(base: &str, email: &str) -> String {
    let resp = bearer(base, email).await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    body["access_token"].as_str().unwrap().to_string()
}

fn hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

#[derive(Debug, sqlx::FromRow)]
struct SessionRow {
    state: String,
    revoked_reason: Option<String>,
    second_factor_verified: bool,
    idle_secs: f64,
    absolute_secs: f64,
}

async fn session_row(pool: &PgPool, token: &str) -> SessionRow {
    sqlx::query_as::<_, SessionRow>(
        "SELECT state, revoked_reason, second_factor_verified, \
                EXTRACT(EPOCH FROM idle_expires_at - NOW())::float8 AS idle_secs, \
                EXTRACT(EPOCH FROM absolute_expires_at - NOW())::float8 AS absolute_secs \
         FROM admin_sessions WHERE token_hash = $1",
    )
    .bind(hash(token))
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn audit_rows(pool: &PgPool, customer: Uuid) -> Vec<(String, String, Option<Value>)> {
    sqlx::query_as(
        "SELECT action, actor_kind, changes FROM admin_audit_log \
         WHERE entity_id = $1 OR actor_customer_id = $1 ORDER BY occurred_at, id",
    )
    .bind(customer)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn count_action(pool: &PgPool, customer: Uuid, action: &str) -> usize {
    audit_rows(pool, customer)
        .await
        .iter()
        .filter(|(a, _, _)| a == action)
        .count()
}

async fn session_status(base: &str, token: &str) -> u16 {
    with_cookie(Method::GET, format!("{base}/admin/session"), token)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// A confirmed order paid 100 USD through the 'mock' gateway; returns
/// (order, payment row id).
async fn seed_paid_order(pool: &PgPool, customer: Uuid) -> (Uuid, Uuid) {
    let order = seed_order(pool, customer, "confirmed").await;
    sqlx::query(
        "UPDATE orders SET subtotal = 100, total = 100, payment_status = 'paid' WHERE id = $1",
    )
    .bind(order)
    .execute(pool)
    .await
    .unwrap();
    let payment = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) \
         VALUES ($1, $2, 100, 'USD', 'paid', 'mock', $3)",
    )
    .bind(payment)
    .bind(order)
    .bind(format!("pi_{}", Uuid::new_v4().simple()))
    .execute(pool)
    .await
    .unwrap();
    (order, payment)
}

async fn seed_order(pool: &PgPool, customer: Uuid, status: &str) -> Uuid {
    let product = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO products (id, title, slug, price, inventory_quantity) \
         VALUES ($1, 'Two-factor Product', $2, 10, 0)",
    )
    .bind(product)
    .bind(format!("twofactor-{product}"))
    .execute(pool)
    .await
    .unwrap();
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) \
         VALUES ($1, $2, $3, 'twofactor@example.com', 'USD', 10, 10, $4::order_status, 'pending', 'pending')",
    )
    .bind(id)
    .bind(format!("TF-{id}"))
    .bind(customer)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO order_items (order_id, product_id, title, quantity, price, total) \
         VALUES ($1, $2, 'Two-factor Product', 1, 10, 10)",
    )
    .bind(id)
    .bind(product)
    .execute(pool)
    .await
    .unwrap();
    id
}

// ---------------------------------------------------------------------------
// Enrolment
// ---------------------------------------------------------------------------

#[tokio::test]
async fn enrolment_confirms_with_a_code_and_shows_recovery_codes_once() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, email) = create_account(&base, &pool, "admin").await;

    // Two sessions; enrolment happens in the second
    let (_, other, _) = sign_in(&base, &email).await;
    let (state, token, body) = sign_in(&base, &email).await;
    assert_eq!(state, "signed_in");
    assert_eq!(body["offer_enrol"], true, "{body}");
    assert_eq!(body["session"]["has_second_factor"], false);

    // Start: secret + otpauth URI, stored only sealed
    let resp = post_json(&base, &token, "admin/2fa/enrol/start", json!({})).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("cache-control").unwrap(),
        "no-store",
        "secrets must not be cached"
    );
    let start: Value = resp.json().await.unwrap();
    let secret_b32 = start["secret"].as_str().unwrap().to_string();
    let secret = admin_two_factor::decode_secret(&secret_b32).unwrap();
    assert_eq!(secret.len(), 20);
    let uri = start["otpauth_uri"].as_str().unwrap();
    assert!(
        uri.starts_with("otpauth://totp/Example%20Shop:twofactor-"),
        "{uri}"
    );
    assert!(uri.contains(&format!("secret={secret_b32}")), "{uri}");
    assert!(uri.contains("issuer=Example%20Shop"), "{uri}");
    let sealed: Vec<u8> = sqlx::query_scalar(
        "SELECT secret_sealed FROM admin_two_factor WHERE customer_id = $1 AND confirmed_at IS NULL",
    )
    .bind(admin_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !sealed.windows(secret.len()).any(|w| w == secret.as_slice()),
        "secret stored in clear"
    );

    // A restart replaces the unconfirmed secret
    let resp = post_json(&base, &token, "admin/2fa/enrol/start", json!({})).await;
    let restart: Value = resp.json().await.unwrap();
    assert_ne!(restart["secret"], start["secret"]);
    let secret = admin_two_factor::decode_secret(restart["secret"].as_str().unwrap()).unwrap();

    // Wrong code (including one for the replaced secret): not confirmed
    for wrong in [
        "000000".to_string(),
        code(&admin_two_factor::decode_secret(&secret_b32).unwrap(), 0),
    ] {
        let resp = post_json(
            &base,
            &token,
            "admin/2fa/enrol/confirm",
            json!({"code": wrong}),
        )
        .await;
        assert_eq!(error_code(resp).await, (400, "invalid_code".to_string()));
    }
    // An unconfirmed enrolment does not make sign-in ask for a code
    assert_eq!(sign_in(&base, &email).await.0, "signed_in");

    // Right code: confirmed, ten recovery codes once, token rotated
    let resp = post_json(
        &base,
        &token,
        "admin/2fa/enrol/confirm",
        json!({"code": code(&secret, 0)}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let new_token = token_of(&resp);
    assert_ne!(new_token, token, "token rotated on upgrade");
    let confirmed: Value = resp.json().await.unwrap();
    assert_eq!(confirmed["state"], "signed_in");
    assert_eq!(confirmed["session"]["has_second_factor"], true);
    assert_eq!(confirmed["session"]["second_factor_verified"], true);
    let codes: Vec<String> = confirmed["recovery_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap().to_string())
        .collect();
    assert_eq!(codes.len(), 10);
    let unique: std::collections::HashSet<_> = codes.iter().collect();
    assert_eq!(unique.len(), 10);
    for c in &codes {
        assert!(
            admin_two_factor::normalize_recovery_code(c).is_some(),
            "{c}"
        );
        assert_eq!(c.len(), 11, "{c}");
    }
    // Only hashes stored
    let stored: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT code_hash FROM admin_recovery_codes WHERE customer_id = $1")
            .bind(admin_id)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(stored.len(), 10);
    for c in &codes {
        assert!(!stored.iter().any(|h| h == c.as_bytes()));
    }

    // Old token dead, other session (and the two extra sign-ins) revoked,
    // this one upgraded
    assert_eq!(session_status(&base, &token).await, 401);
    assert_eq!(session_status(&base, &other).await, 401);
    assert_eq!(
        session_row(&pool, &other).await.revoked_reason.as_deref(),
        Some("second_factor_enrolled")
    );
    let resp = with_cookie(Method::GET, format!("{base}/admin/session"), &new_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let info: Value = resp.json().await.unwrap();
    assert_eq!(info["has_second_factor"], true);
    assert_eq!(info["second_factor_verified"], true);
    assert_eq!(info["state"], "signed_in");
    let row = session_row(&pool, &new_token).await;
    assert!(row.second_factor_verified);
    assert!(row.absolute_secs > 7.9 * 3600.0, "{row:?}");

    // Shown once: starting or confirming again does not return them
    let resp = post_json(&base, &new_token, "admin/2fa/enrol/start", json!({})).await;
    assert_eq!(
        error_code(resp).await,
        (409, "two_factor_already_enrolled".to_string())
    );
    let resp = post_json(
        &base,
        &new_token,
        "admin/2fa/enrol/confirm",
        json!({"code": code(&secret, 1)}),
    )
    .await;
    assert_eq!(
        error_code(resp).await,
        (409, "no_enrolment_pending".to_string())
    );

    // Audited, without secrets or codes
    let rows = audit_rows(&pool, admin_id).await;
    let enrolled: Vec<_> = rows
        .iter()
        .filter(|(a, _, _)| a == "admin.two_factor_enrolled")
        .collect();
    assert_eq!(enrolled.len(), 1, "{rows:?}");
    let all = format!("{rows:?}");
    assert!(!all.contains(&secret_b32));
    for c in &codes {
        assert!(!all.contains(c.as_str()));
    }
}

#[tokio::test]
async fn enrolment_without_a_key_is_unavailable() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let admin = AdminConfig {
        totp_key: None,
        ..admin_config()
    };
    if std::env::var(rcommerce_core::config::ADMIN_TOTP_KEY_ENV).is_ok() {
        return;
    }
    let base = base_url_with(&pool, admin, RecordingGateway::default()).await;
    let (_, email) = create_account(&base, &pool, "admin").await;
    let (state, token, body) = sign_in(&base, &email).await;
    assert_eq!(state, "signed_in");
    assert_eq!(body["offer_enrol"], false, "nothing to offer without a key");
    let resp = post_json(&base, &token, "admin/2fa/enrol/start", json!({})).await;
    assert_eq!(
        error_code(resp).await,
        (503, "two_factor_unavailable".to_string())
    );
    let resp = post_json(
        &base,
        &token,
        "admin/2fa/enrol/confirm",
        json!({"code": "123456"}),
    )
    .await;
    assert_eq!(
        error_code(resp).await,
        (503, "two_factor_unavailable".to_string())
    );
}

// ---------------------------------------------------------------------------
// Sign-in with a code
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pending_session_is_confined_until_the_code_and_then_rotated() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, email) = create_account(&base, &pool, "admin").await;
    let (secret, _) = enrol_directly(&pool, admin_id).await;
    let order = seed_order(&pool, admin_id, "confirmed").await;

    let resp = sign_in_raw(&base, &email, PASSWORD).await;
    assert_eq!(resp.status(), 200);
    let pending = token_of(&resp);
    assert!((290..=300).contains(&max_age(&resp)), "5-minute cookie");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body,
        json!({"state": "code_required"}),
        "nothing else before the code"
    );
    let row = session_row(&pool, &pending).await;
    assert_eq!(row.state, "code_required");
    assert!(!row.second_factor_verified);
    assert!(
        row.absolute_secs <= 300.0 && row.idle_secs <= 300.0,
        "{row:?}"
    );

    // Every other cookie route refuses it (401 code_required), cookie kept
    let refused = [
        (Method::GET, "admin/session"),
        (Method::POST, "admin/session/keepalive"),
        (Method::GET, "orders"),
        (Method::GET, &format!("orders/{order}") as &str),
        (Method::GET, "admin/stats"),
        (Method::PUT, &format!("orders/{order}/status") as &str),
        (Method::POST, "admin/session/reconfirm"),
        (Method::POST, "admin/2fa/enrol/start"),
        (Method::POST, "admin/2fa/enrol/confirm"),
    ];
    for (method, path) in refused {
        let resp = with_cookie(method.clone(), format!("{base}/{path}"), &pending)
            .json(&json!({"status": "processing", "kind": "password", "value": PASSWORD, "code": "123456"}))
            .send()
            .await
            .unwrap();
        assert!(
            set_cookie(&resp).is_none(),
            "{method} {path} keeps the cookie"
        );
        assert_eq!(
            error_code(resp).await,
            (401, "code_required".to_string()),
            "{method} {path}"
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status::text FROM orders WHERE id = $1")
            .bind(order)
            .fetch_one(&pool)
            .await
            .unwrap(),
        "confirmed"
    );

    // The right code: a new token with the second-factor limits
    let good = code(&secret, 0);
    let resp = submit_code(&base, &pending, &good).await;
    assert_eq!(resp.status(), 200);
    let full = token_of(&resp);
    assert_ne!(full, pending, "token rotated");
    assert!(max_age(&resp) > 7 * 3600, "8-hour cookie");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["state"], "signed_in");
    assert_eq!(body["session"]["second_factor_verified"], true);
    assert_eq!(body["session"]["has_second_factor"], true);
    assert_eq!(session_status(&base, &pending).await, 401, "old token dead");
    let row = session_row(&pool, &full).await;
    assert_eq!(row.state, "active");
    assert!(row.second_factor_verified);
    assert!(
        (29.0 * 60.0..=30.0 * 60.0).contains(&row.idle_secs),
        "{row:?}"
    );
    assert!(
        (7.9 * 3600.0..=8.0 * 3600.0).contains(&row.absolute_secs),
        "{row:?}"
    );
    let resp = with_cookie(Method::GET, format!("{base}/orders/{order}"), &full)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    // A full session cannot submit codes
    let resp = submit_code(&base, &full, &good).await;
    assert_eq!(error_code(resp).await, (409, "no_code_pending".to_string()));

    // The same code again (replay): refused
    let (_, pending2, _) = sign_in(&base, &email).await;
    let resp = submit_code(&base, &pending2, &good).await;
    assert_eq!(
        error_code(resp).await,
        (401, "invalid_credentials".to_string())
    );
    // Sign-out works on a pending session
    let resp = with_cookie(Method::DELETE, format!("{base}/admin/session"), &pending2)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);
    assert_cleared(&resp);

    // Audit: password step, code step (TOTP), failed replay; no codes
    let rows = audit_rows(&pool, admin_id).await;
    let sign_ins: Vec<_> = rows
        .iter()
        .filter(|(a, _, _)| a == "admin.sign_in")
        .collect();
    assert_eq!(sign_ins.len(), 1, "{rows:?}");
    assert_eq!(
        sign_ins[0].2.as_ref().unwrap()["after"]["second_factor"],
        "totp"
    );
    assert_eq!(
        count_action(&pool, admin_id, "admin.sign_in_code_required").await,
        2
    );
    assert_eq!(
        count_action(&pool, admin_id, "admin.sign_in_code_failed").await,
        1
    );
    assert!(!format!("{rows:?}").contains(&good));
}

#[tokio::test]
async fn five_wrong_codes_revoke_the_pending_session() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, email) = create_account(&base, &pool, "admin").await;
    let (secret, _) = enrol_directly(&pool, admin_id).await;
    let (_, pending, _) = sign_in(&base, &email).await;

    for attempt in 1..=4 {
        let resp = submit_code(&base, &pending, "000000").await;
        assert!(
            set_cookie(&resp).is_none(),
            "attempt {attempt} keeps the session"
        );
        assert_eq!(
            error_code(resp).await,
            (401, "invalid_credentials".to_string())
        );
    }
    let resp = submit_code(&base, &pending, "999999").await;
    assert_cleared(&resp);
    assert_eq!(resp.status(), 401);
    assert_eq!(
        session_row(&pool, &pending).await.revoked_reason.as_deref(),
        Some("too_many_attempts")
    );
    // Even the right code is too late now
    let resp = submit_code(&base, &pending, &code(&secret, 0)).await;
    assert_eq!(
        error_code(resp).await,
        (401, "admin_session_required".to_string())
    );
    assert_eq!(
        count_action(&pool, admin_id, "admin.sign_in_code_failed").await,
        5
    );
}

#[tokio::test]
async fn recovery_code_signs_in_exactly_once() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, email) = create_account(&base, &pool, "admin").await;
    let (_, codes) = enrol_directly(&pool, admin_id).await;

    // Typed in lowercase without the dash: still accepted
    let typed = codes[3].replace('-', "").to_lowercase();
    let (_, pending, _) = sign_in(&base, &email).await;
    let resp = submit_code(&base, &pending, &typed).await;
    assert_eq!(resp.status(), 200);
    let full = token_of(&resp);
    assert_eq!(session_status(&base, &full).await, 200);
    assert!(session_row(&pool, &full).await.second_factor_verified);

    // Second use: refused
    let (_, pending, _) = sign_in(&base, &email).await;
    let resp = submit_code(&base, &pending, &codes[3]).await;
    assert_eq!(
        error_code(resp).await,
        (401, "invalid_credentials".to_string())
    );
    // Another unused one still works
    let resp = submit_code(&base, &pending, &codes[4]).await;
    assert_eq!(resp.status(), 200);

    let rows = audit_rows(&pool, admin_id).await;
    let used: Vec<_> = rows
        .iter()
        .filter(|(a, _, _)| a == "admin.recovery_code_used")
        .collect();
    assert_eq!(used.len(), 2, "{rows:?}");
    assert_eq!(
        used[1].2.as_ref().unwrap()["after"]["unused_recovery_codes"],
        8
    );
    let sign_ins: Vec<_> = rows
        .iter()
        .filter(|(a, _, _)| a == "admin.sign_in")
        .collect();
    assert_eq!(
        sign_ins[0].2.as_ref().unwrap()["after"]["second_factor"],
        "recovery_code"
    );
    assert!(!format!("{rows:?}").contains(&codes[3]));
}

#[tokio::test]
async fn require_2fa_confines_admins_without_a_second_factor_to_enrolling() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let admin = AdminConfig {
        require_2fa: true,
        ..admin_config()
    };
    let base = base_url_with(&pool, admin, RecordingGateway::default()).await;
    let (admin_id, email) = create_account(&base, &pool, "admin").await;
    let order = seed_order(&pool, admin_id, "confirmed").await;

    let (state, token, body) = sign_in(&base, &email).await;
    assert_eq!(state, "enrol_required");
    assert_eq!(body["session"]["state"], "enrol_required");
    assert_eq!(session_row(&pool, &token).await.state, "enrol_required");

    // May read the session...
    let resp = with_cookie(Method::GET, format!("{base}/admin/session"), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let info: Value = resp.json().await.unwrap();
    assert_eq!(info["state"], "enrol_required");
    // ...but nothing else
    for (method, path) in [
        (Method::GET, "orders".to_string()),
        (Method::GET, format!("orders/{order}")),
        (Method::GET, "admin/stats".to_string()),
        (Method::POST, "admin/session/keepalive".to_string()),
        (Method::POST, "admin/session/reconfirm".to_string()),
    ] {
        let resp = with_cookie(method.clone(), format!("{base}/{path}"), &token)
            .json(&json!({"kind": "password", "value": PASSWORD}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            error_code(resp).await,
            (403, "two_factor_required".to_string()),
            "{method} {path}"
        );
    }

    // Enrol: then fully signed in
    let resp = post_json(&base, &token, "admin/2fa/enrol/start", json!({})).await;
    let start: Value = resp.json().await.unwrap();
    let secret = admin_two_factor::decode_secret(start["secret"].as_str().unwrap()).unwrap();
    let resp = post_json(
        &base,
        &token,
        "admin/2fa/enrol/confirm",
        json!({"code": code(&secret, 0)}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let full = token_of(&resp);
    let resp = with_cookie(Method::GET, format!("{base}/orders/{order}"), &full)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(session_status(&base, &token).await, 401);

    // A session without a second factor from before the switch is confined
    // too (opened directly, as an older server would have)
    let (other_id, other_email) = create_account(&base, &pool, "admin").await;
    let _ = other_email;
    let (old_token, _) = rcommerce_core::services::admin_session::start(
        &pool,
        other_id,
        rcommerce_core::services::admin_session::NewSession::SignedIn {
            second_factor_verified: false,
        },
        &Default::default(),
        Default::default(),
    )
    .await
    .unwrap();
    let resp = with_cookie(Method::GET, format!("{base}/orders"), &old_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        error_code(resp).await,
        (403, "two_factor_required".to_string())
    );
}

// ---------------------------------------------------------------------------
// Lockout
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ten_attempts_lock_admin_and_unknown_emails_alike() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let (_, customer_email) = create_account(&base, &pool, "customer").await;
    let unknown = format!("nobody-{}@example.com", Uuid::new_v4());

    let mut locked_bodies = Vec::new();
    for email in [&admin_email, &unknown, &customer_email] {
        for attempt in 1..=10 {
            let resp = sign_in_raw(&base, email, "wrong-password").await;
            assert_eq!(resp.status(), 401, "{email} attempt {attempt}");
        }
        // The 11th: locked, the right password included, same answer for all
        let resp = sign_in_raw(&base, email, PASSWORD).await;
        assert_eq!(resp.status(), 429, "{email}");
        assert!(set_cookie(&resp).is_none());
        let retry: u64 = resp
            .headers()
            .get("retry-after")
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((800..=900).contains(&retry), "{retry}");
        locked_bodies.push(resp.text().await.unwrap());
        // Spelling does not escape the lock
        let resp = sign_in_raw(&base, &format!("  {}", email.to_uppercase()), PASSWORD).await;
        assert_eq!(resp.status(), 429);
    }
    assert!(
        locked_bodies.windows(2).all(|w| w[0] == w[1]),
        "{locked_bodies:?}"
    );

    // Bearer login is never locked
    assert_eq!(bearer(&base, &admin_email).await.status(), 200);

    // The admin's lock is audited (in the background); nothing for others
    let mut audited = 0;
    for _ in 0..40 {
        audited = count_action(&pool, admin_id, "admin.locked_out").await;
        if audited > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(audited, 1);

    // After the lock (simulated by moving it into the past) sign-in works
    // and clears the count
    sqlx::query(
        "UPDATE admin_sign_in_lockouts SET locked_until = NOW() - INTERVAL '1 second', \
             window_started_at = NOW() - INTERVAL '16 minutes' WHERE email_hash = $1",
    )
    .bind(rcommerce_core::services::admin_lockout::email_key(
        &admin_email,
    ))
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(sign_in(&base, &admin_email).await.0, "signed_in");
}

#[tokio::test]
async fn second_factor_codes_count_toward_the_lockout() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, email) = create_account(&base, &pool, "admin").await;
    let (secret, _) = enrol_directly(&pool, admin_id).await;

    // Right password (stays counted until a code is accepted) + 4 wrong
    // codes, twice: 10 attempts
    for _ in 0..2 {
        let (_, pending, _) = sign_in(&base, &email).await;
        for _ in 0..4 {
            assert_eq!(submit_code(&base, &pending, "000000").await.status(), 401);
        }
    }
    // Locked: the next sign-in is refused, right password or not
    assert_eq!(sign_in_raw(&base, &email, PASSWORD).await.status(), 429);

    // A pending session that hits the lock is ended: 2 x (password + 4
    // wrong codes) = 10 attempts, then the right code is the 11th
    sqlx::query("DELETE FROM admin_sign_in_lockouts WHERE email_hash = $1")
        .bind(rcommerce_core::services::admin_lockout::email_key(&email))
        .execute(&pool)
        .await
        .unwrap();
    let (_, pending, _) = sign_in(&base, &email).await;
    for _ in 0..4 {
        assert_eq!(submit_code(&base, &pending, "000000").await.status(), 401);
    }
    let (_, pending2, _) = sign_in(&base, &email).await;
    for _ in 0..4 {
        assert_eq!(submit_code(&base, &pending2, "000000").await.status(), 401);
    }
    let resp = submit_code(&base, &pending2, &code(&secret, 0)).await;
    assert_eq!(resp.status(), 429, "the right code while locked");
    assert_cleared(&resp);
    assert_eq!(
        session_row(&pool, &pending2)
            .await
            .revoked_reason
            .as_deref(),
        Some("account_locked")
    );
}

// ---------------------------------------------------------------------------
// Re-confirmation before money moves
// ---------------------------------------------------------------------------

async fn reconfirm(base: &str, token: &str, kind: &str, value: &str) -> reqwest::Response {
    post_json(
        base,
        token,
        "admin/session/reconfirm",
        json!({"kind": kind, "value": value}),
    )
    .await
}

async fn refund(base: &str, token: &str, order: Uuid) -> reqwest::Response {
    post_json(
        base,
        token,
        &format!("orders/{order}/refund"),
        json!({"reason": "damaged"}),
    )
    .await
}

#[tokio::test]
async fn money_actions_through_a_cookie_need_a_fresh_single_use_reconfirm() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = RecordingGateway::default();
    let base = base_url_with(&pool, admin_config(), gateway.clone()).await;
    let (admin_id, email) = create_account(&base, &pool, "admin").await;
    let (customer_id, _) = create_account(&base, &pool, "customer").await;
    let (_, token, _) = sign_in(&base, &email).await;

    // Refund without re-confirmation: refused, no money moved
    let (paid, _) = seed_paid_order(&pool, customer_id).await;
    let resp = refund(&base, &token, paid).await;
    assert_eq!(
        error_code(resp).await,
        (403, "reconfirm_required".to_string())
    );
    assert_eq!(gateway.refund_calls(), 0);

    // No authenticator: the code kind is refused, the password kind works
    let resp = reconfirm(&base, &token, "code", "123456").await;
    assert_eq!(
        error_code(resp).await,
        (400, "reconfirm_kind_not_allowed".to_string())
    );
    let resp = reconfirm(&base, &token, "password", "wrong-password").await;
    assert_eq!(
        error_code(resp).await,
        (403, "reconfirm_failed".to_string())
    );
    let resp = reconfirm(&base, &token, "password", PASSWORD).await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let until: chrono::DateTime<Utc> = body["reconfirmed_until"].as_str().unwrap().parse().unwrap();
    let left = (until - Utc::now()).num_seconds();
    assert!((110..=120).contains(&left), "{left}");

    // One action goes through...
    let resp = refund(&base, &token, paid).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(gateway.refund_calls(), 1);
    // ...and uses it up
    let (paid2, payment2) = seed_paid_order(&pool, customer_id).await;
    let resp = refund(&base, &token, paid2).await;
    assert_eq!(
        error_code(resp).await,
        (403, "reconfirm_required".to_string())
    );
    assert_eq!(gateway.refund_calls(), 1);

    // Cancelling a PAID order refunds it: gated; an unpaid one is not
    let resp = post_json(&base, &token, &format!("orders/{paid2}/cancel"), json!({})).await;
    assert_eq!(
        error_code(resp).await,
        (403, "reconfirm_required".to_string())
    );
    assert_eq!(
        reconfirm(&base, &token, "password", PASSWORD)
            .await
            .status(),
        200
    );
    let resp = post_json(&base, &token, &format!("orders/{paid2}/cancel"), json!({})).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(gateway.refund_calls(), 2);
    let unpaid = seed_order(&pool, customer_id, "confirmed").await;
    let resp = post_json(&base, &token, &format!("orders/{unpaid}/cancel"), json!({})).await;
    assert_eq!(resp.status(), 200, "unpaid cancel moves no money");

    // Confirming an unpaid order (pending -> confirmed): gated
    let pending = seed_order(&pool, customer_id, "pending").await;
    let put_status = |order: Uuid, status: &str| {
        with_cookie(Method::PUT, format!("{base}/orders/{order}/status"), &token)
            .json(&json!({"status": status, "reason": "paid by bank transfer"}))
            .send()
    };
    let resp = put_status(pending, "confirmed").await.unwrap();
    assert_eq!(
        error_code(resp).await,
        (403, "reconfirm_required".to_string())
    );
    assert_eq!(
        reconfirm(&base, &token, "password", PASSWORD)
            .await
            .status(),
        200
    );
    assert_eq!(
        put_status(pending, "confirmed").await.unwrap().status(),
        200
    );
    // Other status changes are not money moves
    assert_eq!(
        put_status(pending, "processing").await.unwrap().status(),
        200
    );

    // Payment refunds: gated as well
    let resp = post_json(
        &base,
        &token,
        &format!("payments/{payment2}/refund"),
        json!({"reason": "duplicate"}),
    )
    .await;
    assert_eq!(
        error_code(resp).await,
        (403, "reconfirm_required".to_string())
    );

    // Expiry: a re-confirmation older than 2 minutes does not count
    let (paid3, _) = seed_paid_order(&pool, customer_id).await;
    assert_eq!(
        reconfirm(&base, &token, "password", PASSWORD)
            .await
            .status(),
        200
    );
    sqlx::query(
        "UPDATE admin_sessions SET reconfirmed_until = NOW() - INTERVAL '1 second' \
         WHERE token_hash = $1",
    )
    .bind(hash(&token))
    .execute(&pool)
    .await
    .unwrap();
    let resp = refund(&base, &token, paid3).await;
    assert_eq!(
        error_code(resp).await,
        (403, "reconfirm_required".to_string())
    );
    assert_eq!(gateway.refund_calls(), 2);

    // Bearer callers are unchanged
    let bearer = bearer_token(&base, &email).await;
    let resp = client()
        .post(format!("{base}/orders/{paid3}/refund"))
        .bearer_auth(&bearer)
        .json(&json!({"reason": "via API"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(gateway.refund_calls(), 3);

    // Audited: successes and the failure, never the password
    assert_eq!(count_action(&pool, admin_id, "admin.reconfirmed").await, 4);
    assert_eq!(
        count_action(&pool, admin_id, "admin.reconfirm_failed").await,
        1
    );
    assert!(!format!("{:?}", audit_rows(&pool, admin_id).await).contains(PASSWORD));
}

#[tokio::test]
async fn reconfirm_takes_a_code_from_enrolled_admins_and_five_failures_end_the_session() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = RecordingGateway::default();
    let base = base_url_with(&pool, admin_config(), gateway.clone()).await;
    let (admin_id, email) = create_account(&base, &pool, "admin").await;
    let (customer_id, _) = create_account(&base, &pool, "customer").await;
    let (secret, codes) = enrol_directly(&pool, admin_id).await;
    let token = sign_in_with_code(&base, &email, &code(&secret, 0)).await;

    // Password kind refused for an enrolled admin; recovery codes are for
    // sign-in only
    let resp = reconfirm(&base, &token, "password", PASSWORD).await;
    assert_eq!(
        error_code(resp).await,
        (400, "reconfirm_kind_not_allowed".to_string())
    );
    let resp = reconfirm(&base, &token, "code", &codes[0]).await;
    assert_eq!(
        error_code(resp).await,
        (403, "reconfirm_failed".to_string())
    );
    // The code used at sign-in cannot be replayed; the next one works
    let resp = reconfirm(&base, &token, "code", &code(&secret, 0)).await;
    assert_eq!(
        error_code(resp).await,
        (403, "reconfirm_failed".to_string())
    );
    let resp = reconfirm(&base, &token, "code", &code(&secret, 1)).await;
    assert_eq!(resp.status(), 200);
    let (paid, _) = seed_paid_order(&pool, customer_id).await;
    assert_eq!(refund(&base, &token, paid).await.status(), 200);
    assert_eq!(gateway.refund_calls(), 1);

    // Two failures so far; three more end the session
    for attempt in 3..=5 {
        let resp = reconfirm(&base, &token, "code", "000000").await;
        if attempt < 5 {
            assert_eq!(resp.status(), 403);
        } else {
            assert_cleared(&resp);
            assert_eq!(resp.status(), 401);
        }
    }
    assert_eq!(
        session_row(&pool, &token).await.revoked_reason.as_deref(),
        Some("too_many_attempts")
    );
    assert_eq!(session_status(&base, &token).await, 401);
}

// ---------------------------------------------------------------------------
// Operator commands (service level of `rcommerce admin ...`)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cli_reset_2fa_removes_the_second_factor_and_ends_sessions() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, email) = create_account(&base, &pool, "admin").await;
    let (secret, _) = enrol_directly(&pool, admin_id).await;
    let token = sign_in_with_code(&base, &email, &code(&secret, 0)).await;
    let (_, pending, _) = sign_in(&base, &email).await;

    let outcome = admin_operator::reset_two_factor(&pool, &email)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        TwoFactorReset::Reset {
            customer_id: admin_id,
            had_two_factor: true,
            sessions_ended: 2,
        }
    );
    assert_eq!(session_status(&base, &token).await, 401);
    assert_eq!(
        session_row(&pool, &pending).await.revoked_reason.as_deref(),
        Some("second_factor_reset")
    );
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM admin_two_factor WHERE customer_id = $1) + \
                (SELECT COUNT(*) FROM admin_recovery_codes WHERE customer_id = $1)",
    )
    .bind(admin_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
    // Password alone signs in again, and enrolment is offered
    let (state, _, body) = sign_in(&base, &email).await;
    assert_eq!(state, "signed_in");
    assert_eq!(body["offer_enrol"], true);

    let rows = audit_rows(&pool, admin_id).await;
    let resets: Vec<_> = rows
        .iter()
        .filter(|(a, _, _)| a == "admin.two_factor_reset")
        .collect();
    assert_eq!(resets.len(), 1, "{rows:?}");
    assert_eq!(resets[0].1, "cli");

    assert_eq!(
        admin_operator::reset_two_factor(&pool, "nobody-at-all@example.com")
            .await
            .unwrap(),
        TwoFactorReset::NoSuchAccount
    );
}

#[tokio::test]
async fn cli_promote_and_demote_change_the_role_and_end_sessions() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (id, email) = create_account(&base, &pool, "customer").await;
    // Not an admin yet: sign-in refused
    assert_eq!(sign_in_raw(&base, &email, PASSWORD).await.status(), 401);

    let change = admin_operator::promote(&pool, &email).await.unwrap();
    assert_eq!(
        change,
        RoleChange::Changed {
            customer_id: id,
            from: "customer".into(),
            to: "admin".into()
        }
    );
    assert!(matches!(
        admin_operator::promote(&pool, &email).await.unwrap(),
        RoleChange::Unchanged { .. }
    ));
    let (_, token, _) = sign_in(&base, &email).await;
    assert_eq!(session_status(&base, &token).await, 200);

    let change = admin_operator::demote(&pool, &email).await.unwrap();
    assert!(matches!(change, RoleChange::Changed { .. }), "{change:?}");
    // The migration 031 trigger ended the session in the same transaction
    assert_eq!(
        session_row(&pool, &token).await.revoked_reason.as_deref(),
        Some("role_change")
    );
    assert_eq!(session_status(&base, &token).await, 401);
    let role: String = sqlx::query_scalar("SELECT role::text FROM customers WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(role, "customer");

    let rows = audit_rows(&pool, id).await;
    let cli: Vec<_> = rows.iter().filter(|(_, kind, _)| kind == "cli").collect();
    assert_eq!(cli.len(), 2, "{rows:?}");
    assert_eq!(cli[0].0, "admin.promoted");
    assert_eq!(
        cli[0].2,
        Some(json!({"before": {"role": "customer"}, "after": {"role": "admin"}}))
    );
    assert_eq!(cli[1].0, "admin.demoted");
    assert_eq!(count_action(&pool, id, "admin.sessions_revoked").await, 1);
    assert_eq!(
        admin_operator::demote(&pool, "nobody-at-all@example.com")
            .await
            .unwrap(),
        RoleChange::NoSuchAccount
    );
}
