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

//! Browser admin sessions (migration 031, services/admin_session.rs,
//! routes/admin_session.rs).
//!
//! Pins:
//! - sign-in sets `__Host-rc_admin` with HttpOnly, Secure, SameSite=Strict,
//!   Path=/, no Domain, Max-Age within the absolute expiry; only the token's
//!   SHA-256 is stored
//! - a non-admin, a wrong password, an unknown e-mail and an unverified
//!   admin all get the identical 401 body and no cookie
//! - the cookie works for GET on session, order and admin routes; non-GET
//!   without `X-Requested-With: rcommerce-admin` is 403
//! - idle and absolute expiry are enforced; activity never extends past the
//!   absolute expiry
//! - sign-out revokes; role demotion and password change revoke (and the
//!   next request is 401 with the cookie cleared)
//! - bearer-token admin access is unchanged
//! - the status endpoint refuses cancelled/refunded for both kinds of caller
//! - cookie requests and sign-in must come from `admin.origin`: a foreign
//!   `Origin` is 403 (GET included); without `Origin`, `Sec-Fetch-Site` must
//!   be same-origin/none; with neither, only GET/HEAD pass
//! - with `admin.origin` unset, sign-in is refused and the cookie ignored
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; in CI a missing database is a
//! failure, not a skip (rcommerce_core::skip_db_test).

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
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

const PASSWORD: &str = "SessionTestPass123!";
const USER_AGENT: &str = "admin-session-test/1.0";
const COOKIE: &str = "__Host-rc_admin";
const CSRF: (&str, &str) = ("X-Requested-With", "rcommerce-admin");
/// `admin.origin` of the test server; the admin app's requests carry it
const ADMIN_ORIGIN: &str = "https://admin.example.com";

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

async fn build_app_state(pool: PgPool, admin: AdminConfig) -> anyhow::Result<AppState> {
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
        std::path::PathBuf::from("./test_uploads_admin_sessions"),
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
    .with_rate_limiting(RateLimitConfig::default())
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

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(USER_AGENT)
        .no_proxy()
        .build()
        .unwrap()
}

/// A test server with `admin.origin = ADMIN_ORIGIN`
async fn base_url(pool: &PgPool) -> String {
    base_url_with(
        pool,
        AdminConfig {
            origin: Some(ADMIN_ORIGIN.to_string()),
            ..AdminConfig::default()
        },
    )
    .await
}

async fn base_url_with(pool: &PgPool, admin: AdminConfig) -> String {
    let state = build_app_state(pool.clone(), admin).await.unwrap();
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

/// Register + verify an account with `role`; returns (customer_id, email).
async fn create_account(base: &str, pool: &PgPool, role: &str) -> (Uuid, String) {
    let email = format!("session-{}@example.com", Uuid::new_v4());
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email, "password": PASSWORD,
            "first_name": "Session", "last_name": "Tester"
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

async fn sign_in_raw(base: &str, email: &str, password: &str) -> reqwest::Response {
    client()
        .post(format!("{base}/admin/session"))
        .header(reqwest::header::ORIGIN, ADMIN_ORIGIN)
        .header(CSRF.0, CSRF.1)
        .json(&json!({"email": email, "password": password}))
        .send()
        .await
        .unwrap()
}

/// The `Set-Cookie` header of a response, if any
fn set_cookie(resp: &reqwest::Response) -> Option<String> {
    resp.headers()
        .get(reqwest::header::SET_COOKIE)
        .map(|v| v.to_str().unwrap().to_string())
}

/// Sign in as an admin; returns the cookie token.
async fn sign_in(base: &str, email: &str) -> String {
    let resp = sign_in_raw(base, email, PASSWORD).await;
    let cookie = set_cookie(&resp).expect("sign-in sets the cookie");
    assert_eq!(
        resp.status(),
        200,
        "sign-in: {}",
        resp.text().await.unwrap()
    );
    let (pair, _) = cookie.split_once(';').unwrap();
    let (name, token) = pair.split_once('=').unwrap();
    assert_eq!(name, COOKIE);
    token.to_string()
}

fn cookie_header(token: &str) -> String {
    format!("theme=dark; {COOKIE}={token}")
}

/// A request from the admin app: the session cookie and `Origin: ADMIN_ORIGIN`
fn with_cookie(method: reqwest::Method, url: String, token: &str) -> reqwest::RequestBuilder {
    bare_cookie(method, url, token).header(reqwest::header::ORIGIN, ADMIN_ORIGIN)
}

/// A request carrying the session cookie and nothing else (no `Origin`, no
/// `Sec-Fetch-Site`: not a browser)
fn bare_cookie(method: reqwest::Method, url: String, token: &str) -> reqwest::RequestBuilder {
    client()
        .request(method, url)
        .header(reqwest::header::COOKIE, cookie_header(token))
}

async fn bearer(base: &str, email: &str) -> String {
    let resp = client()
        .post(format!("{base}/auth/login"))
        .json(&json!({"email": email, "password": PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    body["access_token"].as_str().unwrap().to_string()
}

async fn seed_order(pool: &PgPool, customer: Uuid, status: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) \
         VALUES ($1, $2, $3, 'session@example.com', 'USD', 10, 10, $4::order_status, 'pending', 'pending')",
    )
    .bind(id)
    .bind(format!("AS-{id}"))
    .bind(customer)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn order_status(pool: &PgPool, order: Uuid) -> String {
    sqlx::query_scalar("SELECT status::text FROM orders WHERE id = $1")
        .bind(order)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

#[derive(Debug, sqlx::FromRow)]
struct SessionRow {
    customer_id: Uuid,
    revoked_reason: Option<String>,
    revoked: bool,
    second_factor_verified: bool,
    ip_address: Option<String>,
    user_agent: Option<String>,
    idle_secs: f64,
    absolute_secs: f64,
}

async fn session_row(pool: &PgPool, token: &str) -> SessionRow {
    sqlx::query_as::<_, SessionRow>(
        "SELECT customer_id, revoked_reason, revoked_at IS NOT NULL AS revoked, \
                second_factor_verified, ip_address, user_agent, \
                EXTRACT(EPOCH FROM idle_expires_at - NOW())::float8 AS idle_secs, \
                EXTRACT(EPOCH FROM absolute_expires_at - NOW())::float8 AS absolute_secs \
         FROM admin_sessions WHERE token_hash = $1",
    )
    .bind(hash(token))
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn audit_actions(pool: &PgPool, id: Uuid) -> Vec<(String, String, Option<bool>)> {
    sqlx::query_as(
        "SELECT action, actor_kind, used_second_factor FROM admin_audit_log \
         WHERE entity_id = $1 OR actor_customer_id = $1 ORDER BY occurred_at, id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn assert_cleared(resp: &reqwest::Response) {
    let cookie = set_cookie(resp).expect("cookie is cleared");
    assert!(cookie.starts_with(&format!("{COOKIE}=;")), "{cookie}");
    assert!(cookie.contains("Max-Age=0"), "{cookie}");
}

#[tokio::test]
async fn sign_in_sets_a_host_only_strict_cookie_and_stores_only_the_hash() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, admin_email) = create_account(&base, &pool, "admin").await;

    // Sign-in is a write: it needs the CSRF header too.
    let resp = client()
        .post(format!("{base}/admin/session"))
        .header(reqwest::header::ORIGIN, ADMIN_ORIGIN)
        .json(&json!({"email": admin_email, "password": PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    assert!(set_cookie(&resp).is_none());

    let resp = sign_in_raw(&base, &admin_email, PASSWORD).await;
    assert_eq!(resp.status(), 200);
    let cookie = set_cookie(&resp).unwrap();
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .unwrap()
            .to_str()
            .unwrap(),
        "no-store"
    );
    let attrs: Vec<String> = cookie
        .split(';')
        .map(|a| a.trim().to_ascii_lowercase())
        .collect();
    for required in ["path=/", "httponly", "secure", "samesite=strict"] {
        assert!(
            attrs.contains(&required.to_string()),
            "{required}: {cookie}"
        );
    }
    assert!(!attrs.iter().any(|a| a.starts_with("domain")), "{cookie}");
    let max_age: i64 = attrs
        .iter()
        .find_map(|a| a.strip_prefix("max-age="))
        .unwrap()
        .parse()
        .unwrap();
    assert!((4 * 3600 - 10..=4 * 3600).contains(&max_age), "{max_age}");
    let token = cookie
        .split(';')
        .next()
        .unwrap()
        .strip_prefix(&format!("{COOKIE}="))
        .unwrap()
        .to_string();
    assert_eq!(token.len(), 43);

    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["state"], "signed_in");
    assert_eq!(body["session"]["admin"]["id"], admin_id.to_string());
    assert_eq!(body["session"]["admin"]["email"], admin_email);
    assert_eq!(body["session"]["admin"]["name"], "Session Tester");
    assert_eq!(body["session"]["has_second_factor"], false);
    assert!(body.to_string().find(&token).is_none(), "token not in body");

    // Stored: the SHA-256, never the token. Without 2FA: 15 min / 4 h.
    let row = session_row(&pool, &token).await;
    assert_eq!(row.customer_id, admin_id);
    assert!(!row.revoked);
    assert!(!row.second_factor_verified);
    assert_eq!(row.ip_address.as_deref(), Some("127.0.0.1"));
    assert_eq!(row.user_agent.as_deref(), Some(USER_AGENT));
    assert!((14.0 * 60.0..=15.0 * 60.0).contains(&row.idle_secs));
    assert!((4.0 * 3600.0 - 60.0..=4.0 * 3600.0).contains(&row.absolute_secs));
    let raw_matches: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM admin_sessions WHERE token_hash = convert_to($1, 'UTF8')",
    )
    .bind(&token)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(raw_matches, 0);

    let actions = audit_actions(&pool, admin_id).await;
    assert_eq!(
        actions,
        vec![(
            "admin.sign_in".to_string(),
            "admin".to_string(),
            Some(false)
        )]
    );
}

#[tokio::test]
async fn every_refused_sign_in_gets_the_same_401() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (customer_id, customer_email) = create_account(&base, &pool, "customer").await;
    let (_manager_id, manager_email) = create_account(&base, &pool, "manager").await;
    let (admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let (_unverified_id, unverified_email) = create_account(&base, &pool, "admin").await;
    sqlx::query("UPDATE customers SET email_verified = false WHERE email = $1")
        .bind(&unverified_email)
        .execute(&pool)
        .await
        .unwrap();
    let unknown = format!("session-unknown-{}@example.com", Uuid::new_v4());

    let mut bodies = Vec::new();
    for (email, password) in [
        (customer_email.as_str(), PASSWORD), // right password, not an admin
        (manager_email.as_str(), PASSWORD),  // right password, not an admin
        (admin_email.as_str(), "WrongPass123!"),
        (unknown.as_str(), PASSWORD),
        (unverified_email.as_str(), PASSWORD),
        ("", ""),
    ] {
        let resp = sign_in_raw(&base, email, password).await;
        assert_eq!(resp.status(), 401, "{email}");
        assert!(set_cookie(&resp).is_none(), "{email}");
        bodies.push(resp.text().await.unwrap());
    }
    assert!(bodies.windows(2).all(|w| w[0] == w[1]), "{bodies:?}");
    let body: Value = serde_json::from_str(&bodies[0]).unwrap();
    assert_eq!(body["error"]["message"], "email, password or code is wrong");

    // No session for anyone; the admin's failure is audited (in the
    // background), the customer's attempt is not.
    let sessions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM admin_sessions s JOIN customers c ON c.id = s.customer_id \
         WHERE c.email = ANY($1)",
    )
    .bind(vec![
        customer_email.clone(),
        manager_email.clone(),
        admin_email.clone(),
        unverified_email.clone(),
    ])
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(sessions, 0);
    let mut failed = 0;
    for _ in 0..40 {
        failed = audit_actions(&pool, admin_id)
            .await
            .iter()
            .filter(|(a, _, _)| a == "admin.sign_in_failed")
            .count();
        if failed > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(failed, 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(audit_actions(&pool, customer_id).await.is_empty());
}

#[tokio::test]
async fn cookie_authenticates_reads_and_writes_need_the_csrf_header() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let (customer_id, _) = create_account(&base, &pool, "customer").await;
    let order = seed_order(&pool, customer_id, "confirmed").await;
    let token = sign_in(&base, &admin_email).await;

    // GET: session, order detail (auth_middleware), admin route (admin_middleware)
    let resp = with_cookie(
        reqwest::Method::GET,
        format!("{base}/admin/session"),
        &token,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["admin"]["id"], admin_id.to_string());
    assert_eq!(body["has_second_factor"], false);
    assert!(body["idle_expires_at"].is_string());
    assert!(body["absolute_expires_at"].is_string());
    for path in [
        format!("orders/{order}"),
        format!("customers/{customer_id}"),
        "orders".to_string(),
        "admin/api-keys".to_string(),
    ] {
        let resp = with_cookie(reqwest::Method::GET, format!("{base}/{path}"), &token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{path}: {}", resp.text().await.unwrap());
    }
    // The admin view was audited as this admin, from a session without 2FA.
    let viewed: Vec<(String, Option<Uuid>, Option<bool>)> = sqlx::query_as(
        "SELECT actor_kind, actor_customer_id, used_second_factor FROM admin_audit_log \
         WHERE entity_id = $1 AND action = 'order.viewed'",
    )
    .bind(order)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        viewed,
        vec![("admin".to_string(), Some(admin_id), Some(false))]
    );

    // Writes without the header: 403, nothing changed.
    let patch = format!("{base}/admin/orders/{order}");
    let resp = with_cookie(reqwest::Method::PATCH, patch.clone(), &token)
        .json(&json!({"test": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    let resp = with_cookie(
        reqwest::Method::PUT,
        format!("{base}/orders/{order}/status"),
        &token,
    )
    .json(&json!({"status": "processing"}))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 403);
    let resp = with_cookie(
        reqwest::Method::POST,
        format!("{base}/admin/session/keepalive"),
        &token,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 403);
    // A wrong header value is no better than none.
    let resp = with_cookie(reqwest::Method::PATCH, patch.clone(), &token)
        .header("X-Requested-With", "XMLHttpRequest")
        .json(&json!({"test": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    assert_eq!(order_status(&pool, order).await, "confirmed");

    // With the header: accepted.
    let resp = with_cookie(reqwest::Method::PATCH, patch, &token)
        .header(CSRF.0, CSRF.1)
        .json(&json!({"test": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
    let resp = with_cookie(
        reqwest::Method::PUT,
        format!("{base}/orders/{order}/status"),
        &token,
    )
    .header(CSRF.0, CSRF.1)
    .json(&json!({"status": "processing"}))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
    assert_eq!(order_status(&pool, order).await, "processing");
    let resp = with_cookie(
        reqwest::Method::POST,
        format!("{base}/admin/session/keepalive"),
        &token,
    )
    .header(CSRF.0, CSRF.1)
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);

    // The cookie cannot mint bearer tokens through the password route.
    let resp = with_cookie(
        reqwest::Method::POST,
        format!("{base}/customers/me/password"),
        &token,
    )
    .header(CSRF.0, CSRF.1)
    .json(&json!({"current_password": PASSWORD, "new_password": "AnotherPass123!"}))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 403);

    // An unknown token: 401 and the cookie is cleared.
    let resp = with_cookie(
        reqwest::Method::GET,
        format!("{base}/orders/{order}"),
        &"A".repeat(43),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 401);
    assert_cleared(&resp);
}

#[tokio::test]
async fn idle_and_absolute_expiry_are_enforced() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (_admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let session_url = format!("{base}/admin/session");

    // Activity moves idle expiry forward ...
    let token = sign_in(&base, &admin_email).await;
    sqlx::query(
        "UPDATE admin_sessions SET idle_expires_at = NOW() + INTERVAL '1 minute' \
         WHERE token_hash = $1",
    )
    .bind(hash(&token))
    .execute(&pool)
    .await
    .unwrap();
    let resp = with_cookie(reqwest::Method::GET, session_url.clone(), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let row = session_row(&pool, &token).await;
    assert!(row.idle_secs > 14.0 * 60.0, "{}", row.idle_secs);

    // ... but never past the absolute expiry.
    sqlx::query(
        "UPDATE admin_sessions SET absolute_expires_at = NOW() + INTERVAL '2 minutes' \
         WHERE token_hash = $1",
    )
    .bind(hash(&token))
    .execute(&pool)
    .await
    .unwrap();
    let resp = with_cookie(
        reqwest::Method::POST,
        format!("{base}/admin/session/keepalive"),
        &token,
    )
    .header(CSRF.0, CSRF.1)
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["idle_expires_at"], body["absolute_expires_at"]);
    let row = session_row(&pool, &token).await;
    assert!(row.idle_secs <= row.absolute_secs + 0.001);

    // Idle expiry passed: 401, cookie cleared, and the session stays dead.
    sqlx::query(
        "UPDATE admin_sessions SET idle_expires_at = NOW() - INTERVAL '1 second' \
         WHERE token_hash = $1",
    )
    .bind(hash(&token))
    .execute(&pool)
    .await
    .unwrap();
    let resp = with_cookie(reqwest::Method::GET, session_url.clone(), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    assert_cleared(&resp);
    let row = session_row(&pool, &token).await;
    assert!(row.idle_secs < 0.0, "a dead session is not revived");

    // Absolute expiry passed (idle still in the future): 401.
    let token = sign_in(&base, &admin_email).await;
    sqlx::query(
        "UPDATE admin_sessions SET absolute_expires_at = NOW() - INTERVAL '1 second', \
             idle_expires_at = NOW() + INTERVAL '10 minutes' \
         WHERE token_hash = $1",
    )
    .bind(hash(&token))
    .execute(&pool)
    .await
    .unwrap();
    for url in [session_url.clone(), format!("{base}/orders")] {
        let resp = with_cookie(reqwest::Method::GET, url, &token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        assert_cleared(&resp);
    }
}

#[tokio::test]
async fn sign_out_revokes_the_session() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let token = sign_in(&base, &admin_email).await;
    let other = sign_in(&base, &admin_email).await;
    let session_url = format!("{base}/admin/session");

    let resp = with_cookie(reqwest::Method::DELETE, session_url.clone(), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "sign-out needs the CSRF header");

    let resp = with_cookie(reqwest::Method::DELETE, session_url.clone(), &token)
        .header(CSRF.0, CSRF.1)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);
    assert_cleared(&resp);
    let row = session_row(&pool, &token).await;
    assert!(row.revoked);
    assert_eq!(row.revoked_reason.as_deref(), Some("sign_out"));

    let resp = with_cookie(reqwest::Method::GET, session_url.clone(), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    assert_cleared(&resp);

    // Only that session ended.
    let resp = with_cookie(reqwest::Method::GET, session_url, &other)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let actions = audit_actions(&pool, admin_id).await;
    let sign_outs: Vec<_> = actions
        .iter()
        .filter(|(a, _, _)| a == "admin.sign_out")
        .collect();
    assert_eq!(sign_outs.len(), 1);
    assert_eq!(sign_outs[0].1, "admin");
}

#[tokio::test]
async fn role_change_revokes_every_session_and_access_ends() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let token = sign_in(&base, &admin_email).await;
    let _jwt = bearer(&base, &admin_email).await; // opens an auth_sessions row

    sqlx::query("UPDATE customers SET role = 'customer' WHERE id = $1")
        .bind(admin_id)
        .execute(&pool)
        .await
        .unwrap();

    let row = session_row(&pool, &token).await;
    assert!(row.revoked);
    assert_eq!(row.revoked_reason.as_deref(), Some("role_change"));
    let live_refresh: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth_sessions WHERE customer_id = $1 AND revoked_at IS NULL",
    )
    .bind(admin_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(live_refresh, 0, "refresh sessions end with the role change");

    for url in [format!("{base}/admin/session"), format!("{base}/orders")] {
        let resp = with_cookie(reqwest::Method::GET, url, &token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        assert_cleared(&resp);
    }

    let revoked: Vec<(String, Value)> = sqlx::query_as(
        "SELECT actor_kind, changes FROM admin_audit_log \
         WHERE entity_id = $1 AND action = 'admin.sessions_revoked'",
    )
    .bind(admin_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0].0, "system");
    assert_eq!(revoked[0].1["before"]["role"], "admin");
    assert_eq!(revoked[0].1["after"]["role"], "customer");
    assert_eq!(revoked[0].1["before"]["live_admin_sessions"], 1);

    // Even a session the trigger could not see (re-opened by hand) fails
    // closed: the role is re-checked on every request.
    sqlx::query(
        "UPDATE admin_sessions SET revoked_at = NULL, revoked_reason = NULL \
         WHERE token_hash = $1",
    )
    .bind(hash(&token))
    .execute(&pool)
    .await
    .unwrap();
    let resp = with_cookie(
        reqwest::Method::GET,
        format!("{base}/admin/session"),
        &token,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 401);
    let row = session_row(&pool, &token).await;
    assert_eq!(row.revoked_reason.as_deref(), Some("not_admin"));

    // A demoted account cannot sign in again either.
    let resp = sign_in_raw(&base, &admin_email, PASSWORD).await;
    assert_eq!(resp.status(), 401);
}

#[tokio::test]
async fn password_change_revokes_admin_sessions() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let token = sign_in(&base, &admin_email).await;
    let jwt = bearer(&base, &admin_email).await;

    let resp = client()
        .post(format!("{base}/customers/me/password"))
        .bearer_auth(&jwt)
        .json(&json!({"current_password": PASSWORD, "new_password": "ChangedPass123!"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());

    let row = session_row(&pool, &token).await;
    assert_eq!(row.revoked_reason.as_deref(), Some("password_change"));
    let resp = with_cookie(
        reqwest::Method::GET,
        format!("{base}/admin/session"),
        &token,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 401);
    assert_cleared(&resp);
    let actions = audit_actions(&pool, admin_id).await;
    assert!(
        actions
            .iter()
            .any(|(a, kind, _)| a == "admin.sessions_revoked" && kind == "system"),
        "{actions:?}"
    );
}

#[tokio::test]
async fn bearer_admin_access_is_unchanged() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (_admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let (customer_id, customer_email) = create_account(&base, &pool, "customer").await;
    let admin_jwt = bearer(&base, &admin_email).await;
    let customer_jwt = bearer(&base, &customer_email).await;
    let order = seed_order(&pool, customer_id, "confirmed").await;

    // Bearer callers need no CSRF header and no cookie.
    let resp = client()
        .get(format!("{base}/orders/{order}"))
        .bearer_auth(&admin_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client()
        .patch(format!("{base}/admin/orders/{order}"))
        .bearer_auth(&admin_jwt)
        .json(&json!({"test": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client()
        .get(format!("{base}/admin/api-keys"))
        .bearer_auth(&admin_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // A bearer token wins over any cookie: a junk cookie changes nothing.
    let resp = client()
        .get(format!("{base}/admin/api-keys"))
        .bearer_auth(&admin_jwt)
        .header(reqwest::header::COOKIE, cookie_header(&"B".repeat(43)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Non-admin bearer and no credentials answer as before.
    let resp = client()
        .get(format!("{base}/admin/api-keys"))
        .bearer_auth(&customer_jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    let resp = client()
        .get(format!("{base}/admin/api-keys"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let resp = client().get(format!("{base}/orders")).send().await.unwrap();
    assert_eq!(resp.status(), 401);
    assert!(set_cookie(&resp).is_none());

    // The audit log keeps NULL used_second_factor for bearer callers.
    let viewed: Vec<(Option<bool>,)> = sqlx::query_as(
        "SELECT used_second_factor FROM admin_audit_log \
         WHERE entity_id = $1 AND action = 'order.viewed'",
    )
    .bind(order)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(viewed, vec![(None,)]);
}

#[tokio::test]
async fn status_change_refuses_cancelled_and_refunded() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (_admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let (customer_id, _) = create_account(&base, &pool, "customer").await;
    let admin_jwt = bearer(&base, &admin_email).await;
    let token = sign_in(&base, &admin_email).await;
    let confirmed = seed_order(&pool, customer_id, "confirmed").await;
    let completed = seed_order(&pool, customer_id, "completed").await;

    for (order, target, hint) in [
        (confirmed, "cancelled", "/cancel"),
        (confirmed, "canceled", "/cancel"),
        (completed, "refunded", "/refund"),
    ] {
        let url = format!("{base}/orders/{order}/status");
        let by_bearer = client()
            .put(url.clone())
            .bearer_auth(&admin_jwt)
            .json(&json!({"status": target}))
            .send()
            .await
            .unwrap();
        let by_cookie = with_cookie(reqwest::Method::PUT, url, &token)
            .header(CSRF.0, CSRF.1)
            .json(&json!({"status": target}))
            .send()
            .await
            .unwrap();
        for resp in [by_bearer, by_cookie] {
            assert_eq!(resp.status(), 400, "{target}");
            let body = resp.text().await.unwrap();
            assert!(body.contains(hint), "{target}: {body}");
        }
    }
    assert_eq!(order_status(&pool, confirmed).await, "confirmed");
    assert_eq!(order_status(&pool, completed).await, "completed");
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM admin_audit_log \
         WHERE entity_id = ANY($1) AND action = 'order.status_changed'",
    )
    .bind(vec![confirmed, completed])
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 0, "a refused change writes no audit row");
}

#[tokio::test]
async fn sign_in_sweeps_long_ended_sessions() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let old = sign_in(&base, &admin_email).await;
    let recent = sign_in(&base, &admin_email).await;
    sqlx::query(
        "UPDATE admin_sessions SET revoked_at = NOW() - INTERVAL '31 days', \
             revoked_reason = 'sign_out' WHERE token_hash = $1",
    )
    .bind(hash(&old))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE admin_sessions SET revoked_at = NOW() - INTERVAL '29 days', \
             revoked_reason = 'sign_out' WHERE token_hash = $1",
    )
    .bind(hash(&recent))
    .execute(&pool)
    .await
    .unwrap();

    let _ = sign_in(&base, &admin_email).await;
    let left: Vec<(Vec<u8>,)> =
        sqlx::query_as("SELECT token_hash FROM admin_sessions WHERE customer_id = $1")
            .bind(admin_id)
            .fetch_all(&pool)
            .await
            .unwrap();
    let left: Vec<Vec<u8>> = left.into_iter().map(|(h,)| h).collect();
    assert!(!left.contains(&hash(&old)), "ended > 30 days ago: deleted");
    assert!(left.contains(&hash(&recent)), "ended < 30 days ago: kept");
    assert_eq!(left.len(), 2);
}

/// A 403 with `code`, and no cookie change
async fn assert_forbidden(resp: reqwest::Response, code: &str, what: &str) {
    assert_eq!(resp.status(), 403, "{what}");
    assert!(set_cookie(&resp).is_none(), "{what}");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], code, "{what}: {body}");
}

/// Pull the session's idle expiry in to one minute, so a request that
/// reached the session lookup is visible (it moves idle expiry forward).
async fn shorten_idle(pool: &PgPool, token: &str) {
    sqlx::query(
        "UPDATE admin_sessions SET idle_expires_at = NOW() + INTERVAL '1 minute' \
         WHERE token_hash = $1",
    )
    .bind(hash(token))
    .execute(pool)
    .await
    .unwrap();
}

async fn assert_not_touched(pool: &PgPool, token: &str, what: &str) {
    let row = session_row(pool, token).await;
    assert!(row.idle_secs < 2.0 * 60.0, "{what}: session was looked up");
}

#[tokio::test]
async fn cookie_write_from_a_foreign_origin_is_refused() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (_admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let (customer_id, _) = create_account(&base, &pool, "customer").await;
    let order = seed_order(&pool, customer_id, "confirmed").await;
    let token = sign_in(&base, &admin_email).await;
    shorten_idle(&pool, &token).await;

    for origin in [
        "https://shop.example.com",
        "http://admin.example.com",
        "https://admin.example.com:8443",
        "https://evil.example",
        "null",
    ] {
        // Even with the CSRF header and a same-origin Sec-Fetch-Site
        let resp = bare_cookie(
            reqwest::Method::PUT,
            format!("{base}/orders/{order}/status"),
            &token,
        )
        .header(reqwest::header::ORIGIN, origin)
        .header("Sec-Fetch-Site", "same-origin")
        .header(CSRF.0, CSRF.1)
        .json(&json!({"status": "processing"}))
        .send()
        .await
        .unwrap();
        assert_forbidden(resp, "origin_not_allowed", origin).await;
        let resp = bare_cookie(
            reqwest::Method::POST,
            format!("{base}/admin/session/keepalive"),
            &token,
        )
        .header(reqwest::header::ORIGIN, origin)
        .header(CSRF.0, CSRF.1)
        .send()
        .await
        .unwrap();
        assert_forbidden(resp, "origin_not_allowed", origin).await;

        // Sign-in from that origin: refused, no session opened
        let resp = client()
            .post(format!("{base}/admin/session"))
            .header(reqwest::header::ORIGIN, origin)
            .header(CSRF.0, CSRF.1)
            .json(&json!({"email": admin_email, "password": PASSWORD}))
            .send()
            .await
            .unwrap();
        assert_forbidden(resp, "origin_not_allowed", origin).await;
    }
    assert_eq!(order_status(&pool, order).await, "confirmed");
    assert_not_touched(&pool, &token, "foreign-origin write").await;
    let sessions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM admin_sessions s JOIN customers c ON c.id = s.customer_id \
         WHERE c.email = $1",
    )
    .bind(&admin_email)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(sessions, 1, "only the original sign-in opened a session");
}

#[tokio::test]
async fn cookie_read_from_a_foreign_origin_is_refused() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (_admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let (customer_id, _) = create_account(&base, &pool, "customer").await;
    let order = seed_order(&pool, customer_id, "confirmed").await;
    let token = sign_in(&base, &admin_email).await;
    shorten_idle(&pool, &token).await;

    for path in [
        "admin/session".to_string(),
        format!("orders/{order}"),
        "orders".to_string(),
        "admin/api-keys".to_string(),
    ] {
        for origin in ["https://shop.example.com", "null"] {
            let resp = bare_cookie(reqwest::Method::GET, format!("{base}/{path}"), &token)
                .header(reqwest::header::ORIGIN, origin)
                .send()
                .await
                .unwrap();
            assert_forbidden(resp, "origin_not_allowed", &format!("{path} {origin}")).await;
        }
    }
    assert_not_touched(&pool, &token, "foreign-origin read").await;
}

#[tokio::test]
async fn same_site_or_cross_site_without_origin_is_refused() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (_admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let token = sign_in(&base, &admin_email).await;
    shorten_idle(&pool, &token).await;
    let session_url = format!("{base}/admin/session");

    for site in ["same-site", "cross-site"] {
        let resp = bare_cookie(reqwest::Method::GET, session_url.clone(), &token)
            .header("Sec-Fetch-Site", site)
            .send()
            .await
            .unwrap();
        assert_forbidden(resp, "origin_not_allowed", site).await;
        let resp = bare_cookie(
            reqwest::Method::POST,
            format!("{base}/admin/session/keepalive"),
            &token,
        )
        .header("Sec-Fetch-Site", site)
        .header(CSRF.0, CSRF.1)
        .send()
        .await
        .unwrap();
        assert_forbidden(resp, "origin_not_allowed", site).await;
    }
    assert_not_touched(&pool, &token, "same-site").await;
}

#[tokio::test]
async fn write_without_origin_or_fetch_metadata_is_refused() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (_admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let (customer_id, _) = create_account(&base, &pool, "customer").await;
    let order = seed_order(&pool, customer_id, "confirmed").await;
    let token = sign_in(&base, &admin_email).await;
    shorten_idle(&pool, &token).await;

    // Writes: 403 even with the CSRF header
    let resp = bare_cookie(
        reqwest::Method::PUT,
        format!("{base}/orders/{order}/status"),
        &token,
    )
    .header(CSRF.0, CSRF.1)
    .json(&json!({"status": "processing"}))
    .send()
    .await
    .unwrap();
    assert_forbidden(resp, "origin_not_allowed", "PUT status").await;
    let resp = bare_cookie(
        reqwest::Method::POST,
        format!("{base}/admin/session/keepalive"),
        &token,
    )
    .header(CSRF.0, CSRF.1)
    .send()
    .await
    .unwrap();
    assert_forbidden(resp, "origin_not_allowed", "keepalive").await;
    let resp = bare_cookie(
        reqwest::Method::DELETE,
        format!("{base}/admin/session"),
        &token,
    )
    .header(CSRF.0, CSRF.1)
    .send()
    .await
    .unwrap();
    assert_forbidden(resp, "origin_not_allowed", "sign-out").await;
    let resp = client()
        .post(format!("{base}/admin/session"))
        .header(CSRF.0, CSRF.1)
        .json(&json!({"email": admin_email, "password": PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_forbidden(resp, "origin_not_allowed", "sign-in").await;
    assert_eq!(order_status(&pool, order).await, "confirmed");
    assert_not_touched(&pool, &token, "header-less write").await;
    assert!(!session_row(&pool, &token).await.revoked);

    // Reads still pass (non-browser tooling, older browsers)
    let resp = bare_cookie(
        reqwest::Method::GET,
        format!("{base}/admin/session"),
        &token,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn the_admin_apps_own_requests_pass() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(&pool).await;
    let (_admin_id, admin_email) = create_account(&base, &pool, "admin").await;
    let (customer_id, _) = create_account(&base, &pool, "customer").await;
    let order = seed_order(&pool, customer_id, "confirmed").await;
    let token = sign_in(&base, &admin_email).await; // Origin: ADMIN_ORIGIN

    // Origin == admin.origin: GET, and a write with the CSRF header
    let resp = with_cookie(
        reqwest::Method::GET,
        format!("{base}/admin/session"),
        &token,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = with_cookie(
        reqwest::Method::PUT,
        format!("{base}/orders/{order}/status"),
        &token,
    )
    .header(CSRF.0, CSRF.1)
    .json(&json!({"status": "processing"}))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
    assert_eq!(order_status(&pool, order).await, "processing");

    // Same-origin fetch without Origin (browsers omit it on same-origin GET)
    for site in ["same-origin", "none"] {
        let resp = bare_cookie(
            reqwest::Method::GET,
            format!("{base}/admin/session"),
            &token,
        )
        .header("Sec-Fetch-Site", site)
        .send()
        .await
        .unwrap();
        assert_eq!(resp.status(), 200, "{site}");
    }
    let resp = bare_cookie(
        reqwest::Method::POST,
        format!("{base}/admin/session/keepalive"),
        &token,
    )
    .header("Sec-Fetch-Site", "same-origin")
    .header(CSRF.0, CSRF.1)
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);

    // Sign-in by a same-origin page that sent no Origin
    let resp = client()
        .post(format!("{base}/admin/session"))
        .header("Sec-Fetch-Site", "same-origin")
        .header(CSRF.0, CSRF.1)
        .json(&json!({"email": admin_email, "password": PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(set_cookie(&resp).is_some());
}

#[tokio::test]
async fn without_admin_origin_cookie_sessions_are_off() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let enabled = base_url(&pool).await;
    let disabled = base_url_with(&pool, AdminConfig::default()).await;
    let (_admin_id, admin_email) = create_account(&enabled, &pool, "admin").await;
    // A live session from a server that had sessions on
    let token = sign_in(&enabled, &admin_email).await;
    shorten_idle(&pool, &token).await;

    // Sign-in refused, whatever the headers
    let resp = sign_in_raw(&disabled, &admin_email, PASSWORD).await;
    assert_forbidden(resp, "admin_sessions_disabled", "sign-in").await;
    let resp = client()
        .post(format!("{disabled}/admin/session"))
        .header("Sec-Fetch-Site", "same-origin")
        .header(CSRF.0, CSRF.1)
        .json(&json!({"email": admin_email, "password": PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_forbidden(resp, "admin_sessions_disabled", "sign-in").await;

    // The cookie is not honoured, not even with the matching Origin
    for path in ["admin/session", "orders", "admin/api-keys"] {
        let resp = with_cookie(reqwest::Method::GET, format!("{disabled}/{path}"), &token)
            .send()
            .await
            .unwrap();
        assert_forbidden(resp, "admin_sessions_disabled", path).await;
    }
    let resp = with_cookie(
        reqwest::Method::POST,
        format!("{disabled}/admin/session/keepalive"),
        &token,
    )
    .header(CSRF.0, CSRF.1)
    .send()
    .await
    .unwrap();
    assert_forbidden(resp, "admin_sessions_disabled", "keepalive").await;
    assert_not_touched(&pool, &token, "disabled server").await;

    // Bearer tokens are unaffected
    let jwt = bearer(&disabled, &admin_email).await;
    let resp = client()
        .get(format!("{disabled}/admin/api-keys"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
}
