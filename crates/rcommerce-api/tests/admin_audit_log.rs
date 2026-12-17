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

//! Admin audit log (migration 030, services/admin_audit.rs).
//!
//! Pins:
//! - an admin cancel writes exactly one 'order.cancelled' row with the
//!   actor, client IP, user agent and only the changed fields before/after
//! - an admin fulfillment writes its 'fulfillment.created' row (recorded in
//!   the fulfillment's own transaction)
//! - admin sign-in and admin detail views are logged; list views and a
//!   customer viewing their own order are not
//! - flagging an order as a test order writes 'order.test_flag_changed'
//!   with the flag before/after
//! - a real order refund writes 'order.refunded' with the refunded amount;
//!   refunding an already-refunded order neither refunds nor logs again
//! - a status change writes before/after plus the admin's note
//! - cancelling a part-refunded paid order refunds only the remainder and
//!   the cancel row records that refund
//! - cancel still succeeds when its (post-commit) audit insert fails
//! - the table is append-only: UPDATE, DELETE and TRUNCATE are refused
//! - a failed login for a NON-admin e-mail (or an unknown one) writes no row,
//!   while a failed login for an admin e-mail writes exactly one
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; in CI a missing database is a
//! failure, not a skip (rcommerce_core::skip_db_test).

use std::sync::{Arc, Mutex};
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
use rcommerce_core::services::admin_audit::{self, AuditAction, AuditActor, AuditEvent};
use rcommerce_core::services::{
    AuthService, CartService, CheckoutConfig, CheckoutService, CouponService, CustomerService,
    OrderService, ProductService,
};
use rcommerce_core::shipping::ShippingProviderFactory;
use rcommerce_core::{Config, FileUploadService, StripeGateway};
use rust_decimal::Decimal;

const PASSWORD: &str = "AuditTestPass123!";
const USER_AGENT: &str = "audit-log-test/1.0";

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

/// Legacy-gateway double for the order service's refunds: records the
/// amount of every refund call and refunds exactly what was asked (the
/// payment's 100 when no amount is given).
#[derive(Clone, Default)]
struct RecordingGateway {
    refunds: Arc<Mutex<Vec<Option<Decimal>>>>,
}

impl RecordingGateway {
    fn refund_calls(&self) -> Vec<Option<Decimal>> {
        self.refunds.lock().unwrap().clone()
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
        Err(rcommerce_core::Error::payment_error(
            "unexpected create call",
        ))
    }

    async fn confirm_payment(&self, _payment_id: &str) -> rcommerce_core::Result<Payment> {
        Err(rcommerce_core::Error::payment_error(
            "unexpected confirm call",
        ))
    }

    async fn capture_payment(
        &self,
        _payment_id: &str,
        _amount: Option<Decimal>,
    ) -> rcommerce_core::Result<Payment> {
        Err(rcommerce_core::Error::payment_error(
            "unexpected capture call",
        ))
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
            created_at: chrono::Utc::now(),
        })
    }

    async fn get_payment(&self, _payment_id: &str) -> rcommerce_core::Result<Payment> {
        Err(rcommerce_core::Error::payment_error("unexpected get call"))
    }

    async fn handle_webhook(
        &self,
        _payload: &[u8],
        _signature: &str,
    ) -> rcommerce_core::Result<WebhookEvent> {
        Err(rcommerce_core::Error::payment_error(
            "unexpected webhook call",
        ))
    }
}

async fn build_app_state(pool: PgPool) -> anyhow::Result<AppState> {
    build_app_state_with_gateway(
        pool,
        Box::new(StripeGateway::new(
            "sk_test_dummy".to_string(),
            "whsec_dummy".to_string(),
        )),
    )
    .await
}

async fn build_app_state_with_gateway(
    pool: PgPool,
    order_gateway: Box<dyn PaymentGateway>,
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
        order_gateway,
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
        std::path::PathBuf::from("./test_uploads_audit"),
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

/// Public + auth-required groups as server.rs mounts them.
fn app(state: AppState) -> Router {
    let routes = Router::new()
        .merge(rcommerce_api::routes::auth_public_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            optional_auth_middleware,
        ));
    let protected = Router::new()
        .merge(rcommerce_api::routes::order_router())
        .merge(rcommerce_api::routes::customer_router())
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
        .user_agent(USER_AGENT)
        .no_proxy()
        .build()
        .unwrap()
}

async fn base_url(state: AppState) -> String {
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

/// Register + verify an account (optionally promoted to admin); returns
/// (customer_id, email).
async fn create_account(base: &str, pool: &PgPool, admin: bool) -> (Uuid, String) {
    let email = format!("audit-{}@example.com", Uuid::new_v4());
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email, "password": PASSWORD,
            "first_name": "Audit", "last_name": "Tester"
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "register: {}",
        resp.text().await.unwrap()
    );
    let role = if admin { "admin" } else { "customer" };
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

async fn login(base: &str, email: &str, password: &str) -> reqwest::Response {
    client()
        .post(format!("{base}/auth/login"))
        .json(&json!({"email": email, "password": password}))
        .send()
        .await
        .unwrap()
}

async fn token(base: &str, email: &str) -> String {
    let resp = login(base, email, PASSWORD).await;
    assert!(
        resp.status().is_success(),
        "login: {}",
        resp.text().await.unwrap()
    );
    let body: Value = resp.json().await.unwrap();
    body["access_token"].as_str().unwrap().to_string()
}

/// One order owned by `customer`, with one line so it can be fulfilled.
async fn seed_order(pool: &PgPool, customer: Uuid, status: &str) -> Uuid {
    let product = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO products (id, title, slug, price, inventory_quantity) \
         VALUES ($1, 'Audit Product', $2, 10, 0)",
    )
    .bind(product)
    .bind(format!("audit-{product}"))
    .execute(pool)
    .await
    .unwrap();
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) \
         VALUES ($1, $2, $3, 'audit@example.com', 'USD', 10, 10, $4::order_status, 'pending', 'pending')",
    )
    .bind(id)
    .bind(format!("AU-{id}"))
    .bind(customer)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO order_items (order_id, product_id, title, quantity, price, total) \
         VALUES ($1, $2, 'Audit Product', 1, 10, 10)",
    )
    .bind(id)
    .bind(product)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// A confirmed order for `customer`, paid 100 USD through the 'mock'
/// gateway (one payment row), with one line.
async fn seed_paid_order(pool: &PgPool, customer: Uuid) -> Uuid {
    let order = seed_order(pool, customer, "confirmed").await;
    sqlx::query(
        "UPDATE orders SET subtotal = 100, total = 100, payment_status = 'paid' WHERE id = $1",
    )
    .bind(order)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) \
         VALUES ($1, $2, 100, 'USD', 'paid', 'mock', $3)",
    )
    .bind(Uuid::new_v4())
    .bind(order)
    .bind(format!("pi_{}", Uuid::new_v4().simple()))
    .execute(pool)
    .await
    .unwrap();
    order
}

async fn post(base: &str, token: &str, path: &str, body: Value) -> reqwest::Response {
    client()
        .post(format!("{base}/{path}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap()
}

/// A JSON money string as a number ("60" and "60.00" are the same amount).
fn amount(value: &Value) -> Decimal {
    value
        .as_str()
        .unwrap_or_else(|| panic!("amount is not a string: {value}"))
        .parse()
        .unwrap()
}

#[derive(Debug, sqlx::FromRow)]
struct Row {
    actor_customer_id: Option<Uuid>,
    actor_kind: String,
    action: String,
    entity_type: Option<String>,
    entity_id: Option<Uuid>,
    ip_address: Option<String>,
    user_agent: Option<String>,
    used_second_factor: Option<bool>,
    changes: Option<Value>,
}

/// Rows about one entity (or by one actor), oldest first.
async fn rows_for(pool: &PgPool, id: Uuid) -> Vec<Row> {
    sqlx::query_as::<_, Row>(
        "SELECT actor_customer_id, actor_kind, action, entity_type, entity_id, ip_address, \
                user_agent, used_second_factor, changes \
         FROM admin_audit_log WHERE entity_id = $1 OR actor_customer_id = $1 \
         ORDER BY occurred_at, id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn with_action<'a>(rows: &'a [Row], action: &str) -> Vec<&'a Row> {
    rows.iter().filter(|r| r.action == action).collect()
}

/// Failed sign-ins are recorded in the background; wait for them.
async fn wait_for_rows(pool: &PgPool, id: Uuid, action: &str, want: usize) -> usize {
    for _ in 0..40 {
        let n = with_action(&rows_for(pool, id).await, action).len();
        if n >= want {
            return n;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    with_action(&rows_for(pool, id).await, action).len()
}

#[tokio::test]
async fn admin_cancel_writes_one_row_with_changed_fields() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(build_app_state(pool.clone()).await.unwrap()).await;
    let (admin_id, admin_email) = create_account(&base, &pool, true).await;
    let (customer_id, _) = create_account(&base, &pool, false).await;
    let admin_token = token(&base, &admin_email).await;
    let order = seed_order(&pool, customer_id, "confirmed").await;

    // Sign-in was audited.
    let sign_ins = with_action(&rows_for(&pool, admin_id).await, "admin.sign_in").len();
    assert_eq!(sign_ins, 1, "admin sign-in must be logged once");

    let resp = client()
        .post(format!("{base}/orders/{order}/cancel"))
        .bearer_auth(&admin_token)
        .json(&json!({"reason": "customer asked"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "cancel: {}", resp.text().await.unwrap());

    let rows = rows_for(&pool, order).await;
    let cancels = with_action(&rows, "order.cancelled");
    assert_eq!(cancels.len(), 1, "exactly one cancel row: {rows:?}");
    let row = cancels[0];
    assert_eq!(row.actor_customer_id, Some(admin_id));
    assert_eq!(row.actor_kind, "admin");
    assert_eq!(row.entity_type.as_deref(), Some("order"));
    assert_eq!(row.entity_id, Some(order));
    assert_eq!(row.ip_address.as_deref(), Some("127.0.0.1"));
    assert_eq!(row.user_agent.as_deref(), Some(USER_AGENT));
    assert_eq!(row.used_second_factor, None);
    // payment_status did not change and nothing was refunded (unpaid order),
    // so neither is recorded; the admin's reason is.
    assert_eq!(
        row.changes,
        Some(json!({
            "before": {"status": "confirmed"},
            "after": {"status": "cancelled"},
            "reason": "customer asked",
        }))
    );
}

#[tokio::test]
async fn real_refund_is_logged_once_and_a_repeat_refunds_nothing() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = RecordingGateway::default();
    let state = build_app_state_with_gateway(pool.clone(), Box::new(gateway.clone()))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (admin_id, admin_email) = create_account(&base, &pool, true).await;
    let (customer_id, _) = create_account(&base, &pool, false).await;
    let admin_token = token(&base, &admin_email).await;
    let order = seed_paid_order(&pool, customer_id).await;

    let path = format!("orders/{order}/refund");
    let resp = post(
        &base,
        &admin_token,
        &path,
        json!({"reason": "item damaged"}),
    )
    .await;
    assert_eq!(resp.status(), 200, "refund: {}", resp.text().await.unwrap());
    // A "full" refund now asks for the refundable remainder explicitly
    // (100 here), never an unbounded amount.
    assert_eq!(gateway.refund_calls(), vec![Some(Decimal::new(100, 0))]);

    let rows = rows_for(&pool, order).await;
    let refunds = with_action(&rows, "order.refunded");
    assert_eq!(refunds.len(), 1, "{rows:?}");
    assert_eq!(refunds[0].actor_customer_id, Some(admin_id));
    let changes = refunds[0].changes.as_ref().unwrap();
    assert_eq!(changes["before"]["refund"], Value::Null);
    assert_eq!(
        amount(&changes["after"]["refund"]["amount"]),
        Decimal::new(100, 0)
    );
    assert_eq!(changes["after"]["refund"]["currency"], "USD");
    assert_eq!(changes["before"]["status"], "confirmed");
    assert_eq!(changes["after"]["status"], "refunded");
    assert_eq!(changes["after"]["payment_status"], "refunded");
    assert_eq!(changes["reason"], "item damaged");

    // Already refunded: same 200 answer, but no gateway call and no row.
    let resp = post(&base, &admin_token, &path, json!({"reason": "again"})).await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "refunded");
    assert_eq!(
        gateway.refund_calls(),
        vec![Some(Decimal::new(100, 0))],
        "no second refund"
    );
    let rows = rows_for(&pool, order).await;
    assert_eq!(with_action(&rows, "order.refunded").len(), 1, "{rows:?}");
}

#[tokio::test]
async fn status_change_is_logged_with_before_after_and_note() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(build_app_state(pool.clone()).await.unwrap()).await;
    let (admin_id, admin_email) = create_account(&base, &pool, true).await;
    let (customer_id, _) = create_account(&base, &pool, false).await;
    let admin_token = token(&base, &admin_email).await;
    let order = seed_order(&pool, customer_id, "confirmed").await;

    let resp = client()
        .put(format!("{base}/orders/{order}/status"))
        .bearer_auth(&admin_token)
        .json(&json!({"status": "processing", "reason": "picked and packed"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "status: {}", resp.text().await.unwrap());

    let rows = rows_for(&pool, order).await;
    let changed = with_action(&rows, "order.status_changed");
    assert_eq!(changed.len(), 1, "{rows:?}");
    assert_eq!(changed[0].actor_customer_id, Some(admin_id));
    assert_eq!(
        changed[0].changes,
        Some(json!({
            "before": {"status": "confirmed"},
            "after": {"status": "processing"},
            "reason": "picked and packed",
        }))
    );
}

/// Pay 100, refund 40, cancel: the cancel refunds the remaining 60 (not a
/// "full" refund of a part-refunded payment) and its audit row says so.
#[tokio::test]
async fn cancel_after_partial_refund_refunds_the_remainder_and_logs_it() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = RecordingGateway::default();
    let state = build_app_state_with_gateway(pool.clone(), Box::new(gateway.clone()))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (_admin_id, admin_email) = create_account(&base, &pool, true).await;
    let (customer_id, _) = create_account(&base, &pool, false).await;
    let admin_token = token(&base, &admin_email).await;
    let order = seed_paid_order(&pool, customer_id).await;

    let resp = post(
        &base,
        &admin_token,
        &format!("orders/{order}/refund"),
        json!({"amount": "40"}),
    )
    .await;
    assert_eq!(
        resp.status(),
        200,
        "partial: {}",
        resp.text().await.unwrap()
    );
    let rows = rows_for(&pool, order).await;
    let partial = with_action(&rows, "order.refunded");
    assert_eq!(partial.len(), 1);
    assert_eq!(
        amount(&partial[0].changes.as_ref().unwrap()["after"]["refund"]["amount"]),
        Decimal::new(40, 0)
    );

    let resp = post(
        &base,
        &admin_token,
        &format!("orders/{order}/cancel"),
        json!({}),
    )
    .await;
    assert_eq!(resp.status(), 200, "cancel: {}", resp.text().await.unwrap());
    assert_eq!(
        gateway.refund_calls(),
        vec![Some(Decimal::new(40, 0)), Some(Decimal::new(60, 0))],
        "cancel must refund exactly the remainder"
    );

    let rows = rows_for(&pool, order).await;
    let cancels = with_action(&rows, "order.cancelled");
    assert_eq!(cancels.len(), 1, "{rows:?}");
    let changes = cancels[0].changes.as_ref().unwrap();
    assert_eq!(changes["before"]["status"], "confirmed");
    assert_eq!(changes["after"]["status"], "cancelled");
    assert_eq!(changes["before"]["refund"], Value::Null);
    assert_eq!(
        amount(&changes["after"]["refund"]["amount"]),
        Decimal::new(60, 0)
    );
    assert_eq!(changes["after"]["refund"]["currency"], "USD");
    // No reason typed: the default text is not stored as the admin's words.
    assert!(changes.get("reason").is_none(), "{changes}");
}

/// Cancel is committed before its audit insert; if the insert fails the
/// cancel still succeeds (the event goes to the error log instead).
#[tokio::test]
async fn cancel_succeeds_when_the_audit_insert_fails() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(build_app_state(pool.clone()).await.unwrap()).await;
    let (_admin_id, admin_email) = create_account(&base, &pool, true).await;
    let (customer_id, _) = create_account(&base, &pool, false).await;
    let admin_token = token(&base, &admin_email).await;
    let order = seed_order(&pool, customer_id, "confirmed").await;

    // Make inserts about THIS order fail (reusing the append-only function,
    // which raises for any operation); every other row is unaffected, so
    // concurrent tests are not disturbed. Dropped before asserting.
    let trigger = format!("audit_fail_{}", order.simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER {trigger} BEFORE INSERT ON admin_audit_log FOR EACH ROW \
         WHEN (NEW.entity_id = '{order}'::uuid) \
         EXECUTE FUNCTION admin_audit_log_append_only()"
    )))
    .execute(&pool)
    .await
    .unwrap();

    let resp = post(
        &base,
        &admin_token,
        &format!("orders/{order}/cancel"),
        json!({"reason": "audit outage"}),
    )
    .await;
    let status = resp.status();
    let body = resp.text().await.unwrap();

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER {trigger} ON admin_audit_log"
    )))
    .execute(&pool)
    .await
    .unwrap();

    assert_eq!(status, 200, "cancel must still succeed: {body}");
    let db_status: String = sqlx::query_scalar("SELECT status::text FROM orders WHERE id = $1")
        .bind(order)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(db_status, "cancelled");
    assert!(rows_for(&pool, order).await.is_empty());
}

#[tokio::test]
async fn admin_fulfillment_and_views_are_logged_but_lists_and_own_views_are_not() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(build_app_state(pool.clone()).await.unwrap()).await;
    let (admin_id, admin_email) = create_account(&base, &pool, true).await;
    let (customer_id, customer_email) = create_account(&base, &pool, false).await;
    let admin_token = token(&base, &admin_email).await;
    let customer_token = token(&base, &customer_email).await;
    let order = seed_order(&pool, customer_id, "confirmed").await;

    // The customer viewing their own order is not admin activity.
    let resp = client()
        .get(format!("{base}/orders/{order}"))
        .bearer_auth(&customer_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(rows_for(&pool, order).await.is_empty());

    // Admin list: not logged. Admin detail views: logged. (Only the order
    // list is exercised: the admin customer list decodes every customer row in
    // the shared database, and other suites insert customers without names,
    // which that endpoint cannot decode. It has no audit hook either way.)
    let resp = client()
        .get(format!("{base}/orders"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "orders");
    let before_views = rows_for(&pool, admin_id).await.len();
    assert_eq!(before_views, 1, "only the sign-in so far");

    let resp = client()
        .get(format!("{base}/orders/{order}"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client()
        .get(format!("{base}/customers/{customer_id}"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        with_action(&rows_for(&pool, order).await, "order.viewed").len(),
        1
    );
    let customer_rows = rows_for(&pool, customer_id).await;
    let viewed = with_action(&customer_rows, "customer.viewed");
    assert_eq!(viewed.len(), 1);
    assert_eq!(viewed[0].actor_customer_id, Some(admin_id));

    let resp = client()
        .post(format!("{base}/orders/{order}/fulfillments"))
        .bearer_auth(&admin_token)
        .json(&json!({"carrier": "dhl", "tracking_number": "1234567890"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        201,
        "fulfillment: {}",
        resp.text().await.unwrap()
    );
    let rows = rows_for(&pool, order).await;
    let created = with_action(&rows, "fulfillment.created");
    assert_eq!(created.len(), 1, "{rows:?}");
    let changes = created[0].changes.as_ref().unwrap();
    assert_eq!(changes["before"]["fulfillment_status"], "pending");
    assert_eq!(changes["after"]["fulfillment_status"], "shipped");
    assert_eq!(changes["after"]["fulfillment"]["carrier"], "DHL");
    assert_eq!(changes["before"]["fulfillment"], Value::Null);
}

#[tokio::test]
async fn admin_test_flag_change_is_logged_with_before_and_after() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(build_app_state(pool.clone()).await.unwrap()).await;
    let (admin_id, admin_email) = create_account(&base, &pool, true).await;
    let (customer_id, _) = create_account(&base, &pool, false).await;
    let admin_token = token(&base, &admin_email).await;
    let order = seed_order(&pool, customer_id, "confirmed").await;

    let resp = client()
        .patch(format!("{base}/admin/orders/{order}"))
        .bearer_auth(&admin_token)
        .json(&json!({"test": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "flag: {}", resp.text().await.unwrap());

    let rows = rows_for(&pool, order).await;
    let flagged = with_action(&rows, "order.test_flag_changed");
    assert_eq!(flagged.len(), 1, "{rows:?}");
    assert_eq!(flagged[0].actor_customer_id, Some(admin_id));
    assert_eq!(
        flagged[0].changes,
        Some(json!({"before": {"test": false}, "after": {"test": true}}))
    );

    // Unknown order: 404 and no row.
    let missing = Uuid::new_v4();
    let resp = client()
        .patch(format!("{base}/admin/orders/{missing}"))
        .bearer_auth(&admin_token)
        .json(&json!({"test": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    assert!(rows_for(&pool, missing).await.is_empty());
}

/// A refused change writes no row: the audit insert only runs after the
/// change succeeded.
#[tokio::test]
async fn failed_admin_change_writes_no_row() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(build_app_state(pool.clone()).await.unwrap()).await;
    let (_admin_id, admin_email) = create_account(&base, &pool, true).await;
    let (customer_id, _) = create_account(&base, &pool, false).await;
    let admin_token = token(&base, &admin_email).await;
    // A completed order can be neither cancelled nor moved back to pending.
    let order = seed_order(&pool, customer_id, "completed").await;

    let resp = client()
        .post(format!("{base}/orders/{order}/cancel"))
        .bearer_auth(&admin_token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_client_error(), "cancel: {}", resp.status());
    let resp = client()
        .put(format!("{base}/orders/{order}/status"))
        .bearer_auth(&admin_token)
        .json(&json!({"status": "pending"}))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_client_error(), "status: {}", resp.status());
    // Unpaid order: the refund is refused before any gateway call.
    let resp = client()
        .post(format!("{base}/orders/{order}/refund"))
        .bearer_auth(&admin_token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_client_error(), "refund: {}", resp.status());

    assert!(rows_for(&pool, order).await.is_empty());
}

#[tokio::test]
async fn audit_rows_cannot_be_updated_deleted_or_truncated() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let entity = Uuid::new_v4();
    let event = AuditEvent::new(
        AuditActor::Admin {
            customer_id: Uuid::new_v4(),
        },
        AuditAction::OrderViewed,
    )
    .entity("order", entity);
    admin_audit::record(&pool, &event).await.unwrap();

    let update = sqlx::query("UPDATE admin_audit_log SET action = 'tampered' WHERE id = $1")
        .bind(event.id)
        .execute(&pool)
        .await;
    assert!(update.is_err(), "UPDATE must be refused");
    let delete = sqlx::query("DELETE FROM admin_audit_log WHERE id = $1")
        .bind(event.id)
        .execute(&pool)
        .await;
    assert!(delete.is_err(), "DELETE must be refused");
    // TRUNCATE inside a transaction that is rolled back, so even if the
    // trigger were missing the test could not wipe a shared database's log.
    let mut tx = pool.begin().await.unwrap();
    let truncate = sqlx::query("TRUNCATE admin_audit_log")
        .execute(&mut *tx)
        .await;
    tx.rollback().await.unwrap();
    assert!(truncate.is_err(), "TRUNCATE must be refused");

    let rows = rows_for(&pool, entity).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, "order.viewed");

    // Recording inside a transaction that rolls back leaves no row.
    let rolled_back = AuditEvent::new(AuditActor::System, AuditAction::OrderViewed)
        .entity("order", Uuid::new_v4());
    let mut tx = pool.begin().await.unwrap();
    admin_audit::record(&mut *tx, &rolled_back).await.unwrap();
    tx.rollback().await.unwrap();
    assert!(rows_for(&pool, rolled_back.entity_id.unwrap())
        .await
        .is_empty());
}

#[tokio::test]
async fn failed_logins_are_logged_for_admin_emails_only() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let base = base_url(build_app_state(pool.clone()).await.unwrap()).await;
    let (customer_id, customer_email) = create_account(&base, &pool, false).await;
    let (admin_id, admin_email) = create_account(&base, &pool, true).await;
    let started: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT NOW()")
        .fetch_one(&pool)
        .await
        .unwrap();

    // Non-admin: wrong password and a successful login both leave no trace.
    let resp = login(&base, &customer_email, "WrongPass123!").await;
    assert_eq!(resp.status(), 401);
    let resp = login(&base, &customer_email, PASSWORD).await;
    assert_eq!(resp.status(), 200);
    // Unknown e-mail: nothing to attribute, nothing written.
    let unknown = format!("audit-unknown-{}@example.com", Uuid::new_v4());
    let resp = login(&base, &unknown, "WrongPass123!").await;
    assert_eq!(resp.status(), 401);

    // Admin: the same wrong password writes exactly one row. Waiting for it
    // also gives the (background) non-admin inserts time to have appeared.
    let resp = login(&base, &admin_email, "WrongPass123!").await;
    assert_eq!(resp.status(), 401);
    assert_eq!(
        wait_for_rows(&pool, admin_id, "admin.sign_in_failed", 1).await,
        1
    );
    let rows = rows_for(&pool, admin_id).await;
    let failed = with_action(&rows, "admin.sign_in_failed");
    assert_eq!(failed[0].actor_customer_id, Some(admin_id));
    assert_eq!(
        failed[0].changes, None,
        "no password or other payload is stored"
    );

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        rows_for(&pool, customer_id).await.is_empty(),
        "customer logins must not reach the admin audit log"
    );
    // Nothing else was written for the customer's or the unknown e-mail's
    // failures: the only failed sign-in since the test began is the admin's.
    let others: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM admin_audit_log \
         WHERE action = 'admin.sign_in_failed' AND occurred_at >= $1 \
           AND actor_customer_id IS DISTINCT FROM $2",
    )
    .bind(started)
    .bind(admin_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(others, 0);
}
