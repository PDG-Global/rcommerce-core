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

//! A stored-card consent must only ever be charged to the customer it was
//! created for. Before this fix the consent id the client sent went
//! straight to the gateway: any signed-in customer could name another
//! customer's stored card and bill it. Now the consent is recorded
//! (hashed, never in the raw) at creation, and checkout refuses a consent
//! that is not the caller's own before anything reaches the gateway.
//!
//! Pins:
//! - creating a consent records its owner, hashed, as a consent method
//! - checkout with another customer's consent is refused 403
//! - checkout with a consent nobody owns (unknown id) is refused 403
//! - checkout as a guest with any consent is refused 403
//! - checkout with your own consent is not refused at the gate
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; skips gracefully without it.

use std::sync::{Arc, Mutex};

use axum::Router;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use rcommerce_api::middleware::{auth_middleware, client_ip_middleware, optional_auth_middleware};
use rcommerce_api::routes::checkout::{
    complete_checkout, CompleteCheckoutApiRequest, PaymentMethodRequest, ShippingRateResponse,
};
use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::models::Address;
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::order::service::OrderService;
use rcommerce_core::payment::{
    CardDetails, ConsentCreation, CreatePaymentRequest, Payment, PaymentGateway, PaymentSession,
    Refund, WebhookEvent,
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

fn test_database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres@localhost:5432/rcommerce_scratch".to_string())
}

async fn test_pool() -> Option<PgPool> {
    let url = test_database_url();
    let pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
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

/// Legacy-trait gateway that hands out a fixed consent id and records what
/// it was asked to tokenize. Nothing else is supported.
#[derive(Clone, Default)]
struct ConsentGateway {
    consents: Arc<Mutex<Vec<(String, String)>>>,
}

impl ConsentGateway {
    fn created(&self) -> Vec<(String, String)> {
        self.consents.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl PaymentGateway for ConsentGateway {
    fn id(&self) -> &'static str {
        "consent-gw"
    }

    fn name(&self) -> &'static str {
        "Consent Gateway"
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
        _payment_id: &str,
        _amount: Option<Decimal>,
        _reason: &str,
    ) -> rcommerce_core::Result<Refund> {
        Err(rcommerce_core::Error::payment_error("unexpected refund"))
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

    async fn create_customer(&self, _email: &str, _name: &str) -> rcommerce_core::Result<String> {
        Ok(format!("gwc_{}", Uuid::new_v4().simple()))
    }

    async fn create_payment_consent(
        &self,
        gateway_customer_id: &str,
        _card: CardDetails,
        _merchant_trigger_reason: &str,
    ) -> rcommerce_core::Result<ConsentCreation> {
        let consent_id = format!("consent_{}", Uuid::new_v4().simple());
        self.consents
            .lock()
            .unwrap()
            .push((gateway_customer_id.to_string(), consent_id.clone()));
        Ok(ConsentCreation {
            consent_id,
            client_secret: "secret_for_the_client_only".to_string(),
        })
    }
}

async fn test_app_state(pool: PgPool) -> (AppState, Arc<ConsentGateway>) {
    let gateway: Arc<ConsentGateway> = Arc::new(ConsentGateway::default());
    let db = Database::new(pool.clone());
    let product_service = ProductService::new(ProductRepository::new(db.clone()));
    let customer_service = CustomerService::new(CustomerRepository::new(db.clone()));
    let mut core_config = Config::default();
    core_config.security.jwt.secret = "test-secret-do-not-use-in-production-32-bytes".to_string();
    let auth_service = AuthService::new(core_config);
    let cart_repo: Arc<dyn rcommerce_core::repository::CartRepository> =
        Arc::new(PgCartRepository::new(pool.clone()));
    let coupon_repo: Arc<dyn rcommerce_core::repository::CouponRepository> =
        Arc::new(PgCouponRepository::new(pool.clone()));
    let coupon_service = CouponService::new(coupon_repo.clone(), cart_repo.clone());
    let cart_service = Arc::new(
        CartService::new(cart_repo, coupon_repo, Arc::new(coupon_service.clone()))
            .with_bundle_service(Arc::new(rcommerce_core::BundleService::new(db.clone())))
            .with_database(db.clone()),
    );
    let inventory_service = Arc::new(InventoryService::new(
        db.clone(),
        InventoryConfig::default(),
    ));
    let order_service = Arc::new(OrderService::new(
        db.clone(),
        Box::new(gateway.as_ref().clone()),
        inventory_service.as_ref().clone(),
        OrderEventDispatcher::new(),
    ));
    let tax_service = Arc::new(rcommerce_core::tax::DefaultTaxService::new(pool.clone()));
    let shipping_factory = Arc::new(ShippingProviderFactory::new());
    let checkout_service = Arc::new(CheckoutService::new(
        cart_service.clone(),
        tax_service.clone(),
        order_service.clone(),
        Arc::new(gateway.as_ref().clone()),
        shipping_factory.clone(),
        CheckoutConfig::default(),
    ));
    let payment_service =
        rcommerce_core::payment::agnostic::PaymentService::new("consent-gw".to_string());

    let state = AppState::new(AppStateParams::new(
        product_service,
        customer_service,
        auth_service,
        db,
        None,
        PostgresApiKeyRepository::new(pool.clone()),
        PostgresSubscriptionRepository::new(pool.clone()),
        coupon_service,
        payment_service,
        FileUploadService::new_local(
            std::path::PathBuf::from("./test_uploads_consent"),
            "http://localhost:8080/uploads".to_string(),
        )
        .unwrap(),
        cart_service,
        order_service,
        tax_service,
        shipping_factory,
        checkout_service,
        Some(gateway.clone()),
        inventory_service,
        None,
        None,
        None,
        Default::default(),
        Default::default(),
        "USD".to_string(),
        None,
    ))
    .await;
    (state, gateway)
}

fn app(state: AppState) -> Router {
    let routes = Router::new()
        .merge(rcommerce_api::routes::auth_public_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            optional_auth_middleware,
        ));
    let protected = Router::new()
        .merge(rcommerce_api::routes::subscription_router())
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
        .timeout(std::time::Duration::from_secs(15))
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

/// Register, verify and log in; returns (customer_id, token).
async fn customer_account(base: &str, pool: &PgPool, tag: &str) -> (Uuid, String) {
    let email = format!("consent-{tag}-{}@example.com", Uuid::new_v4());
    let resp = client()
        .post(format!("{base}/auth/register"))
        .json(&json!({
            "email": email, "password": "ConsentTestPass123!",
            "first_name": "Consent", "last_name": "Buyer"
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
        "UPDATE customers SET email_verified = true WHERE email = $1 RETURNING id",
    )
    .bind(&email)
    .fetch_one(pool)
    .await
    .unwrap();
    let resp = client()
        .post(format!("{base}/auth/login"))
        .json(&json!({"email": email, "password": "ConsentTestPass123!"}))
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

/// A cart row owned by the customer (or by nobody, for the guest case).
async fn seed_cart(pool: &PgPool, customer_id: Option<Uuid>) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO carts (id, customer_id, session_token) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(customer_id)
        .bind(format!("sess-{id}"))
        .execute(pool)
        .await
        .unwrap();
    id
}

fn shipping_address() -> Address {
    Address {
        id: Uuid::new_v4(),
        customer_id: Uuid::new_v4(),
        first_name: "Consent".to_string(),
        last_name: "Buyer".to_string(),
        company: None,
        phone: Some("+852 9123 4567".to_string()),
        address1: "1 Test Street".to_string(),
        address2: None,
        city: "Hong Kong".to_string(),
        state: Some("HK".to_string()),
        country: "HK".to_string(),
        zip: "000000".to_string(),
        is_default_shipping: false,
        is_default_billing: false,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

fn checkout_request(
    cart_id: Uuid,
    email: &str,
    consent: Option<&str>,
) -> CompleteCheckoutApiRequest {
    CompleteCheckoutApiRequest {
        cart_id,
        shipping_address: shipping_address(),
        billing_address: None,
        payment_method: PaymentMethodRequest::CashOnDelivery,
        customer_email: email.to_string(),
        vat_id: None,
        notes: None,
        selected_shipping_rate: ShippingRateResponse {
            provider_id: "manual".to_string(),
            carrier: "manual".to_string(),
            service_code: "std".to_string(),
            service_name: "Standard".to_string(),
            rate: Decimal::new(10, 0),
            currency: "USD".to_string(),
            delivery_days: Some(3),
            total_cost: Decimal::new(10, 0),
        },
        test: None,
        subscription: None,
        payment_consent_id: consent.map(str::to_string),
    }
}

/// The consent is recorded against its owner at creation — hashed, so a
/// leaked table never yields a chargeable id.
#[tokio::test]
async fn creating_a_consent_records_its_owner_hashed() -> anyhow::Result<()> {
    let Some(pool) = test_pool().await else {
        return Ok(());
    };
    let (state, gateway) = test_app_state(pool.clone()).await;
    let base = base_url(state).await;
    let (customer, token) = customer_account(&base, &pool, "record").await;

    let resp = client()
        .post(format!("{base}/subscriptions/consents"))
        .bearer_auth(&token)
        .json(&json!({
            "card": {
                "number": "4242424242424242",
                "exp_month": 12, "exp_year": 2030,
                "cvc": "123", "name": "Consent Buyer"
            },
            "merchant_trigger_reason": "scheduled"
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "create consent: {}",
        resp.text().await.unwrap()
    );
    let body: Value = resp.json().await.unwrap();
    let consent_id = body["consent"]["consent_id"].as_str().unwrap().to_string();

    let row: (Uuid, String, String) = sqlx::query_as(
        "SELECT customer_id, token_hash, method_type FROM saved_payment_methods \
         WHERE token_hash = $1",
    )
    .bind(rcommerce_core::payment::payment_token_hash(&consent_id))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.0, customer, "recorded against the caller");
    assert_eq!(row.2, "consent");
    assert_ne!(row.1, consent_id, "the raw consent id is never stored");
    assert!(
        gateway
            .created()
            .iter()
            .any(|(_, id)| *id == consent_id),
        "the gateway was asked to create exactly this consent"
    );
    Ok(())
}

/// Another customer's stored card must never be billable by naming its
/// consent id.
#[tokio::test]
async fn checkout_refuses_another_customers_consent() -> anyhow::Result<()> {
    let Some(pool) = test_pool().await else {
        return Ok(());
    };
    let (state, _gateway) = test_app_state(pool.clone()).await;

    let owner = Uuid::new_v4();
    let stranger = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency, email_verified) \
         VALUES ($1, $2, 'Owner', 'Buyer', 'USD', true)",
    )
    .bind(owner)
    .bind(format!("owner-{}@example.com", Uuid::new_v4()))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency, email_verified) \
         VALUES ($1, $2, 'Stranger', 'Buyer', 'USD', true)",
    )
    .bind(stranger)
    .bind(format!("stranger-{}@example.com", Uuid::new_v4()))
    .execute(&pool)
    .await
    .unwrap();

    // The owner's stored card, recorded the way create_consent records it.
    let owner_consent = format!("consent_owner_{}", Uuid::new_v4());
    sqlx::query(
        "INSERT INTO saved_payment_methods (customer_id, gateway, token_hash, method_type) \
         VALUES ($1, 'consent-gw', $2, 'consent')",
    )
    .bind(owner)
    .bind(rcommerce_core::payment::payment_token_hash(&owner_consent))
    .execute(&pool)
    .await
    .unwrap();

    let cart = seed_cart(&pool, Some(stranger)).await;
    let request = checkout_request(cart, "stranger@example.com", Some(&owner_consent));
    let auth = rcommerce_api::middleware::JwtAuth {
        customer_id: stranger,
        email: "stranger@example.com".to_string(),
        permissions: vec!["read".to_string()],
    };
    let result = complete_checkout(
        axum::extract::State(state.clone()),
        axum::Extension(Some(auth)),
        axum::Json(request),
    )
    .await;

    let (status, body) = result.expect_err("foreign consent must be refused");
    assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
    assert!(
        body.0
            .to_string()
            .contains("does not belong to this customer"),
        "unexpected refusal: {body:?}"
    );
    // The refusal happens before any order exists.
    let orders: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders WHERE customer_id = $1")
        .bind(stranger)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(orders, 0);
    Ok(())
}

/// A consent id nobody owns must be refused just as hard: it must never
/// reach the gateway.
#[tokio::test]
async fn checkout_refuses_an_unowned_consent() -> anyhow::Result<()> {
    let Some(pool) = test_pool().await else {
        return Ok(());
    };
    let (state, _gateway) = test_app_state(pool.clone()).await;

    let customer = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency, email_verified) \
         VALUES ($1, $2, 'No', 'Owner', 'USD', true)",
    )
    .bind(customer)
    .bind(format!("unowned-{}@example.com", Uuid::new_v4()))
    .execute(&pool)
    .await
    .unwrap();

    let cart = seed_cart(&pool, Some(customer)).await;
    let request = checkout_request(cart, "unowned@example.com", Some("consent_never_recorded"));
    let auth = rcommerce_api::middleware::JwtAuth {
        customer_id: customer,
        email: "unowned@example.com".to_string(),
        permissions: vec!["read".to_string()],
    };
    let result = complete_checkout(
        axum::extract::State(state.clone()),
        axum::Extension(Some(auth)),
        axum::Json(request),
    )
    .await;

    let (status, body) = result.expect_err("unowned consent must be refused");
    assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
    assert!(
        body.0
            .to_string()
            .contains("does not belong to this customer"),
        "unexpected refusal: {body:?}"
    );
    Ok(())
}

/// A guest has no identity to match a consent against: refused.
#[tokio::test]
async fn checkout_as_guest_refuses_any_consent() -> anyhow::Result<()> {
    let Some(pool) = test_pool().await else {
        return Ok(());
    };
    let (state, _gateway) = test_app_state(pool.clone()).await;

    let owner = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency, email_verified) \
         VALUES ($1, $2, 'Guest', 'Owner', 'USD', true)",
    )
    .bind(owner)
    .bind(format!("guestowner-{}@example.com", Uuid::new_v4()))
    .execute(&pool)
    .await
    .unwrap();
    let guest_consent = format!("consent_guest_{}", Uuid::new_v4());
    sqlx::query(
        "INSERT INTO saved_payment_methods (customer_id, gateway, token_hash, method_type) \
         VALUES ($1, 'consent-gw', $2, 'consent')",
    )
    .bind(owner)
    .bind(rcommerce_core::payment::payment_token_hash(&guest_consent))
    .execute(&pool)
    .await
    .unwrap();

    let cart = seed_cart(&pool, None).await;
    let request = checkout_request(cart, "guest@gmail.com", Some(&guest_consent));
    let result = complete_checkout(
        axum::extract::State(state.clone()),
        axum::Extension(None),
        axum::Json(request),
    )
    .await;

    let (status, body) = result.expect_err("guest consent must be refused");
    assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
    assert!(
        body.0
            .to_string()
            .contains("does not belong to this customer"),
        "unexpected refusal: {body:?}"
    );
    Ok(())
}

/// The gate must not start refusing the owner too: your own consent passes
/// it (the checkout that follows may fail for other reasons — an empty
/// cart has no items — but never with the ownership refusal).
#[tokio::test]
async fn checkout_with_your_own_consent_is_not_refused() -> anyhow::Result<()> {
    let Some(pool) = test_pool().await else {
        return Ok(());
    };
    let (state, _gateway) = test_app_state(pool.clone()).await;

    let owner = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency, email_verified) \
         VALUES ($1, $2, 'Own', 'Consent', 'USD', true)",
    )
    .bind(owner)
    .bind(format!("own-{}@example.com", Uuid::new_v4()))
    .execute(&pool)
    .await
    .unwrap();
    let self_consent = format!("consent_self_{}", Uuid::new_v4());
    sqlx::query(
        "INSERT INTO saved_payment_methods (customer_id, gateway, token_hash, method_type) \
         VALUES ($1, 'consent-gw', $2, 'consent')",
    )
    .bind(owner)
    .bind(rcommerce_core::payment::payment_token_hash(&self_consent))
    .execute(&pool)
    .await
    .unwrap();

    let cart = seed_cart(&pool, Some(owner)).await;
    let request = checkout_request(cart, "own@example.com", Some(&self_consent));
    let auth = rcommerce_api::middleware::JwtAuth {
        customer_id: owner,
        email: "own@example.com".to_string(),
        permissions: vec!["read".to_string()],
    };
    let result = complete_checkout(
        axum::extract::State(state.clone()),
        axum::Extension(Some(auth)),
        axum::Json(request),
    )
    .await;

    match result {
        Ok(_) => {} // checkout ran to completion: the gate passed
        Err((status, body)) => {
            assert!(
                !body
                    .0
                    .to_string()
                    .contains("does not belong to this customer"),
                "owner's own consent was refused at the gate: {status} {body:?}"
            );
        }
    }
    Ok(())
}
