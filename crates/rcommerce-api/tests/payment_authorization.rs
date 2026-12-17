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

//! Payment route authorization and reconciliation tests.
//!
//! Payments are created by the checkout flow; these tests seed payment rows
//! directly and exercise the remaining payment routes (status, admin refund,
//! provider webhooks) against PostgreSQL (`TEST_DATABASE_URL`).

use std::sync::{Arc, Mutex};

use anyhow::ensure;
use async_trait::async_trait;
use axum::{extract::State, Extension, Json};
use rcommerce_api::middleware::JwtAuth;
use rcommerce_api::routes::payment::{
    get_payment_status, handle_webhook, refund_payment, RefundRequest,
};
use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::payment::agnostic::*;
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
use rcommerce_core::{Config, Error, FileUploadService, Result, StripeGateway};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Default)]
struct SecondaryCalls {
    statuses: Vec<String>,
    refunds: Vec<(String, Option<Decimal>)>,
}

/// In-memory gateway double: records status and refund calls and reports a
/// configurable payment status.
#[derive(Clone)]
struct SecondaryGateway {
    calls: Arc<Mutex<SecondaryCalls>>,
    status: Arc<Mutex<PaymentStatus>>,
}

impl Default for SecondaryGateway {
    fn default() -> Self {
        Self {
            calls: Arc::new(Mutex::new(SecondaryCalls::default())),
            status: Arc::new(Mutex::new(PaymentStatus::Pending)),
        }
    }
}

impl SecondaryGateway {
    fn calls(&self) -> std::sync::MutexGuard<'_, SecondaryCalls> {
        self.calls.lock().unwrap()
    }
}

fn card_info() -> PaymentMethodInfo {
    PaymentMethodInfo {
        method_type: PaymentMethodType::Card,
        last_four: Some("4242".to_string()),
        card_brand: Some("visa".to_string()),
        exp_month: Some("12".to_string()),
        exp_year: Some("2030".to_string()),
        cardholder_name: Some("Test Buyer".to_string()),
        token: None,
    }
}

#[async_trait]
impl AgnosticPaymentGateway for SecondaryGateway {
    async fn get_config(&self) -> Result<GatewayConfig> {
        Ok(GatewayConfig {
            gateway_id: "secondary".to_string(),
            gateway_name: "Secondary".to_string(),
            payment_methods: vec![],
            supports_3ds: true,
            supports_webhooks: false,
            supports_refunds: true,
            supports_partial_refunds: true,
            supported_currencies: vec!["USD".to_string()],
            default_currency: "USD".to_string(),
        })
    }

    async fn initiate_payment(
        &self,
        _request: InitiatePaymentRequest,
    ) -> Result<InitiatePaymentResponse> {
        Err(Error::payment_error("Not used by these tests"))
    }

    async fn complete_payment_action(
        &self,
        request: CompletePaymentActionRequest,
    ) -> Result<CompletePaymentActionResponse> {
        Ok(CompletePaymentActionResponse::Success {
            payment_id: request.payment_id,
            transaction_id: "secondary_transaction_1".to_string(),
            payment_status: PaymentStatus::Succeeded,
            payment_method: card_info(),
            receipt_url: None,
        })
    }

    async fn get_payment_status(&self, payment_id: &str) -> Result<PaymentStatus> {
        self.calls().statuses.push(payment_id.to_string());
        Ok(self.status.lock().unwrap().clone())
    }

    async fn refund_payment(
        &self,
        payment_id: &str,
        amount: Option<Decimal>,
        reason: &str,
    ) -> Result<RefundResponse> {
        self.calls().refunds.push((payment_id.to_string(), amount));
        Ok(RefundResponse {
            refund_id: "secondary_refund_1".to_string(),
            payment_id: payment_id.to_string(),
            amount: amount.unwrap_or(dec!(40.00)),
            currency: "USD".to_string(),
            status: RefundStatus::Succeeded,
            reason: reason.to_string(),
            created_at: chrono::Utc::now(),
        })
    }

    async fn handle_webhook(
        &self,
        payload: &[u8],
        _headers: &[(String, String)],
    ) -> Result<WebhookEvent> {
        serde_json::from_slice(payload).map_err(Into::into)
    }

    async fn tokenize_payment_method(
        &self,
        _payment_method_data: PaymentMethodData,
    ) -> Result<PaymentMethodToken> {
        Err(Error::payment_error("Not supported"))
    }

    async fn get_saved_payment_methods(
        &self,
        _customer_id: &str,
    ) -> Result<Vec<PaymentMethodInfo>> {
        Ok(vec![])
    }

    async fn delete_payment_method(&self, _token: &str) -> Result<()> {
        Ok(())
    }
}

async fn test_app_state(pool: PgPool, payment_service: PaymentService) -> AppState {
    let db = Database::new(pool.clone());
    let product_service = ProductService::new(ProductRepository::new(db.clone()));
    let customer_service = CustomerService::new(CustomerRepository::new(db.clone()));
    let auth_service = AuthService::new(Config::default());
    let cart_repo: Arc<dyn rcommerce_core::repository::CartRepository> =
        Arc::new(PgCartRepository::new(pool.clone()));
    let coupon_repo: Arc<dyn rcommerce_core::repository::CouponRepository> =
        Arc::new(PgCouponRepository::new(pool.clone()));
    let coupon_service_arc = Arc::new(CouponService::new(coupon_repo.clone(), cart_repo.clone()));
    let cart_service = Arc::new(
        CartService::new(
            cart_repo.clone(),
            coupon_repo.clone(),
            coupon_service_arc.clone(),
        )
        .with_bundle_service(Arc::new(rcommerce_core::BundleService::new(db.clone())))
        .with_database(db.clone()),
    );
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
    let shipping_factory = Arc::new(ShippingProviderFactory::new());
    let payment_gateway: Arc<dyn rcommerce_core::PaymentGateway> = Arc::new(StripeGateway::new(
        "sk_test_dummy".to_string(),
        "whsec_dummy".to_string(),
    ));
    let checkout_service = Arc::new(CheckoutService::new(
        cart_service.clone(),
        tax_service.clone(),
        order_service.clone(),
        payment_gateway,
        shipping_factory.clone(),
        CheckoutConfig::default(),
    ));

    AppState::new(AppStateParams::new(
        product_service,
        customer_service,
        auth_service,
        db,
        None,
        PostgresApiKeyRepository::new(pool.clone()),
        PostgresSubscriptionRepository::new(pool),
        CouponService::new(coupon_repo, cart_repo),
        payment_service,
        FileUploadService::new_local(
            std::path::PathBuf::from("./test_uploads"),
            "http://localhost:8080/uploads".to_string(),
        )
        .unwrap(),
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
    ))
    .await
}

async fn test_pool() -> anyhow::Result<PgPool> {
    let database_url = std::env::var("TEST_DATABASE_URL")?;
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&database_url)
        .await?;
    rcommerce_core::Migrator::new(pool.clone())
        .migrate()
        .await?;
    Ok(pool)
}

async fn create_customer(pool: &PgPool, email: &str) -> anyhow::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency) \
         VALUES ($1, $2, 'Test', 'Buyer', 'USD')",
    )
    .bind(id)
    .bind(email)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn create_order(
    pool: &PgPool,
    customer_id: Option<Uuid>,
    customer_email: &str,
) -> anyhow::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, \
         subtotal, tax_total, shipping_total, discount_total, total, status, payment_status, \
         fulfillment_status) VALUES ($1, $2, $3, $4, 'USD', 40, 0, 0, 0, 40, \
         'pending', 'pending', 'pending')",
    )
    .bind(id)
    .bind(format!("TEST-{id}"))
    .bind(customer_id)
    .bind(customer_email)
    .execute(pool)
    .await?;
    Ok(id)
}

/// Seed a payment row the way checkout persists one, without going through a
/// gateway.
async fn seed_payment(
    pool: &PgPool,
    order_id: Uuid,
    gateway_id: &str,
    gateway_payment_id: &str,
    status: &str,
) -> anyhow::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO payments (id, order_id, amount, currency, status, gateway, \
         gateway_payment_id, payment_method, card_last_four, card_brand, processed_at, test) \
         VALUES ($1, $2, 40, 'USD', $3::payment_status, $4, $5, 'credit_card', '4242', 'visa', \
         CASE WHEN $3 = 'paid' THEN NOW() ELSE NULL END, \
         (SELECT test FROM orders WHERE id = $2))",
    )
    .bind(id)
    .bind(order_id)
    .bind(status)
    .bind(gateway_id)
    .bind(gateway_payment_id)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A pending payment row plus an active stock reservation for the order.
async fn create_active_reservation(pool: &PgPool, order_id: Uuid) -> anyhow::Result<Uuid> {
    let product_id = Uuid::new_v4();
    sqlx::query("INSERT INTO products (id, title, slug, price) VALUES ($1, $2, $3, 40)")
        .bind(product_id)
        .bind(format!("Reservation product {product_id}"))
        .bind(format!("reservation-{product_id}"))
        .execute(pool)
        .await?;
    let location_id: Uuid =
        sqlx::query_scalar("SELECT id FROM inventory_locations WHERE is_active LIMIT 1")
            .fetch_one(pool)
            .await?;
    let reservation_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO stock_reservations \
         (id, product_id, location_id, order_id, quantity, expires_at) \
         VALUES ($1, $2, $3, $4, 1, NOW() + INTERVAL '1 hour')",
    )
    .bind(reservation_id)
    .bind(product_id)
    .bind(location_id)
    .bind(order_id)
    .execute(pool)
    .await?;
    Ok(reservation_id)
}

async fn assert_cancelled_with_released_reservation(
    pool: &PgPool,
    order_id: Uuid,
) -> anyhow::Result<()> {
    let states: (String, String, String, String) = sqlx::query_as(
        "SELECT p.status::text, o.status::text, o.payment_status::text, r.status::text \
         FROM orders o JOIN payments p ON p.order_id = o.id \
         JOIN stock_reservations r ON r.order_id = o.id WHERE o.id = $1",
    )
    .bind(order_id)
    .fetch_one(pool)
    .await?;
    ensure!(
        states
            == (
                "cancelled".to_string(),
                "cancelled".to_string(),
                "cancelled".to_string(),
                "released".to_string()
            )
    );
    Ok(())
}

fn auth(customer_id: Uuid) -> JwtAuth {
    JwtAuth {
        customer_id,
        email: "customer@example.com".to_string(),
        permissions: vec!["read".to_string()],
    }
}

fn admin() -> JwtAuth {
    JwtAuth {
        customer_id: Uuid::new_v4(),
        email: "admin@example.com".to_string(),
        permissions: vec!["admin".to_string()],
    }
}

/// An order that checkout has already taken payment for: a paid payment row
/// and the order confirmed through the same service call the payment flows
/// use.
async fn create_paid_order(
    state: &AppState,
    pool: &PgPool,
    owner: Uuid,
    gateway_id: &str,
) -> anyhow::Result<Uuid> {
    let order_id = create_order(pool, Some(owner), "paid@example.com").await?;
    seed_payment(pool, order_id, gateway_id, "secondary_intent_1", "paid").await?;
    state
        .order_service
        .confirm_order_after_payment(order_id)
        .await?;
    Ok(order_id)
}

async fn send_webhook(
    state: &AppState,
    gateway_id: &str,
    event_type: WebhookEventType,
    payment_id: &str,
    transaction_id: Option<&str>,
    data: serde_json::Value,
) -> anyhow::Result<()> {
    let event = WebhookEvent {
        event_type,
        payment_id: payment_id.to_string(),
        transaction_id: transaction_id.map(str::to_string),
        data,
        timestamp: chrono::Utc::now(),
    };
    let _ = handle_webhook(
        State(state.clone()),
        axum::extract::Path(gateway_id.to_string()),
        axum::http::HeaderMap::new(),
        serde_json::to_string(&event)?,
    )
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "Requires PostgreSQL TEST_DATABASE_URL"]
async fn payment_lookups_are_scoped_to_owner_and_gateway_disambiguated() -> anyhow::Result<()> {
    let pool = test_pool().await?;
    // Gateway ids carry a per-run suffix (#140): the partial unique index on
    // (gateway, gateway_payment_id) would otherwise reject a re-run against
    // the same database, since the seeded intent ids are fixed literals.
    let primary_id = format!("identity-primary-{}", &Uuid::new_v4().to_string()[..8]);
    let other_id = format!("identity-other-{}", &Uuid::new_v4().to_string()[..8]);
    let primary = SecondaryGateway::default();
    let other = SecondaryGateway::default();
    let mut payment_service = PaymentService::new(primary_id.to_string());
    payment_service.register_gateway(primary_id.to_string(), Box::new(primary.clone()));
    payment_service.register_gateway(other_id.to_string(), Box::new(other.clone()));
    let state = test_app_state(pool.clone(), payment_service).await;
    let owner = create_customer(&pool, &format!("identity-{}@example.com", Uuid::new_v4())).await?;
    let stranger =
        create_customer(&pool, &format!("stranger-{}@example.com", Uuid::new_v4())).await?;
    let first_order = create_order(&pool, Some(owner), "identity@example.com").await?;
    let other_order = create_order(&pool, Some(owner), "identity@example.com").await?;
    // The same provider identifier at two gateways.
    seed_payment(
        &pool,
        first_order,
        &primary_id,
        "secondary_intent_1",
        "paid",
    )
    .await?;
    let other_payment_id = seed_payment(
        &pool,
        other_order,
        &other_id,
        "secondary_intent_1",
        "pending",
    )
    .await?;

    // Another customer cannot read the payment at all.
    let foreign = get_payment_status(
        State(state.clone()),
        Extension(auth(stranger)),
        axum::extract::Path(format!("{primary_id}:secondary_intent_1")),
    )
    .await
    .unwrap_err();
    ensure!(foreign.status_code() == 404);
    ensure!(primary.calls().statuses.is_empty());

    // A bare provider identifier is ambiguous and touches no gateway.
    let ambiguous = get_payment_status(
        State(state.clone()),
        Extension(auth(owner)),
        axum::extract::Path("secondary_intent_1".to_string()),
    )
    .await
    .unwrap_err();
    ensure!(ambiguous.status_code() == 402);
    ensure!(primary.calls().statuses.is_empty());
    ensure!(other.calls().statuses.is_empty());

    let composite = get_payment_status(
        State(state.clone()),
        Extension(auth(owner)),
        axum::extract::Path(format!("{primary_id}:secondary_intent_1")),
    )
    .await?;
    ensure!(composite.payment_id == "secondary_intent_1");
    ensure!(primary.calls().statuses.as_slice() == ["secondary_intent_1"]);
    let _ = get_payment_status(
        State(state.clone()),
        Extension(auth(owner)),
        axum::extract::Path(other_payment_id.to_string()),
    )
    .await?;
    ensure!(other.calls().statuses.as_slice() == ["secondary_intent_1"]);

    // Refunds are admin-only and need the same disambiguation.
    let customer_refund = refund_payment(
        State(state.clone()),
        Extension(auth(owner)),
        None,
        rcommerce_api::admin_audit::AuditContext::default(),
        axum::extract::Path(format!("{primary_id}:secondary_intent_1")),
        Json(RefundRequest {
            amount: None,
            reason: "customer_request".to_string(),
        }),
    )
    .await
    .unwrap_err();
    ensure!(customer_refund.status_code() == 403);
    let ambiguous_refund = refund_payment(
        State(state.clone()),
        Extension(admin()),
        None,
        rcommerce_api::admin_audit::AuditContext::default(),
        axum::extract::Path("secondary_intent_1".to_string()),
        Json(RefundRequest {
            amount: None,
            reason: "customer_request".to_string(),
        }),
    )
    .await
    .unwrap_err();
    ensure!(ambiguous_refund.status_code() == 402);
    ensure!(primary.calls().refunds.is_empty());
    let _ = refund_payment(
        State(state.clone()),
        Extension(admin()),
        None,
        rcommerce_api::admin_audit::AuditContext::default(),
        axum::extract::Path(format!("{primary_id}:secondary_intent_1")),
        Json(RefundRequest {
            amount: None,
            reason: "customer_request".to_string(),
        }),
    )
    .await?;
    ensure!(primary.calls().refunds.len() == 1);
    ensure!(other.calls().refunds.is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "Requires PostgreSQL TEST_DATABASE_URL"]
async fn webhook_lookup_is_scoped_to_path_gateway() -> anyhow::Result<()> {
    let pool = test_pool().await?;
    let gateway_id = format!("webhook-owner-{}", &Uuid::new_v4().to_string()[..8]);
    let secondary = SecondaryGateway::default();
    let mut payment_service = PaymentService::new(gateway_id.to_string());
    payment_service.register_gateway(gateway_id.to_string(), Box::new(secondary));
    payment_service.register_gateway(
        "webhook-unknown".to_string(),
        Box::new(SecondaryGateway::default()),
    );
    let state = test_app_state(pool.clone(), payment_service).await;
    let owner = create_customer(&pool, &format!("webhook-{}@example.com", Uuid::new_v4())).await?;
    let order_id = create_order(&pool, Some(owner), "webhook@example.com").await?;
    seed_payment(
        &pool,
        order_id,
        &gateway_id,
        "secondary_intent_1",
        "pending",
    )
    .await?;

    send_webhook(
        &state,
        "webhook-unknown",
        WebhookEventType::PaymentSucceeded,
        "secondary_intent_1",
        None,
        serde_json::json!({}),
    )
    .await?;
    let untouched: (String, String) = sqlx::query_as(
        "SELECT p.status::text, o.status::text FROM payments p \
         JOIN orders o ON o.id = p.order_id WHERE p.order_id = $1",
    )
    .bind(order_id)
    .fetch_one(&pool)
    .await?;
    ensure!(untouched == ("pending".to_string(), "pending".to_string()));

    send_webhook(
        &state,
        &gateway_id,
        WebhookEventType::PaymentSucceeded,
        "secondary_intent_1",
        None,
        serde_json::json!({}),
    )
    .await?;
    let updated: (String, String) = sqlx::query_as(
        "SELECT p.status::text, o.status::text FROM payments p \
         JOIN orders o ON o.id = p.order_id WHERE p.order_id = $1",
    )
    .bind(order_id)
    .fetch_one(&pool)
    .await?;
    ensure!(updated == ("paid".to_string(), "confirmed".to_string()));
    Ok(())
}

#[tokio::test]
#[ignore = "Requires PostgreSQL TEST_DATABASE_URL"]
async fn synchronous_partial_refund_stays_paid_without_a_webhook() -> anyhow::Result<()> {
    let pool = test_pool().await?;
    let gateway_id = format!("refund-sync-partial-{}", &Uuid::new_v4().to_string()[..8]);
    let secondary = SecondaryGateway::default();
    let mut payment_service = PaymentService::new(gateway_id.to_string());
    payment_service.register_gateway(gateway_id.to_string(), Box::new(secondary));
    let state = test_app_state(pool.clone(), payment_service).await;
    let owner = create_customer(
        &pool,
        &format!("sync-refund-{}@example.com", Uuid::new_v4()),
    )
    .await?;
    let order_id = create_paid_order(&state, &pool, owner, &gateway_id).await?;

    let _ = refund_payment(
        State(state.clone()),
        Extension(admin()),
        None,
        rcommerce_api::admin_audit::AuditContext::default(),
        axum::extract::Path(format!("{gateway_id}:secondary_intent_1")),
        Json(RefundRequest {
            amount: Some("10.00".to_string()),
            reason: "customer_request".to_string(),
        }),
    )
    .await?;
    let refunded: (String, String, String, Decimal, bool) = sqlx::query_as(
        "SELECT p.status::text, o.status::text, o.payment_status::text, r.amount, \
         r.settled_at IS NOT NULL FROM payments p JOIN orders o ON o.id = p.order_id \
         JOIN refunds r ON r.payment_id = p.id WHERE p.order_id = $1",
    )
    .bind(order_id)
    .fetch_one(&pool)
    .await?;
    ensure!(
        refunded
            == (
                "paid".to_string(),
                "confirmed".to_string(),
                "paid".to_string(),
                dec!(10.00),
                true
            )
    );
    // The admin refund wrote one payment.refunded audit row, in the refund's
    // own transaction, with what moved and the admin's reason.
    let audit: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT changes FROM admin_audit_log WHERE action = 'payment.refunded' \
         AND entity_type = 'payment' \
         AND entity_id = (SELECT id FROM payments WHERE order_id = $1)",
    )
    .bind(order_id)
    .fetch_all(&pool)
    .await?;
    ensure!(audit.len() == 1, "payment.refunded rows: {audit:?}");
    ensure!(audit[0]["before"]["refund"].is_null());
    ensure!(audit[0]["after"]["refund"]["amount"] == "10.00");
    ensure!(audit[0]["after"]["refund"]["currency"] == "USD");
    ensure!(audit[0]["reason"] == "customer_request");

    send_webhook(
        &state,
        &gateway_id,
        WebhookEventType::PaymentPartiallyRefunded,
        "secondary_intent_1",
        Some("secondary_refund_1"),
        serde_json::json!({
            "id": "secondary_refund_1",
            "amount": "10.00",
            "currency": "USD",
            "status": "succeeded"
        }),
    )
    .await?;
    let (refund_count, settled): (i64, Decimal) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(amount), 0) FROM refunds \
         WHERE payment_id = (SELECT id FROM payments WHERE order_id = $1) AND status = 'refunded'",
    )
    .bind(order_id)
    .fetch_one(&pool)
    .await?;
    ensure!(refund_count == 1);
    ensure!(settled == dec!(10.00));
    Ok(())
}

#[tokio::test]
#[ignore = "Requires PostgreSQL TEST_DATABASE_URL"]
async fn refund_webhooks_reconcile_partial_then_full_with_actual_amounts() -> anyhow::Result<()> {
    let pool = test_pool().await?;
    let gateway_id = format!(
        "refund-webhook-cumulative-{}",
        &Uuid::new_v4().to_string()[..8]
    );
    let secondary = SecondaryGateway::default();
    let mut payment_service = PaymentService::new(gateway_id.to_string());
    payment_service.register_gateway(gateway_id.to_string(), Box::new(secondary));
    let state = test_app_state(pool.clone(), payment_service).await;
    let owner = create_customer(
        &pool,
        &format!("webhook-refund-{}@example.com", Uuid::new_v4()),
    )
    .await?;
    let order_id = create_paid_order(&state, &pool, owner, &gateway_id).await?;
    let payment_id: Uuid = sqlx::query_scalar("SELECT id FROM payments WHERE order_id = $1")
        .bind(order_id)
        .fetch_one(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO refunds (payment_id, order_id, amount, currency, status, gateway_refund_id) \
         VALUES ($1, $2, 1, 'USD', 'pending', 'webhook_refund_partial')",
    )
    .bind(payment_id)
    .bind(order_id)
    .execute(&pool)
    .await?;

    send_webhook(
        &state,
        &gateway_id,
        WebhookEventType::PaymentPartiallyRefunded,
        "webhook_refund_partial",
        Some("secondary_intent_1"),
        serde_json::json!({"amount": "10.00", "currency": "USD"}),
    )
    .await?;
    let partial: (String, String, String, Decimal, bool) = sqlx::query_as(
        "SELECT p.status::text, o.status::text, o.payment_status::text, r.amount, \
         r.settled_at IS NOT NULL FROM payments p JOIN orders o ON o.id = p.order_id \
         JOIN refunds r ON r.payment_id = p.id WHERE p.order_id = $1",
    )
    .bind(order_id)
    .fetch_one(&pool)
    .await?;
    ensure!(
        partial
            == (
                "paid".to_string(),
                "confirmed".to_string(),
                "paid".to_string(),
                dec!(10.00),
                true
            )
    );

    send_webhook(
        &state,
        &gateway_id,
        WebhookEventType::PaymentRefunded,
        "webhook_refund_full",
        Some("secondary_intent_1"),
        serde_json::json!({"amount": 30.00, "currency": "USD"}),
    )
    .await?;
    let full: (String, String, String, Decimal, i64) = sqlx::query_as(
        "SELECT p.status::text, o.status::text, o.payment_status::text, \
         SUM(r.amount), COUNT(*) FILTER (WHERE r.settled_at IS NULL) \
         FROM payments p JOIN orders o ON o.id = p.order_id \
         JOIN refunds r ON r.payment_id = p.id WHERE p.order_id = $1 \
         GROUP BY p.status, o.status, o.payment_status",
    )
    .bind(order_id)
    .fetch_one(&pool)
    .await?;
    ensure!(
        full == (
            "refunded".to_string(),
            "refunded".to_string(),
            "refunded".to_string(),
            dec!(40.00),
            0
        )
    );

    send_webhook(
        &state,
        &gateway_id,
        WebhookEventType::PaymentRefunded,
        "webhook_refund_full",
        Some("secondary_intent_1"),
        serde_json::json!({"amount": 30.00, "currency": "USD"}),
    )
    .await?;
    let settled: Decimal = sqlx::query_scalar(
        "SELECT SUM(amount) FROM refunds WHERE payment_id = $1 AND status = 'refunded'",
    )
    .bind(payment_id)
    .fetch_one(&pool)
    .await?;
    ensure!(settled == dec!(40.00));
    Ok(())
}

#[tokio::test]
#[ignore = "Requires PostgreSQL TEST_DATABASE_URL"]
async fn migration_022_upgrade_handles_legacy_duplicate_identifiers() -> anyhow::Result<()> {
    let pool = test_pool().await?;
    let schema = format!("payment_022_{}", &Uuid::new_v4().to_string()[..8]);
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&pool)
        .await?;
    let mut connection = pool.acquire().await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET search_path TO {schema}, public"
    )))
    .execute(&mut *connection)
    .await?;
    sqlx::raw_sql(
        "CREATE TABLE customers (id UUID PRIMARY KEY, airwallex_customer_id VARCHAR(255)); \
         CREATE TABLE orders (id UUID PRIMARY KEY); \
         CREATE TABLE payments ( \
             id UUID PRIMARY KEY, order_id UUID NOT NULL REFERENCES orders(id), \
             gateway VARCHAR(50) NOT NULL, gateway_payment_id VARCHAR(255), \
             updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW() \
         );",
    )
    .execute(&mut *connection)
    .await?;
    let first_customer = Uuid::new_v4();
    let duplicate_customer = Uuid::new_v4();
    let unique_customer = Uuid::new_v4();
    for (customer_id, provider_id) in [
        (first_customer, "cus_duplicate"),
        (duplicate_customer, "cus_duplicate"),
        (unique_customer, "cus_unique"),
    ] {
        sqlx::query("INSERT INTO customers (id, airwallex_customer_id) VALUES ($1, $2)")
            .bind(customer_id)
            .bind(provider_id)
            .execute(&mut *connection)
            .await?;
    }
    let order_id = Uuid::new_v4();
    sqlx::query("INSERT INTO orders (id) VALUES ($1)")
        .bind(order_id)
        .execute(&mut *connection)
        .await?;
    for (payment_id, provider_id) in [
        (Uuid::new_v4(), "intent_duplicate"),
        (Uuid::new_v4(), "intent_duplicate"),
        (Uuid::new_v4(), "intent_unique"),
    ] {
        sqlx::query(
            "INSERT INTO payments (id, order_id, gateway, gateway_payment_id) \
             VALUES ($1, $2, 'airwallex', $3)",
        )
        .bind(payment_id)
        .bind(order_id)
        .bind(provider_id)
        .execute(&mut *connection)
        .await?;
    }

    sqlx::raw_sql(include_str!(
        "../../rcommerce-core/migrations/022_saved_payment_method_ownership.sql"
    ))
    .execute(&mut *connection)
    .await?;

    let mapped_duplicate: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM payment_gateway_customers WHERE gateway_customer_id = 'cus_duplicate'",
    )
    .fetch_one(&mut *connection)
    .await?;
    let mapped_unique: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM payment_gateway_customers \
         WHERE customer_id = $1 AND gateway_customer_id = 'cus_unique'",
    )
    .bind(unique_customer)
    .fetch_one(&mut *connection)
    .await?;
    ensure!(mapped_duplicate == 0);
    ensure!(mapped_unique == 1);
    let quarantined: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM payment_identifier_conflicts \
         WHERE gateway_payment_id = 'intent_duplicate'",
    )
    .fetch_one(&mut *connection)
    .await?;
    let remaining_duplicate: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM payments WHERE gateway_payment_id = 'intent_duplicate'",
    )
    .fetch_one(&mut *connection)
    .await?;
    ensure!(quarantined == 2);
    ensure!(remaining_duplicate == 0);
    let duplicate_insert = sqlx::query(
        "INSERT INTO payments (id, order_id, gateway, gateway_payment_id) \
         VALUES ($1, $2, 'airwallex', 'intent_unique')",
    )
    .bind(Uuid::new_v4())
    .bind(order_id)
    .execute(&mut *connection)
    .await;
    ensure!(duplicate_insert.is_err());

    sqlx::query("SET search_path TO public")
        .execute(&mut *connection)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&mut *connection)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "Requires PostgreSQL TEST_DATABASE_URL"]
async fn cancelled_status_polls_finalize_orders_and_release_reservations() -> anyhow::Result<()> {
    let pool = test_pool().await?;
    let gateway_id = format!("cancel-poll-{}", &Uuid::new_v4().to_string()[..8]);
    let poll_gateway = SecondaryGateway::default();
    let mut payment_service = PaymentService::new(gateway_id.to_string());
    payment_service.register_gateway(gateway_id.to_string(), Box::new(poll_gateway.clone()));
    let state = test_app_state(pool.clone(), payment_service).await;
    let owner = create_customer(
        &pool,
        &format!("cancellation-{}@example.com", Uuid::new_v4()),
    )
    .await?;

    let poll_order = create_order(&pool, Some(owner), "cancel@example.com").await?;
    create_active_reservation(&pool, poll_order).await?;
    seed_payment(
        &pool,
        poll_order,
        &gateway_id,
        "cancel_poll_intent",
        "pending",
    )
    .await?;
    *poll_gateway.status.lock().unwrap() = PaymentStatus::Cancelled;
    let response = get_payment_status(
        State(state.clone()),
        Extension(auth(owner)),
        axum::extract::Path(format!("{gateway_id}:cancel_poll_intent")),
    )
    .await?
    .0;
    ensure!(response.status == PaymentStatus::Cancelled);
    assert_cancelled_with_released_reservation(&pool, poll_order).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "Requires PostgreSQL TEST_DATABASE_URL"]
async fn succeeded_failed_and_cancelled_webhooks_preserve_refunded_payments() -> anyhow::Result<()>
{
    let pool = test_pool().await?;
    let gateway_id = format!(
        "refunded-terminal-webhooks-{}",
        &Uuid::new_v4().to_string()[..8]
    );
    let secondary = SecondaryGateway::default();
    let mut payment_service = PaymentService::new(gateway_id.to_string());
    payment_service.register_gateway(gateway_id.to_string(), Box::new(secondary));
    let state = test_app_state(pool.clone(), payment_service).await;
    let owner = create_customer(
        &pool,
        &format!("terminal-refund-{}@example.com", Uuid::new_v4()),
    )
    .await?;
    let order_id = create_paid_order(&state, &pool, owner, &gateway_id).await?;
    let _ = refund_payment(
        State(state.clone()),
        Extension(admin()),
        None,
        rcommerce_api::admin_audit::AuditContext::default(),
        axum::extract::Path(format!("{gateway_id}:secondary_intent_1")),
        Json(RefundRequest {
            amount: None,
            reason: "customer_request".to_string(),
        }),
    )
    .await?;

    for event_type in [
        WebhookEventType::PaymentSucceeded,
        WebhookEventType::PaymentFailed,
        WebhookEventType::PaymentCancelled,
    ] {
        send_webhook(
            &state,
            &gateway_id,
            event_type,
            "secondary_intent_1",
            None,
            serde_json::json!({}),
        )
        .await?;
        let states: (String, String, String) = sqlx::query_as(
            "SELECT p.status::text, o.status::text, o.payment_status::text \
             FROM payments p JOIN orders o ON o.id = p.order_id WHERE p.order_id = $1",
        )
        .bind(order_id)
        .fetch_one(&pool)
        .await?;
        ensure!(
            states
                == (
                    "refunded".to_string(),
                    "refunded".to_string(),
                    "refunded".to_string()
                )
        );
    }
    Ok(())
}
