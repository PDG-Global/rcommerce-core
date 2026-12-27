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

//! Two money holes around cancellations, both fixed in the same change.
//!
//! First: an order cancelled while its payment was still in flight used to
//! take the money silently when the payment completed a moment later. The
//! success webhook found the order cancelled, logged "not re-confirming",
//! and left the charge on the card with nobody told. Now the webhook
//! refunds that payment through the locked refund path.
//!
//! Second: cancelling an order left the live payment intent open at the
//! gateway, so it could still complete after the order was gone — which is
//! exactly how the first hole is reached. Now the cancellation closes the
//! intent at the gateway and marks the payment row cancelled.
//!
//! Pins:
//! - a success webhook on a cancelled order issues exactly one refund (full
//!   amount), records it, and leaves the order cancelled but settled
//! - a repeat of the same webhook is ignored: no second refund
//! - a success webhook on a non-cancelled order refunds nothing
//! - cancelling an order cancels its in-flight intent at the gateway and
//!   marks the payment row cancelled
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; skips gracefully without it.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;

use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::order::service::OrderService;
use rcommerce_core::payment::agnostic::*;
use rcommerce_core::payment::{
    CreatePaymentRequest, Payment, PaymentGateway, PaymentSession, Refund,
    RefundStatus as LegacyRefundStatus, WebhookEvent as LegacyWebhookEvent,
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

/// A recorded refund call: the gateway payment id and the amount asked
/// for (None is an unbounded refund).
type RefundCall = (String, Option<Decimal>);

/// Legacy-trait gateway that records the two calls the fixes introduce:
/// refunds and in-flight intent cancellations. Everything else is refused
/// so a stray call cannot pass silently.
#[derive(Clone, Default)]
struct RecordingGateway {
    refunds: Arc<Mutex<Vec<RefundCall>>>,
    cancels: Arc<Mutex<Vec<String>>>,
}

impl RecordingGateway {
    fn refund_calls(&self) -> Vec<RefundCall> {
        self.refunds.lock().unwrap().clone()
    }

    fn cancel_calls(&self) -> Vec<String> {
        self.cancels.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl PaymentGateway for RecordingGateway {
    fn id(&self) -> &'static str {
        "recording"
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
        self.refunds
            .lock()
            .unwrap()
            .push((payment_id.to_string(), amount));
        Ok(Refund {
            id: format!("re_{}", Uuid::new_v4()),
            payment_id: payment_id.to_string(),
            amount: amount.unwrap_or(Decimal::new(40, 0)),
            currency: "USD".to_string(),
            status: LegacyRefundStatus::Succeeded,
            reason: reason.to_string(),
            created_at: chrono::Utc::now(),
        })
    }

    async fn cancel_payment(&self, payment_id: &str) -> rcommerce_core::Result<()> {
        self.cancels.lock().unwrap().push(payment_id.to_string());
        Ok(())
    }

    async fn get_payment(&self, _payment_id: &str) -> rcommerce_core::Result<Payment> {
        Err(rcommerce_core::Error::payment_error("unexpected get call"))
    }

    async fn handle_webhook(
        &self,
        _payload: &[u8],
        _signature: &str,
    ) -> rcommerce_core::Result<LegacyWebhookEvent> {
        Err(rcommerce_core::Error::payment_error(
            "unexpected legacy webhook call",
        ))
    }
}

/// Agnostic-trait stub: the webhook route only needs `handle_webhook`, and
/// it must hand back the event the payload describes (the payment id has to
/// match the seeded payment row).
#[derive(Clone, Default)]
struct WebhookStub;

#[async_trait::async_trait]
impl AgnosticPaymentGateway for WebhookStub {
    async fn get_config(&self) -> rcommerce_core::Result<GatewayConfig> {
        Ok(GatewayConfig {
            gateway_id: "stub".to_string(),
            gateway_name: "Webhook Stub".to_string(),
            payment_methods: vec![],
            supports_3ds: false,
            supports_webhooks: true,
            supports_refunds: true,
            supports_partial_refunds: true,
            supported_currencies: vec!["USD".to_string()],
            default_currency: "USD".to_string(),
        })
    }

    async fn initiate_payment(
        &self,
        _request: InitiatePaymentRequest,
    ) -> rcommerce_core::Result<InitiatePaymentResponse> {
        Err(rcommerce_core::Error::payment_error("Not used"))
    }

    async fn complete_payment_action(
        &self,
        _request: CompletePaymentActionRequest,
    ) -> rcommerce_core::Result<CompletePaymentActionResponse> {
        Err(rcommerce_core::Error::payment_error("Not used"))
    }

    async fn get_payment_status(&self, _payment_id: &str) -> rcommerce_core::Result<PaymentStatus> {
        Err(rcommerce_core::Error::payment_error("Not used"))
    }

    async fn refund_payment(
        &self,
        _payment_id: &str,
        _amount: Option<Decimal>,
        _reason: &str,
    ) -> rcommerce_core::Result<RefundResponse> {
        Err(rcommerce_core::Error::payment_error("Not used"))
    }

    async fn handle_webhook(
        &self,
        payload: &[u8],
        _headers: &[(String, String)],
    ) -> rcommerce_core::Result<WebhookEvent> {
        serde_json::from_slice(payload).map_err(Into::into)
    }

    async fn tokenize_payment_method(
        &self,
        _payment_method_data: PaymentMethodData,
    ) -> rcommerce_core::Result<PaymentMethodToken> {
        Err(rcommerce_core::Error::payment_error("Not used"))
    }

    async fn get_saved_payment_methods(
        &self,
        _customer_id: &str,
    ) -> rcommerce_core::Result<Vec<PaymentMethodInfo>> {
        Ok(vec![])
    }

    async fn delete_payment_method(&self, _token: &str) -> rcommerce_core::Result<()> {
        Ok(())
    }
}

/// App state whose order service refunds and cancels through the recording
/// gateway, and whose payment service resolves webhooks through the stub.
async fn test_app_state(pool: PgPool, gateway_id: String) -> (AppState, RecordingGateway) {
    let recorder = RecordingGateway::default();
    let db = Database::new(pool.clone());
    let product_service = ProductService::new(ProductRepository::new(db.clone()));
    let customer_service = CustomerService::new(CustomerRepository::new(db.clone()));
    let auth_service = AuthService::new(Config::default());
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
        Box::new(recorder.clone()),
        inventory_service.as_ref().clone(),
        OrderEventDispatcher::new(),
    ));
    let tax_service = Arc::new(rcommerce_core::tax::DefaultTaxService::new(pool.clone()));
    let shipping_factory = Arc::new(ShippingProviderFactory::new());
    let checkout_service = Arc::new(CheckoutService::new(
        cart_service.clone(),
        tax_service.clone(),
        order_service.clone(),
        Arc::new(recorder.clone()),
        shipping_factory.clone(),
        CheckoutConfig::default(),
    ));
    let mut payment_service = PaymentService::new(gateway_id.clone());
    payment_service.register_gateway(gateway_id, Box::new(WebhookStub));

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
            std::path::PathBuf::from("./test_uploads_paid_after_cancel"),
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
    .await;
    (state, recorder)
}

/// A unique gateway id per test run: the partial unique index on
/// (gateway, gateway_payment_id) rejects fixed literals on a re-run.
fn unique_gateway() -> String {
    format!("recording-{}", &Uuid::new_v4().to_string()[..8])
}

async fn create_customer(pool: &PgPool, email: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO customers (id, email, first_name, last_name, currency) \
         VALUES ($1, $2, 'Cancel', 'Buyer', 'USD')",
    )
    .bind(id)
    .bind(email)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// Seed an order in the given status/payment_status.
async fn create_order(
    pool: &PgPool,
    customer_id: Uuid,
    status: &str,
    payment_status: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, \
         subtotal, tax_total, shipping_total, discount_total, total, status, payment_status, \
         fulfillment_status) VALUES ($1, $2, $3, 'cancel@example.com', 'USD', 40, 0, 0, 0, 40, \
         $4::order_status, $5::payment_status, 'pending')",
    )
    .bind(id)
    .bind(format!("CANCEL-{id}"))
    .bind(customer_id)
    .bind(status)
    .bind(payment_status)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// Seed a payment row the way checkout persists one.
#[allow(clippy::too_many_arguments)]
async fn seed_payment(
    pool: &PgPool,
    order_id: Uuid,
    gateway_id: &str,
    gateway_payment_id: &str,
    status: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO payments (id, order_id, amount, currency, status, gateway, \
         gateway_payment_id, payment_method, card_last_four, card_brand, processed_at, test) \
         VALUES ($1, $2, 40, 'USD', $3::payment_status, $4, $5, 'credit_card', '4242', 'visa', \
         CASE WHEN $3 = 'paid' THEN NOW() ELSE NULL END, false)",
    )
    .bind(id)
    .bind(order_id)
    .bind(status)
    .bind(gateway_id)
    .bind(gateway_payment_id)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn order_states(pool: &PgPool, order_id: Uuid) -> (String, String) {
    sqlx::query_as::<_, (String, String)>(
        "SELECT status::text, payment_status::text FROM orders WHERE id = $1",
    )
    .bind(order_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn payment_status(pool: &PgPool, payment_id: Uuid) -> String {
    sqlx::query_scalar::<_, String>("SELECT status::text FROM payments WHERE id = $1")
        .bind(payment_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn refund_rows(pool: &PgPool, order_id: Uuid) -> Vec<(String, Decimal)> {
    sqlx::query_as::<_, (String, Decimal)>(
        "SELECT status::text, amount FROM refunds WHERE order_id = $1",
    )
    .bind(order_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn send_success_webhook(
    state: &AppState,
    gateway_id: &str,
    gateway_payment_id: &str,
) -> anyhow::Result<()> {
    let event = WebhookEvent {
        event_type: WebhookEventType::PaymentSucceeded,
        payment_id: gateway_payment_id.to_string(),
        transaction_id: None,
        data: serde_json::json!({}),
        timestamp: chrono::Utc::now(),
    };
    let body = serde_json::to_string(&event)?;
    let response = rcommerce_api::routes::payment::handle_webhook(
        State(state.clone()),
        axum::extract::Path(gateway_id.to_string()),
        axum::http::HeaderMap::new(),
        body,
    )
    .await;
    assert!(
        response.is_ok(),
        "webhook refused: {:?}",
        response.err().map(|e| e.to_string())
    );
    Ok(())
}

/// A payment that completes after its order was cancelled is money taken
/// for goods the shop no longer owes: the webhook must refund it, once.
#[tokio::test]
async fn success_webhook_on_cancelled_order_refunds_the_payment() -> anyhow::Result<()> {
    let Some(pool) = test_pool().await else {
        return Ok(());
    };
    let gateway_id = unique_gateway();
    let (state, recorder) = test_app_state(pool.clone(), gateway_id.clone()).await;
    let customer = create_customer(
        &pool,
        &format!("late-cancel-{}@example.com", Uuid::new_v4()),
    )
    .await;
    let order = create_order(&pool, customer, "pending", "pending").await;
    let intent = format!("pi_late_{}", &Uuid::new_v4().to_string()[..8]);
    let payment = seed_payment(&pool, order, &gateway_id, &intent, "pending").await;

    // Cancel first: this closes the intent at the gateway and leaves the
    // order cancelled with payment_status still 'pending'.
    state
        .order_service
        .cancel_order(order, "customer changed their mind".to_string())
        .await?;
    assert_eq!(recorder.cancel_calls(), vec![intent.clone()]);
    assert_eq!(
        order_states(&pool, order).await,
        ("cancelled".into(), "pending".into())
    );
    assert_eq!(payment_status(&pool, payment).await, "cancelled");

    // The gateway's cancel lost the race: the money completes anyway.
    send_success_webhook(&state, &gateway_id, &intent).await?;

    // Exactly one refund, for the full amount, through the gateway.
    assert_eq!(
        recorder.refund_calls(),
        vec![(intent.clone(), Some(Decimal::new(40, 0)))]
    );
    // The refund is recorded against the payment.
    assert_eq!(
        refund_rows(&pool, order).await,
        vec![("refunded".into(), Decimal::new(40, 0))]
    );
    // The payment is settled back and the order stays cancelled but is
    // marked refunded (money did move, and it came back).
    assert_eq!(payment_status(&pool, payment).await, "refunded");
    assert_eq!(
        order_states(&pool, order).await,
        ("cancelled".into(), "refunded".into())
    );
    Ok(())
}

/// Webhook retries are normal (Airwallex, Stripe): a repeat of the same
/// success event must not refund twice.
#[tokio::test]
async fn repeated_success_webhook_refunds_only_once() -> anyhow::Result<()> {
    let Some(pool) = test_pool().await else {
        return Ok(());
    };
    let gateway_id = unique_gateway();
    let (state, recorder) = test_app_state(pool.clone(), gateway_id.clone()).await;
    let customer = create_customer(
        &pool,
        &format!("double-webhook-{}@example.com", Uuid::new_v4()),
    )
    .await;
    let order = create_order(&pool, customer, "pending", "pending").await;
    let intent = format!("pi_double_{}", &Uuid::new_v4().to_string()[..8]);
    seed_payment(&pool, order, &gateway_id, &intent, "pending").await;

    state
        .order_service
        .cancel_order(order, "cancelled before capture".to_string())
        .await?;
    send_success_webhook(&state, &gateway_id, &intent).await?;
    send_success_webhook(&state, &gateway_id, &intent).await?;
    send_success_webhook(&state, &gateway_id, &intent).await?;

    assert_eq!(recorder.refund_calls().len(), 1, "exactly one refund");
    assert_eq!(refund_rows(&pool, order).await.len(), 1);
    Ok(())
}

/// Only the cancelled case owes money back: a success webhook on an order
/// that is still alive (already confirmed by the confirm endpoint racing
/// the webhook) must not refund anything.
#[tokio::test]
async fn success_webhook_on_live_order_refunds_nothing() -> anyhow::Result<()> {
    let Some(pool) = test_pool().await else {
        return Ok(());
    };
    let gateway_id = unique_gateway();
    let (state, recorder) = test_app_state(pool.clone(), gateway_id.clone()).await;
    let customer =
        create_customer(&pool, &format!("live-order-{}@example.com", Uuid::new_v4())).await;
    let order = create_order(&pool, customer, "confirmed", "pending").await;
    let intent = format!("pi_live_{}", &Uuid::new_v4().to_string()[..8]);
    let payment = seed_payment(&pool, order, &gateway_id, &intent, "pending").await;

    send_success_webhook(&state, &gateway_id, &intent).await?;

    assert!(
        recorder.refund_calls().is_empty(),
        "no refund on a live order: {:?}",
        recorder.refund_calls()
    );
    assert!(refund_rows(&pool, order).await.is_empty());
    assert_eq!(payment_status(&pool, payment).await, "paid");
    Ok(())
}

/// Cancelling an order must close its in-flight payment intent at the
/// gateway and mark the payment row cancelled — without this the intent
/// can complete later and reach the paid-after-cancel hole.
#[tokio::test]
async fn cancelling_an_order_cancels_its_inflight_intent() -> anyhow::Result<()> {
    let Some(pool) = test_pool().await else {
        return Ok(());
    };
    let gateway_id = unique_gateway();
    let (state, recorder) = test_app_state(pool.clone(), gateway_id.clone()).await;
    let customer = create_customer(
        &pool,
        &format!("cancel-intent-{}@example.com", Uuid::new_v4()),
    )
    .await;
    let order = create_order(&pool, customer, "pending", "pending").await;
    let intent = format!("pi_intent_{}", &Uuid::new_v4().to_string()[..8]);
    let payment = seed_payment(&pool, order, &gateway_id, &intent, "pending").await;

    state
        .order_service
        .cancel_order(order, "customer changed their mind".to_string())
        .await?;

    assert_eq!(
        recorder.cancel_calls(),
        vec![intent],
        "intent cancelled at the gateway"
    );
    assert_eq!(payment_status(&pool, payment).await, "cancelled");
    assert_eq!(
        order_states(&pool, order).await,
        ("cancelled".into(), "pending".into())
    );
    assert!(
        recorder.refund_calls().is_empty(),
        "nothing captured, so nothing to refund"
    );
    Ok(())
}
