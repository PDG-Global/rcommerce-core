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

//! Neither refund path may ask the gateway for more than is left to
//! refund. Before this fix, `POST /orders/{id}/refund` and
//! `POST /payments/{id}/refund` passed any amount straight through: a
//! $999,999 refund on a $100 paid order returned 200, was recorded as
//! refunded, flipped the order to refunded, and the audit row and refund
//! e-mail carried the wrong figure. A strict gateway might refuse the
//! over-refund, but the server must not depend on that.
//!
//! Pins (both paths, one shared remainder check):
//! - an amount over the refundable remainder is refused 4xx BEFORE any
//!   gateway call: no refunds row, no audit row, order/payment untouched
//! - an unbounded ("full") refund asks for exactly the remainder, which
//!   matters after a partial refund
//! - "nothing left" (refunded + pending rows cover the payment) is
//!   refused 4xx, again with no gateway call
//! - the exact remainder still refunds fine
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; in CI a missing database is a
//! failure, not a skip (rcommerce_core::skip_db_test).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use rcommerce_api::middleware::{auth_middleware, client_ip_middleware, optional_auth_middleware};
use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::config::RateLimitConfig;
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::order::service::OrderService;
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
use rcommerce_core::services::{
    AuthService, CartService, CheckoutConfig, CheckoutService, CouponService, CustomerService,
    ProductService,
};
use rcommerce_core::shipping::ShippingProviderFactory;
use rcommerce_core::{Config, FileUploadService};

const PASSWORD: &str = "RefundTestPass123!";

/// Legacy-trait gateway that records the exact amounts the order service
/// asks for.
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

async fn build_app_state(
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
    let mut payment_service = PaymentService::new("mock".to_string());
    payment_service.register_gateway(
        "mock".to_string(),
        Box::new(rcommerce_core::payment::gateways::MockPaymentGateway::new()),
    );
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
        std::path::PathBuf::from("./test_uploads_refund"),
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
        .merge(rcommerce_api::routes::order_router())
        .merge(rcommerce_api::routes::payment_router())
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
        .timeout(Duration::from_secs(15))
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

/// Register, promote to admin, log in; returns (customer_id, token).
async fn admin_account(base: &str, pool: &PgPool) -> (Uuid, String) {
    let email = format!("refund-admin-{}@example.com", Uuid::new_v4());
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email, "password": PASSWORD,
            "first_name": "Refund", "last_name": "Admin"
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
        "UPDATE customers SET email_verified = true, role = 'admin'::customer_role \
         WHERE email = $1 RETURNING id",
    )
    .bind(&email)
    .fetch_one(pool)
    .await
    .unwrap();
    let resp = client()
        .post(format!("{base}/auth/login"))
        .json(&json!({"email": email, "password": PASSWORD}))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let body: Value = resp.json().await.unwrap();
    (id, body["access_token"].as_str().unwrap().to_string())
}

async fn customer_account(base: &str, pool: &PgPool) -> Uuid {
    let email = format!("refund-customer-{}@example.com", Uuid::new_v4());
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email, "password": PASSWORD,
            "first_name": "Refund", "last_name": "Customer"
        }))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    sqlx::query_scalar("UPDATE customers SET email_verified = true WHERE email = $1 RETURNING id")
        .bind(&email)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A confirmed order paid 100 USD through the 'mock' gateway (one payment
/// row), with one line. Returns (order_id, payment_id).
async fn seed_paid_order(pool: &PgPool, customer: Uuid) -> (Uuid, Uuid) {
    let product = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO products (id, title, slug, price, inventory_quantity) \
         VALUES ($1, 'Refund Product', $2, 100, 0)",
    )
    .bind(product)
    .bind(format!("refund-{product}"))
    .execute(pool)
    .await
    .unwrap();
    let order = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) \
         VALUES ($1, $2, $3, 'refund@example.com', 'USD', 100, 100, 'confirmed', 'paid', 'pending')",
    )
    .bind(order)
    .bind(format!("RF-{order}"))
    .bind(customer)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO order_items (order_id, product_id, title, quantity, price, total) \
         VALUES ($1, $2, 'Refund Product', 1, 100, 100)",
    )
    .bind(order)
    .bind(product)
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

async fn refund_row_total(pool: &PgPool, payment: Uuid) -> Decimal {
    sqlx::query_scalar::<_, Option<Decimal>>(
        "SELECT SUM(amount) FROM refunds WHERE payment_id = $1 AND status IN ('refunded', 'pending')",
    )
    .bind(payment)
    .fetch_one(pool)
    .await
    .unwrap()
    .unwrap_or(Decimal::ZERO)
}

async fn audit_refund_rows(pool: &PgPool, order: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM admin_audit_log \
         WHERE action = 'order.refunded' AND entity_id = $1",
    )
    .bind(order)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Order path: an amount over the remainder is refused before the gateway.
#[tokio::test]
async fn order_refund_over_remainder_refused() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = RecordingGateway::default();
    let state = build_app_state(pool.clone(), Box::new(gateway.clone()))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (_admin_id, admin_token) = admin_account(&base, &pool).await;
    let customer = customer_account(&base, &pool).await;
    let (order, payment) = seed_paid_order(&pool, customer).await;

    let resp = client()
        .post(format!("{base}/orders/{order}/refund"))
        .bearer_auth(&admin_token)
        .json(&json!({"amount": "999999", "reason": "too much"}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_client_error(),
        "over-refund gave {}",
        resp.status()
    );
    assert!(
        gateway.refund_calls().is_empty(),
        "gateway must not be called"
    );
    assert_eq!(refund_row_total(&pool, payment).await, Decimal::ZERO);
    assert_eq!(audit_refund_rows(&pool, order).await, 0);
    let payment_status: String =
        sqlx::query_scalar("SELECT payment_status::text FROM orders WHERE id = $1")
            .bind(order)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(payment_status, "paid");
}

/// Order path: the exact remainder still refunds, and an unbounded refund
/// after a partial one asks for exactly what is left.
#[tokio::test]
async fn order_refund_exact_then_unbounded_asks_remainder() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = RecordingGateway::default();
    let state = build_app_state(pool.clone(), Box::new(gateway.clone()))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (_admin_id, admin_token) = admin_account(&base, &pool).await;
    let customer = customer_account(&base, &pool).await;
    let (order, payment) = seed_paid_order(&pool, customer).await;

    // Partial refund of 40 (exactly within the remainder).
    let resp = client()
        .post(format!("{base}/orders/{order}/refund"))
        .bearer_auth(&admin_token)
        .json(&json!({"amount": "40", "reason": "one item"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "partial: {}",
        resp.text().await.unwrap()
    );

    // Unbounded refund: must ask for the remaining 60, not "full".
    let resp = client()
        .post(format!("{base}/orders/{order}/refund"))
        .bearer_auth(&admin_token)
        .json(&json!({"reason": "the rest"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "rest: {}", resp.text().await.unwrap());

    assert_eq!(
        gateway.refund_calls(),
        vec![Some(Decimal::new(40, 0)), Some(Decimal::new(60, 0))],
        "partial then exact remainder"
    );
    assert_eq!(refund_row_total(&pool, payment).await, Decimal::new(100, 0));
}

/// Order path: nothing left (a pending refund row covers the rest) is
/// refused without a gateway call.
#[tokio::test]
async fn order_refund_nothing_left_refused() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = RecordingGateway::default();
    let state = build_app_state(pool.clone(), Box::new(gateway.clone()))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (_admin_id, admin_token) = admin_account(&base, &pool).await;
    let customer = customer_account(&base, &pool).await;
    let (order, payment) = seed_paid_order(&pool, customer).await;

    // A pending refund (e.g. the gateway accepted but has not settled)
    // already covers the full payment.
    sqlx::query(
        "INSERT INTO refunds (id, payment_id, order_id, amount, currency, reason, status, gateway_refund_id, created_at, updated_at) \
         VALUES ($1, $2, $3, 100, 'USD', 'in flight', 'pending', $4, NOW(), NOW())",
    )
    .bind(Uuid::new_v4())
    .bind(payment)
    .bind(order)
    .bind(format!("re_{}", Uuid::new_v4().simple()))
    .execute(&pool)
    .await
    .unwrap();

    for body in [json!({}), json!({"amount": "1"})] {
        let resp = client()
            .post(format!("{base}/orders/{order}/refund"))
            .bearer_auth(&admin_token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(
            resp.status().is_client_error(),
            "{body} gave {}",
            resp.status()
        );
    }
    assert!(gateway.refund_calls().is_empty());
    assert_eq!(audit_refund_rows(&pool, order).await, 0);
}

/// Payment path: an amount over the remainder is refused before the
/// gateway; an unbounded refund asks for exactly what is left.
#[tokio::test]
async fn payment_refund_over_remainder_refused_and_full_means_remainder() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = RecordingGateway::default();
    let state = build_app_state(pool.clone(), Box::new(gateway.clone()))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (_admin_id, admin_token) = admin_account(&base, &pool).await;
    let customer = customer_account(&base, &pool).await;
    let (_order, payment) = seed_paid_order(&pool, customer).await;

    // Over the remainder: refused.
    let resp = client()
        .post(format!("{base}/payments/{payment}/refund"))
        .bearer_auth(&admin_token)
        .json(&json!({"amount": "999999", "reason": "too much"}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_client_error(),
        "over-refund gave {}",
        resp.status()
    );
    assert_eq!(refund_row_total(&pool, payment).await, Decimal::ZERO);

    // A partial refund of 40 lands (through the route itself).
    let resp = client()
        .post(format!("{base}/payments/{payment}/refund"))
        .bearer_auth(&admin_token)
        .json(&json!({"amount": "40", "reason": "partial"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "partial: {}",
        resp.text().await.unwrap()
    );

    // Unbounded: refunds exactly the remaining 60 (visible in the recorded
    // refund row — the mock gateway echoes the asked amount).
    let resp = client()
        .post(format!("{base}/payments/{payment}/refund"))
        .bearer_auth(&admin_token)
        .json(&json!({"reason": "the rest"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "rest: {}", resp.text().await.unwrap());
    let last: Decimal = sqlx::query_scalar(
        "SELECT amount FROM refunds WHERE payment_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(payment)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(last, Decimal::new(60, 0));
    assert_eq!(refund_row_total(&pool, payment).await, Decimal::new(100, 0));

    // And now nothing is left.
    let resp = client()
        .post(format!("{base}/payments/{payment}/refund"))
        .bearer_auth(&admin_token)
        .json(&json!({"amount": "1"}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_client_error(),
        "nothing-left gave {}",
        resp.status()
    );
}

/// Zero and negative amounts are refused on the order route (the payments
/// route already had this check; a non-positive amount used to pass the
/// remainder comparison and go to the gateway).
#[tokio::test]
async fn order_refund_non_positive_refused() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = RecordingGateway::default();
    let state = build_app_state(pool.clone(), Box::new(gateway.clone()))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (_admin_id, admin_token) = admin_account(&base, &pool).await;
    let customer = customer_account(&base, &pool).await;
    let (order, payment) = seed_paid_order(&pool, customer).await;

    for body in [json!({"amount": "0"}), json!({"amount": "-50"})] {
        let resp = client()
            .post(format!("{base}/orders/{order}/refund"))
            .bearer_auth(&admin_token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(
            resp.status().is_client_error(),
            "{body} gave {}",
            resp.status()
        );
    }
    assert!(gateway.refund_calls().is_empty());
    assert_eq!(refund_row_total(&pool, payment).await, Decimal::ZERO);
}

/// A gateway that sleeps inside the refund call, so two concurrent
/// refunds genuinely overlap in the check → gateway window.
#[derive(Clone, Default)]
struct SlowGateway {
    inner: RecordingGateway,
    delay: std::time::Duration,
}

#[async_trait::async_trait]
impl PaymentGateway for SlowGateway {
    fn id(&self) -> &'static str {
        "mock"
    }

    fn name(&self) -> &'static str {
        "Slow Gateway"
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
        tokio::time::sleep(self.delay).await;
        self.inner.refund_payment(payment_id, amount, reason).await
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

/// Two concurrent unbounded order refunds: exactly one reaches the
/// gateway, exactly 100 is refunded — never 200.
#[tokio::test]
async fn concurrent_order_refunds_refund_once() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = SlowGateway {
        inner: RecordingGateway::default(),
        delay: std::time::Duration::from_millis(400),
    };
    let recording = gateway.inner.clone();
    let state = build_app_state(pool.clone(), Box::new(gateway))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (_admin_id, admin_token) = admin_account(&base, &pool).await;
    let customer = customer_account(&base, &pool).await;
    let (order, payment) = seed_paid_order(&pool, customer).await;

    let url = format!("{base}/orders/{order}/refund");
    let (r1, r2) = tokio::join!(
        client()
            .post(&url)
            .bearer_auth(&admin_token)
            .json(&json!({"reason": "first"}))
            .send(),
        client()
            .post(&url)
            .bearer_auth(&admin_token)
            .json(&json!({"reason": "second"}))
            .send(),
    );
    let (s1, s2) = (r1.unwrap().status(), r2.unwrap().status());
    let calls = recording.refund_calls();
    assert_eq!(
        calls.len(),
        1,
        "exactly one gateway call, statuses {s1} {s2}"
    );
    assert_eq!(calls[0], Some(Decimal::new(100, 0)));
    assert_eq!(
        refund_row_total(&pool, payment).await,
        Decimal::new(100, 0),
        "never more than the payment"
    );
}

/// Two concurrent unbounded payment refunds: one succeeds, the other is
/// refused, and the recorded refunds total the payment, not twice it.
#[tokio::test]
async fn concurrent_payment_refunds_refund_once() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = RecordingGateway::default();
    let state = build_app_state(pool.clone(), Box::new(gateway))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (_admin_id, admin_token) = admin_account(&base, &pool).await;
    let customer = customer_account(&base, &pool).await;
    let (_order, payment) = seed_paid_order(&pool, customer).await;

    let url = format!("{base}/payments/{payment}/refund");
    let (r1, r2) = tokio::join!(
        client()
            .post(&url)
            .bearer_auth(&admin_token)
            .json(&json!({"reason": "first"}))
            .send(),
        client()
            .post(&url)
            .bearer_auth(&admin_token)
            .json(&json!({"reason": "second"}))
            .send(),
    );
    let (s1, s2) = (r1.unwrap().status(), r2.unwrap().status());
    let successes = [s1, s2].iter().filter(|s| s.is_success()).count();
    assert_eq!(successes, 1, "one success one refusal, got {s1} {s2}");
    assert_eq!(
        refund_row_total(&pool, payment).await,
        Decimal::new(100, 0),
        "never more than the payment"
    );
}

/// A cancel and a full refund fired at the same paid order: exactly one
/// reaches the gateway and the recorded refunds total the payment, never
/// twice it. The cancel's paid branch reads the remainder under the same
/// FOR UPDATE lock the refund route holds.
#[tokio::test]
async fn concurrent_cancel_and_refund_refund_once() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = SlowGateway {
        inner: RecordingGateway::default(),
        delay: std::time::Duration::from_millis(400),
    };
    let recording = gateway.inner.clone();
    let state = build_app_state(pool.clone(), Box::new(gateway))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (_admin_id, admin_token) = admin_account(&base, &pool).await;
    let customer = customer_account(&base, &pool).await;
    let (order, payment) = seed_paid_order(&pool, customer).await;

    let (r1, r2) = tokio::join!(
        client()
            .post(format!("{base}/orders/{order}/refund"))
            .bearer_auth(&admin_token)
            .json(&json!({"reason": "refund"}))
            .send(),
        client()
            .post(format!("{base}/orders/{order}/cancel"))
            .bearer_auth(&admin_token)
            .json(&json!({"reason": "cancel"}))
            .send(),
    );
    let (s1, s2) = (r1.unwrap().status(), r2.unwrap().status());
    let calls = recording.refund_calls();
    assert_eq!(
        calls.len(),
        1,
        "exactly one gateway call, statuses {s1} {s2}"
    );
    assert_eq!(calls[0], Some(Decimal::new(100, 0)));
    assert_eq!(
        refund_row_total(&pool, payment).await,
        Decimal::new(100, 0),
        "never more than the payment"
    );
}

/// Gateway whose refunds come back pending (not yet settled).
struct PendingGateway {
    inner: RecordingGateway,
}

#[async_trait::async_trait]
impl PaymentGateway for PendingGateway {
    fn id(&self) -> &'static str {
        self.inner.id()
    }
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    async fn create_payment(
        &self,
        request: CreatePaymentRequest,
    ) -> rcommerce_core::Result<PaymentSession> {
        self.inner.create_payment(request).await
    }
    async fn confirm_payment(&self, _payment_id: &str) -> rcommerce_core::Result<Payment> {
        Err(rcommerce_core::Error::payment_error(
            "unexpected confirm call",
        ))
    }
    async fn capture_payment(
        &self,
        payment_id: &str,
        amount: Option<Decimal>,
    ) -> rcommerce_core::Result<Payment> {
        self.inner.capture_payment(payment_id, amount).await
    }
    async fn refund_payment(
        &self,
        payment_id: &str,
        amount: Option<Decimal>,
        reason: &str,
    ) -> rcommerce_core::Result<Refund> {
        self.inner.refunds.lock().unwrap().push(amount);
        Ok(Refund {
            id: format!("re_{}", Uuid::new_v4()),
            payment_id: payment_id.to_string(),
            amount: amount.unwrap_or(Decimal::new(100, 0)),
            currency: "USD".to_string(),
            status: RefundStatus::Pending,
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
        Err(rcommerce_core::Error::payment_error("unexpected webhook"))
    }
}

async fn order_statuses(pool: &PgPool, order: Uuid) -> (String, String) {
    sqlx::query_as::<_, (String, String)>(
        "SELECT status::text, payment_status::text FROM orders WHERE id = $1",
    )
    .bind(order)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A paid cancel whose refund settles fully: the order ends cancelled AND
/// refunded (the display bug this fixes), and nothing else moves.
#[tokio::test]
async fn full_paid_cancel_marks_order_refunded() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = RecordingGateway::default();
    let state = build_app_state(pool.clone(), Box::new(gateway))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (_admin_id, admin_token) = admin_account(&base, &pool).await;
    let customer = customer_account(&base, &pool).await;
    let (order, _payment) = seed_paid_order(&pool, customer).await;

    let r = client()
        .post(format!("{base}/orders/{order}/cancel"))
        .bearer_auth(&admin_token)
        .json(&json!({"reason": "changed mind"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());

    assert_eq!(
        order_statuses(&pool, order).await,
        ("cancelled".to_string(), "refunded".to_string())
    );
    // The cancel's label catch-up must not run the restock walk: no stock
    // movements, level untouched.
    let movements: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM stock_movements WHERE reference = $1")
            .bind(order.to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(movements, 0, "no restock walk on a cancel");
}

/// A refund pending at cancel that settles later: the webhook's reconcile
/// flips the payment to refunded, and the cancelled order's label catches up.
#[tokio::test]
async fn pending_refund_settling_after_cancel_catches_up_label() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = PendingGateway {
        inner: RecordingGateway::default(),
    };
    let state = build_app_state(pool.clone(), Box::new(gateway))
        .await
        .unwrap();
    let order_service = state.order_service.clone();
    let base = base_url(state).await;
    let (_admin_id, admin_token) = admin_account(&base, &pool).await;
    let customer = customer_account(&base, &pool).await;
    let (order, payment) = seed_paid_order(&pool, customer).await;

    let r = client()
        .post(format!("{base}/orders/{order}/cancel"))
        .bearer_auth(&admin_token)
        .json(&json!({"reason": "pending refund"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    assert_eq!(
        order_statuses(&pool, order).await,
        ("cancelled".to_string(), "paid".to_string()),
        "pending at cancel keeps paid"
    );

    // The gateway settles: the refund row flips to refunded (what the
    // webhook's reconcile does), then reconcile runs.
    sqlx::query("UPDATE refunds SET status = 'refunded', settled_at = NOW() WHERE payment_id = $1")
        .bind(payment)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE payments SET status = 'refunded', updated_at = NOW() WHERE id = $1")
        .bind(payment)
        .execute(&pool)
        .await
        .unwrap();
    order_service.reconcile_order_refund(order).await.unwrap();

    assert_eq!(
        order_statuses(&pool, order).await,
        ("cancelled".to_string(), "refunded".to_string()),
        "label catches up on late settle, status stays cancelled"
    );
}

/// Partial refund, then a cancel refunding the rest: full by completion,
/// so the order ends refunded too.
#[tokio::test]
async fn partial_refund_then_cancel_ends_refunded() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = RecordingGateway::default();
    let state = build_app_state(pool.clone(), Box::new(gateway))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (_admin_id, admin_token) = admin_account(&base, &pool).await;
    let customer = customer_account(&base, &pool).await;
    let (order, _payment) = seed_paid_order(&pool, customer).await;

    let r = client()
        .post(format!("{base}/orders/{order}/refund"))
        .bearer_auth(&admin_token)
        .json(&json!({"amount": "40.00", "reason": "partial"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let r = client()
        .post(format!("{base}/orders/{order}/cancel"))
        .bearer_auth(&admin_token)
        .json(&json!({"reason": "cancel after partial"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());

    assert_eq!(
        order_statuses(&pool, order).await,
        ("cancelled".to_string(), "refunded".to_string())
    );
}

/// A cancel whose refund the gateway only accepted as pending: settled is
/// still below the payment, so the order keeps 'paid' until it settles.
#[tokio::test]
async fn cancel_with_pending_refund_keeps_paid_label() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let gateway = PendingGateway {
        inner: RecordingGateway::default(),
    };
    let state = build_app_state(pool.clone(), Box::new(gateway))
        .await
        .unwrap();
    let base = base_url(state).await;
    let (_admin_id, admin_token) = admin_account(&base, &pool).await;
    let customer = customer_account(&base, &pool).await;
    let (order, _payment) = seed_paid_order(&pool, customer).await;

    let r = client()
        .post(format!("{base}/orders/{order}/cancel"))
        .bearer_auth(&admin_token)
        .json(&json!({"reason": "pending refund"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());

    assert_eq!(
        order_statuses(&pool, order).await,
        ("cancelled".to_string(), "paid".to_string())
    );
}
