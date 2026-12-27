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

//! Subscription writes are split by role. `PUT /api/v1/subscriptions/{id}`
//! used to take the full update DTO from anyone who owned the row, so a
//! customer could rewrite their own `amount`, `next_billing_at`,
//! `payment_method_id` or `status` and the billing loop would charge
//! whatever was stored; `POST /api/v1/subscriptions/{id}/reset-dunning`
//! used to let the owner move PastDue straight back to Active without
//! paying. Both are staff-only now: the customer path carries `notes`
//! alone (and refuses every other key), and reset-dunning is admin-only.
//!
//! Pins:
//! - a customer JWT updating amount, next_billing_at, status or
//!   payment_method_id is refused (403/404) and the row is unchanged
//! - a customer JWT on reset-dunning is refused, and the status stays
//!   PastDue
//! - a customer may still update notes, and nothing else rides along
//! - an admin JWT updates the money fields and resets dunning as before
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; in CI a missing database is a
//! failure, not a skip (rcommerce_core::skip_db_test).

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use rcommerce_api::middleware::{auth_middleware, client_ip_middleware};
use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::config::RateLimitConfig;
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
        std::path::PathBuf::from("./test_uploads_subscription_role_fields"),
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

/// The customer-facing routes under test, mounted as server.rs mounts them.
fn app(state: AppState) -> Router {
    let protected = Router::new()
        .merge(rcommerce_api::routes::subscription_router())
        .merge(rcommerce_api::routes::dunning_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));
    Router::new()
        .nest("/api/v1", protected)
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

/// A live server over `app()`; `tokens` mints access tokens per role.
struct Harness {
    base: String,
    pool: PgPool,
    auth_service: AuthService,
}

impl Harness {
    async fn start(pool: PgPool) -> Option<Harness> {
        let state = build_app_state(pool.clone()).await.unwrap();
        let auth_service = state.auth_service.clone();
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
        Some(Harness {
            base: format!("http://{addr}/api/v1"),
            pool,
            auth_service,
        })
    }

    /// A verified customer with `role`, and that customer's bearer token.
    async fn account(&self, role: CustomerRole) -> (Uuid, String) {
        let id = Uuid::new_v4();
        let email = format!("subrole-{id}@example.com");
        let role_name = match role {
            CustomerRole::Admin => "admin",
            CustomerRole::Manager => "manager",
            CustomerRole::Customer => "customer",
        };
        sqlx::query(
            "INSERT INTO customers (id, email, first_name, last_name, currency, email_verified, role) \
             VALUES ($1, $2, 'Sub', 'Role', 'USD', true, $3::customer_role)",
        )
        .bind(id)
        .bind(&email)
        .bind(role_name)
        .execute(&self.pool)
        .await
        .unwrap();
        let token = self
            .auth_service
            .generate_access_token(id, &email, &role)
            .unwrap();
        (id, format!("Bearer {token}"))
    }

    /// One subscription row for `customer`, freshly past_due.
    async fn subscription(&self, customer: Uuid) -> Uuid {
        let id = Uuid::new_v4();
        let product_id = Uuid::new_v4();
        let order_id = Uuid::new_v4();
        sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'Sub Role', $2, 10, 100)")
            .bind(product_id)
            .bind(format!("subrole-{id}"))
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO orders (id, order_number, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) VALUES ($1, $2, 'subrole@example.com', 'USD', 10, 10, 'confirmed', 'paid', 'pending')")
            .bind(order_id)
            .bind(format!("SUBROLE-{id}"))
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO subscriptions (id, customer_id, order_id, product_id, status, interval, amount, next_billing_at) VALUES ($1, $2, $3, $4, 'past_due', 'monthly', 10, NOW() + INTERVAL '1 day')")
            .bind(id)
            .bind(customer)
            .bind(order_id)
            .bind(product_id)
            .execute(&self.pool)
            .await
            .unwrap();
        id
    }

    async fn row(&self, id: Uuid) -> (String, rust_decimal::Decimal, Option<String>) {
        sqlx::query_as::<_, (String, rust_decimal::Decimal, Option<String>)>(
            "SELECT status::text, amount, payment_method_id FROM subscriptions WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn put(&self, bearer: &str, id: Uuid, body: serde_json::Value) -> reqwest::StatusCode {
        client()
            .put(format!("{}/subscriptions/{id}", self.base))
            .header("Authorization", bearer)
            .json(&body)
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn reset_dunning(&self, bearer: &str, id: Uuid) -> reqwest::StatusCode {
        client()
            .post(format!("{}/subscriptions/{id}/reset-dunning", self.base))
            .header("Authorization", bearer)
            .send()
            .await
            .unwrap()
            .status()
    }
}

/// The forbidden customer fields: every one refused, row unchanged.
#[tokio::test]
async fn customer_cannot_rewrite_money_fields() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let Some(h) = Harness::start(pool).await else {
        return;
    };
    let (customer, bearer) = h.account(CustomerRole::Customer).await;
    let id = h.subscription(customer).await;
    let (status, amount, method) = h.row(id).await;

    for body in [
        json!({"amount": "0.01"}),
        json!({"next_billing_at": "2030-01-01T00:00:00Z"}),
        json!({"status": "Active"}),
        json!({"payment_method_id": "pm_attacker"}),
    ] {
        let code = h.put(&bearer, id, body.clone()).await;
        assert_eq!(code, 403, "customer PUT {body} must be refused, got {code}");
    }

    // A foreign subscription is still 404 (no id enumeration).
    let (other, _) = h.account(CustomerRole::Customer).await;
    let foreign = h.subscription(other).await;
    assert_eq!(
        h.put(&bearer, foreign, json!({"amount": "0.01"})).await,
        404
    );

    let (status_after, amount_after, method_after) = h.row(id).await;
    assert_eq!(
        (status, amount, method),
        (status_after, amount_after, method_after)
    );
}

/// The customer path carries notes, and a smuggling key fails the whole
/// update rather than slipping past with the notes.
#[tokio::test]
async fn customer_updates_notes_only() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let Some(h) = Harness::start(pool).await else {
        return;
    };
    let (customer, bearer) = h.account(CustomerRole::Customer).await;
    let id = h.subscription(customer).await;

    assert_eq!(h.put(&bearer, id, json!({"notes": "gift wrap"})).await, 200);
    let note: Option<String> = sqlx::query_scalar("SELECT notes FROM subscriptions WHERE id = $1")
        .bind(id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(note.as_deref(), Some("gift wrap"));

    // notes + a forbidden key: refused, and the note does not land either.
    let code = h
        .put(&bearer, id, json!({"notes": "sneaky", "amount": "0.01"}))
        .await;
    assert_eq!(code, 403, "mixed body must be refused, got {code}");
    let note: Option<String> = sqlx::query_scalar("SELECT notes FROM subscriptions WHERE id = $1")
        .bind(id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(note.as_deref(), Some("gift wrap"));
}

/// Reset-dunning is admin-only: the owner cannot clear past_due.
#[tokio::test]
async fn customer_cannot_reset_dunning() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let Some(h) = Harness::start(pool).await else {
        return;
    };
    let (customer, bearer) = h.account(CustomerRole::Customer).await;
    let id = h.subscription(customer).await;

    let code = h.reset_dunning(&bearer, id).await;
    assert_eq!(
        code, 403,
        "customer reset-dunning must be refused, got {code}"
    );
    let (status, _, _) = h.row(id).await;
    assert_eq!(status, "past_due", "status must not move");
}

/// Admin keeps the full update DTO and reset-dunning.
#[tokio::test]
async fn admin_keeps_full_update_and_reset() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let Some(h) = Harness::start(pool).await else {
        return;
    };
    let (customer, _) = h.account(CustomerRole::Customer).await;
    let id = h.subscription(customer).await;
    let (_, admin_bearer) = h.account(CustomerRole::Admin).await;

    assert_eq!(
        h.put(
            &admin_bearer,
            id,
            json!({"amount": "25.50", "status": "Active", "payment_method_id": "pm_new"})
        )
        .await,
        200
    );
    let (status, amount, method) = h.row(id).await;
    assert_eq!(status, "active");
    assert_eq!(amount.to_string(), "25.50");
    assert_eq!(method.as_deref(), Some("pm_new"));

    // Reset still moves past_due → active for an admin.
    let id2 = h.subscription(customer).await;
    assert_eq!(h.reset_dunning(&admin_bearer, id2).await, 200);
    let (status, _, _) = h.row(id2).await;
    assert_eq!(status, "active");
}
