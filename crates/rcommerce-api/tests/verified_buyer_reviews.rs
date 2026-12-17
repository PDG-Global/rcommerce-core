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

//! Verified-buyer review tests (task #rCommerce:#25)
//!
//! Covers the review submission rules:
//! - logged-out visitors are refused
//! - non-buyers, buyers of a different product, and unpaid orders are refused
//! - a paid + delivered buyer succeeds once per order (held for moderation)
//! - a second review on the same order is refused
//! - author name with markup is stored and returned as plain text
//! - held reviews are invisible publicly until an admin approves them
//! - the sixth submission inside an hour is rate-limited
//!
//! Run with: cargo test --test verified_buyer_reviews -- --test-threads=1
//! Requires PostgreSQL + TEST_DATABASE_URL (or the default).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

static MIGRATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// The schema reset + migrate runs once per test binary: every test in this
/// file shares one database, and a second reset would drop the schema out
/// from under tests already running against it. Tests isolate by random
/// UUIDs in every row they create instead of by a clean database.
static MIGRATION_DONE: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

use axum::{routing::get, Router};
use rust_decimal::Decimal;
use sqlx::postgres::PgPoolOptions;
use sqlx::{Pool, Postgres};
use tokio::net::TcpListener;
use tokio::time::sleep;
use uuid::Uuid;

use rcommerce_api::server::api_routes;
use rcommerce_api::state::{AppState, AppStateParams};

use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::models::{
    CreateCustomerRequest, Currency, Customer, InventoryPolicy, ProductType,
};
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::payment::agnostic::PaymentService;
use rcommerce_core::repository::cart_repository::PgCartRepository;
use rcommerce_core::repository::coupon_repository::PgCouponRepository;
use rcommerce_core::repository::{
    CustomerRepository, Database, PostgresApiKeyRepository, PostgresSubscriptionRepository,
    ProductRepository,
};
use rcommerce_core::services::{
    AuthService, CartService, CouponService, CustomerService, OrderService, ProductService,
};
use rcommerce_core::services::{CheckoutConfig, CheckoutService};
use rcommerce_core::Config;
use rcommerce_core::StripeGateway;

#[derive(Debug, Clone)]
pub struct TestConfig {
    pub database_url: String,
    pub jwt_secret: String,
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            database_url: std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| {
                "postgresql://postgres:postgres@localhost:5432/rcommerce_test".to_string()
            }),
            jwt_secret: "test-secret-do-not-use-in-production-32-bytes".to_string(),
        }
    }
}

pub struct TestApp {
    pub app_state: AppState,
    pub db_pool: Pool<Postgres>,
    pub server_addr: SocketAddr,
    pub http_client: reqwest::Client,
    pub config: TestConfig,
}

impl TestApp {
    pub async fn new() -> anyhow::Result<Self> {
        let config = TestConfig::default();
        let _ = tracing_subscriber::fmt::try_init();

        let db_pool = PgPoolOptions::new()
            .max_connections(5)
            .connect(&config.database_url)
            .await?;

        Self::run_migrations(&db_pool).await?;

        let db = Database::new(db_pool.clone());
        let mut core_config = Config::default();
        core_config.security.jwt.secret = config.jwt_secret.clone();

        let product_repository = ProductRepository::new(db.clone());
        let customer_repository = CustomerRepository::new(db.clone());
        let cart_repo: Arc<dyn rcommerce_core::repository::CartRepository> =
            Arc::new(PgCartRepository::new(db_pool.clone()));
        let coupon_repo: Arc<dyn rcommerce_core::repository::CouponRepository> =
            Arc::new(PgCouponRepository::new(db_pool.clone()));

        let product_service = ProductService::new(product_repository);
        let customer_service = CustomerService::new(customer_repository);
        let auth_service = AuthService::new(core_config);

        let coupon_service = CouponService::new(coupon_repo.clone(), cart_repo.clone());
        let coupon_service_arc = Arc::new(coupon_service);
        let bundle_service = Arc::new(rcommerce_core::BundleService::new(db.clone()));
        let cart_service = CartService::new(
            cart_repo.clone(),
            coupon_repo.clone(),
            coupon_service_arc.clone(),
        )
        .with_bundle_service(bundle_service.clone())
        .with_database(db.clone());

        let inventory_config = InventoryConfig::default();
        let inventory_service = Arc::new(InventoryService::new(db.clone(), inventory_config));
        let event_dispatcher = OrderEventDispatcher::new();
        let order_service = OrderService::new(
            db.clone(),
            Box::new(StripeGateway::new(
                "sk_test_dummy".to_string(),
                "whsec_dummy".to_string(),
            )),
            inventory_service.as_ref().clone(),
            event_dispatcher,
        );

        let cart_service_arc = Arc::new(cart_service);
        let order_service_arc = Arc::new(order_service);
        let tax_service = Arc::new(rcommerce_core::tax::DefaultTaxService::new(db_pool.clone()));
        let mut shipping_factory = rcommerce_core::shipping::ShippingProviderFactory::new();
        shipping_factory.register(Box::new(
            rcommerce_core::shipping::carriers::ManualProvider::new(),
        ));
        let shipping_factory = Arc::new(shipping_factory);

        let api_key_repository = PostgresApiKeyRepository::new(db_pool.clone());
        let subscription_repository = PostgresSubscriptionRepository::new(db_pool.clone());
        let coupon_service = CouponService::new(coupon_repo, cart_repo);
        let payment_service = PaymentService::new("stripe".to_string());
        let file_upload_service = rcommerce_core::FileUploadService::new_local(
            std::path::PathBuf::from("./test_uploads"),
            "http://localhost:8080/uploads".to_string(),
        )
        .expect("Failed to create file upload service");

        let checkout_config = CheckoutConfig::default();
        let payment_gateway_arc: Arc<dyn rcommerce_core::PaymentGateway> =
            Arc::new(rcommerce_core::payment::gateways::MockPaymentGateway::new());
        let checkout_service = Arc::new(CheckoutService::new(
            cart_service_arc.clone(),
            tax_service.clone(),
            order_service_arc.clone(),
            payment_gateway_arc,
            shipping_factory.clone(),
            checkout_config,
        ));

        let params = AppStateParams::new(
            product_service,
            customer_service,
            auth_service,
            db,
            None,
            api_key_repository,
            subscription_repository,
            coupon_service,
            payment_service,
            file_upload_service,
            cart_service_arc,
            order_service_arc,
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
        );

        let app_state = AppState::new(params).await;

        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .no_proxy()
            .build()?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let server_addr = listener.local_addr()?;
        let app = Router::new()
            .route("/health", get(|| async { "OK" }))
            .nest("/api/v1", api_routes(app_state.clone()))
            .layer(tower_http::trace::TraceLayer::new_for_http())
            .with_state(app_state.clone());

        let server_handle = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                eprintln!("Test server error: {:?}", e);
            }
        });
        sleep(Duration::from_millis(500)).await;
        if server_handle.is_finished() {
            eprintln!("WARNING: Server task finished before test started!");
        }

        Ok(Self {
            app_state,
            db_pool,
            server_addr,
            http_client,
            config,
        })
    }

    async fn run_migrations(pool: &Pool<Postgres>) -> anyhow::Result<()> {
        MIGRATION_DONE
            .get_or_try_init(|| Self::reset_and_migrate(pool))
            .await?;
        Ok(())
    }

    async fn reset_and_migrate(pool: &Pool<Postgres>) -> anyhow::Result<()> {
        let _guard = MIGRATION_LOCK.lock().await;
        let cleanup_sql = r#"
            DO $$
            DECLARE
                r RECORD;
            BEGIN
                FOR r IN (
                    SELECT tablename FROM pg_tables WHERE schemaname = 'public'
                ) LOOP
                    EXECUTE 'DROP TABLE IF EXISTS public.' || quote_ident(r.tablename) || ' CASCADE';
                END LOOP;
                FOR r IN (
                    SELECT typname FROM pg_type t JOIN pg_namespace n ON t.typnamespace = n.oid
                    WHERE n.nspname = 'public' AND t.typtype = 'e'
                ) LOOP
                    EXECUTE 'DROP TYPE IF EXISTS public.' || quote_ident(r.typname) || ' CASCADE';
                END LOOP;
                FOR r IN (
                    SELECT proname, pg_get_function_identity_arguments(p.oid) as args
                    FROM pg_proc p JOIN pg_namespace n ON p.pronamespace = n.oid
                    WHERE n.nspname = 'public'
                    AND NOT EXISTS (
                        SELECT 1 FROM pg_depend d
                        WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e'
                    )
                ) LOOP
                    EXECUTE 'DROP FUNCTION IF EXISTS public.' || quote_ident(r.proname) || '(' || r.args || ') CASCADE';
                END LOOP;
            END $$;
        "#;
        sqlx::query(cleanup_sql)
            .execute(pool)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to reset test schema: {e}"))?;
        rcommerce_core::Migrator::new(pool.clone())
            .migrate()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to run migrations: {}", e))?;
        Ok(())
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.server_addr)
    }

    /// Create a customer with a verified email; returns (customer, password)
    pub async fn create_test_customer(&self) -> anyhow::Result<(Customer, String)> {
        self.create_named_customer("Test", "Customer").await
    }

    /// Create a customer with explicit first/last name (author-name tests)
    pub async fn create_named_customer(
        &self,
        first_name: &str,
        last_name: &str,
    ) -> anyhow::Result<(Customer, String)> {
        let password = format!(
            "TestPass{}!",
            Uuid::new_v4().to_string()[..8].to_uppercase()
        );
        let email = format!("test_{}@example.com", Uuid::new_v4());
        let request = CreateCustomerRequest {
            email: email.clone(),
            first_name: first_name.to_string(),
            last_name: last_name.to_string(),
            phone: None,
            accepts_marketing: false,
            currency: Currency::USD,
        };
        let password_hash = self.app_state.auth_service.hash_password(&password)?;
        let mut customer = self
            .app_state
            .customer_service
            .create_customer_with_password(request, password_hash)
            .await?;
        self.app_state
            .customer_service
            .update_email_verified(customer.id, true)
            .await?;
        customer.email_verified = true;
        Ok((customer, password))
    }

    /// Create an admin account and return its access token
    pub async fn admin_token(&self) -> anyhow::Result<String> {
        let (customer, password) = self.create_test_customer().await?;
        sqlx::query("UPDATE customers SET role = 'admin' WHERE id = $1")
            .bind(customer.id)
            .execute(&self.db_pool)
            .await?;
        self.login(&customer.email, &password).await
    }

    pub async fn login(&self, email: &str, password: &str) -> anyhow::Result<String> {
        let response = self
            .http_client
            .post(format!("{}/api/v1/auth/login", self.base_url()))
            .json(&serde_json::json!({"email": email, "password": password}))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(anyhow::anyhow!("Login failed: {}", response.status()));
        }
        let body: serde_json::Value = response.json().await?;
        Ok(body["access_token"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("No access token in response"))?
            .to_string())
    }

    /// Create a simple product; returns product id
    pub async fn create_test_product(&self, title: &str) -> anyhow::Result<Uuid> {
        let product_id = Uuid::new_v4();
        let slug = format!("test-product-{}", Uuid::new_v4());
        sqlx::query(
            r#"
            INSERT INTO products (
                id, title, slug, product_type, price, currency,
                inventory_quantity, inventory_policy, inventory_management,
                requires_shipping, is_active, is_featured,
                created_at, updated_at
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, NOW(), NOW())
            "#,
        )
        .bind(product_id)
        .bind(title)
        .bind(&slug)
        .bind(ProductType::Simple)
        .bind(Decimal::new(2500, 2))
        .bind(Currency::USD)
        .bind(0)
        .bind(InventoryPolicy::Deny)
        .bind(true)
        .bind(true)
        .bind(true)
        .bind(false)
        .execute(&self.db_pool)
        .await?;
        Ok(product_id)
    }

    /// Create an order with one item for the customer, with the given
    /// payment/fulfillment statuses; returns the order id
    pub async fn create_order(
        &self,
        customer: &Customer,
        product_id: Uuid,
        payment_status: &str,
        fulfillment_status: &str,
    ) -> anyhow::Result<Uuid> {
        self.create_order_full(
            Some(customer),
            product_id,
            "completed",
            payment_status,
            fulfillment_status,
        )
        .await
    }

    /// Create an order with full control over its statuses; `None` customer
    /// makes a guest order (no account attached)
    pub async fn create_order_full(
        &self,
        customer: Option<&Customer>,
        product_id: Uuid,
        order_status: &str,
        payment_status: &str,
        fulfillment_status: &str,
    ) -> anyhow::Result<Uuid> {
        let order_id = Uuid::new_v4();
        let email = customer
            .map(|c| c.email.clone())
            .unwrap_or_else(|| format!("guest_{}@example.com", Uuid::new_v4()));
        sqlx::query(
            r#"
            INSERT INTO orders (
                id, order_number, customer_id, customer_email, currency, status,
                payment_status, fulfillment_status, draft, created_at, updated_at
            ) VALUES ($1, $2, $3, $4, 'USD', $5::order_status, $6::payment_status,
                      $7::fulfillment_status, false, NOW(), NOW())
            "#,
        )
        .bind(order_id)
        .bind(format!("T-{}", Uuid::new_v4()))
        .bind(customer.map(|c| c.id))
        .bind(&email)
        .bind(order_status)
        .bind(payment_status)
        .bind(fulfillment_status)
        .execute(&self.db_pool)
        .await?;

        sqlx::query(
            r#"
            INSERT INTO order_items (
                id, order_id, product_id, title, quantity, price, total,
                created_at, updated_at
            ) VALUES ($1, $2, $3, $4, 1, 25.00, 25.00, NOW(), NOW())
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(order_id)
        .bind(product_id)
        .bind("Test product")
        .execute(&self.db_pool)
        .await?;

        Ok(order_id)
    }

    /// POST a review as the bearer token owner; returns (status, body)
    pub async fn post_review(
        &self,
        product_id: Uuid,
        order_id: Uuid,
        token: Option<&str>,
        rating: i32,
        content: &str,
    ) -> anyhow::Result<(u16, serde_json::Value)> {
        let mut req = self
            .http_client
            .post(format!(
                "{}/api/v1/products/{}/reviews",
                self.base_url(),
                product_id
            ))
            .json(&serde_json::json!({
                "order_id": order_id,
                "rating": rating,
                "content": content,
            }));
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        let response = req.send().await?;
        let status = response.status().as_u16();
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        Ok((status, body))
    }

    /// GET the caller's reviewable orders for a product (id, order number,
    /// created_at — what the storefront's order picker shows)
    pub async fn get_reviewable_orders(
        &self,
        product_id: Uuid,
        token: &str,
    ) -> anyhow::Result<Vec<(Uuid, String)>> {
        let response = self
            .http_client
            .get(format!(
                "{}/api/v1/products/{}/reviewable-orders",
                self.base_url(),
                product_id
            ))
            .bearer_auth(token)
            .send()
            .await?;
        let body: serde_json::Value = response.json().await?;
        Ok(body["orders"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| {
                        let id = Uuid::parse_str(v["id"].as_str()?).ok()?;
                        let number = v["order_number"].as_str()?.to_string();
                        Some((id, number))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// GET the public review listing for a product
    pub async fn get_reviews(&self, product_id: Uuid) -> anyhow::Result<serde_json::Value> {
        let response = self
            .http_client
            .get(format!(
                "{}/api/v1/products/{}/reviews",
                self.base_url(),
                product_id
            ))
            .send()
            .await?;
        Ok(response.json().await?)
    }

    /// Admin approve/reject a review; returns (status, body)
    pub async fn admin_moderate(
        &self,
        product_id: Uuid,
        review_id: Uuid,
        action: &str,
        token: &str,
    ) -> anyhow::Result<(u16, serde_json::Value)> {
        let response = self
            .http_client
            .post(format!(
                "{}/api/v1/admin/products/{}/reviews/{}/{}",
                self.base_url(),
                product_id,
                review_id,
                action
            ))
            .bearer_auth(token)
            .send()
            .await?;
        let status = response.status().as_u16();
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        Ok((status, body))
    }
}

/// Fixture bundle: app + customer (+token) + product + eligible order
struct Fixture {
    customer_token: String,
    product_id: Uuid,
    order_id: Uuid,
}

async fn eligible_fixture(app: &TestApp) -> anyhow::Result<Fixture> {
    let (customer, password) = app.create_test_customer().await?;
    let token = app.login(&customer.email, &password).await?;
    let product_id = app.create_test_product("Reviewable product").await?;
    let order_id = app
        .create_order(&customer, product_id, "paid", "delivered")
        .await?;
    Ok(Fixture {
        customer_token: token,
        product_id,
        order_id,
    })
}

#[tokio::test]
async fn logged_out_visitor_refused() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let product_id = app.create_test_product("P").await?;
    let (status, _) = app
        .post_review(product_id, Uuid::new_v4(), None, 5, "no token")
        .await?;
    assert_eq!(status, 401, "logged-out visitor must get 401");
    Ok(())
}

#[tokio::test]
async fn non_buyer_refused() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, password) = app.create_test_customer().await?;
    let token = app.login(&customer.email, &password).await?;
    let product_id = app.create_test_product("P").await?;
    // An order id that does not exist: same 404 shape as a foreign order
    let (status, _) = app
        .post_review(product_id, Uuid::new_v4(), Some(&token), 5, "never bought")
        .await?;
    assert_eq!(status, 404, "no such order must be refused with 404");
    Ok(())
}

#[tokio::test]
async fn buyer_of_other_product_refused() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, password) = app.create_test_customer().await?;
    let token = app.login(&customer.email, &password).await?;
    let product_a = app.create_test_product("A").await?;
    let product_b = app.create_test_product("B").await?;
    // Eligible order for product B; review attempted on product A
    let order_id = app
        .create_order(&customer, product_b, "paid", "delivered")
        .await?;
    let (status, _) = app
        .post_review(product_a, order_id, Some(&token), 5, "did not buy this")
        .await?;
    assert_eq!(status, 403, "order without the product must get 403");
    Ok(())
}

#[tokio::test]
async fn unpaid_order_refused() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, password) = app.create_test_customer().await?;
    let token = app.login(&customer.email, &password).await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order(&customer, product_id, "pending", "delivered")
        .await?;
    let (status, _) = app
        .post_review(product_id, order_id, Some(&token), 5, "unpaid order")
        .await?;
    assert_eq!(status, 403, "unpaid order must get 403");
    Ok(())
}

#[tokio::test]
async fn undelivered_order_refused() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, password) = app.create_test_customer().await?;
    let token = app.login(&customer.email, &password).await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order(&customer, product_id, "paid", "pending")
        .await?;
    let (status, _) = app
        .post_review(product_id, order_id, Some(&token), 5, "not delivered")
        .await?;
    assert_eq!(status, 403, "undelivered order must get 403");
    Ok(())
}

#[tokio::test]
async fn paid_delivered_buyer_succeeds_once_and_is_held() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let fx = eligible_fixture(&app).await?;

    let (status, body) = app
        .post_review(
            fx.product_id,
            fx.order_id,
            Some(&fx.customer_token),
            4,
            "solid deck",
        )
        .await?;
    assert_eq!(status, 200, "eligible review must succeed: {body}");
    assert_eq!(
        body["review"]["status"].as_str(),
        Some("pending"),
        "new review must be held for moderation"
    );

    // Held review is not visible publicly
    let listing = app.get_reviews(fx.product_id).await?;
    assert_eq!(listing["total_reviews"].as_i64(), Some(0));
    Ok(())
}

#[tokio::test]
async fn second_review_on_same_order_refused() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let fx = eligible_fixture(&app).await?;
    let (status, _) = app
        .post_review(
            fx.product_id,
            fx.order_id,
            Some(&fx.customer_token),
            4,
            "first",
        )
        .await?;
    assert_eq!(status, 200);
    let (status, body) = app
        .post_review(
            fx.product_id,
            fx.order_id,
            Some(&fx.customer_token),
            5,
            "second",
        )
        .await?;
    assert_eq!(
        status, 400,
        "second review on the same order must get 400: {body}"
    );
    Ok(())
}

#[tokio::test]
async fn markup_in_author_name_is_plain_text() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let evil = "<script>alert(1)</script>";
    let (customer, password) = app.create_named_customer(evil, "").await?;
    let token = app.login(&customer.email, &password).await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order(&customer, product_id, "paid", "delivered")
        .await?;
    let admin = app.admin_token().await?;

    let (status, body) = app
        .post_review(product_id, order_id, Some(&token), 5, "name test")
        .await?;
    assert_eq!(status, 200);
    assert_eq!(
        body["review"]["author_name"].as_str(),
        Some(evil),
        "author name must be stored verbatim as text"
    );

    // Approve and confirm the public listing returns the same plain text
    let review_id = Uuid::parse_str(body["review"]["id"].as_str().unwrap())?;
    let (status, _) = app
        .admin_moderate(product_id, review_id, "approve", &admin)
        .await?;
    assert_eq!(status, 200);
    let listing = app.get_reviews(product_id).await?;
    assert_eq!(listing["reviews"][0]["author_name"].as_str(), Some(evil));
    Ok(())
}

#[tokio::test]
async fn admin_approve_makes_visible_reject_keeps_hidden() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let fx = eligible_fixture(&app).await?;
    let admin = app.admin_token().await?;

    let (status, body) = app
        .post_review(
            fx.product_id,
            fx.order_id,
            Some(&fx.customer_token),
            5,
            "moderate me",
        )
        .await?;
    assert_eq!(status, 200);
    let review_id = Uuid::parse_str(body["review"]["id"].as_str().unwrap())?;

    // Not visible before approval
    let listing = app.get_reviews(fx.product_id).await?;
    assert_eq!(listing["total_reviews"].as_i64(), Some(0));

    // Approve -> visible
    let (status, body) = app
        .admin_moderate(fx.product_id, review_id, "approve", &admin)
        .await?;
    assert_eq!(status, 200);
    assert_eq!(body["review"]["status"].as_str(), Some("approved"));
    let listing = app.get_reviews(fx.product_id).await?;
    assert_eq!(listing["total_reviews"].as_i64(), Some(1));

    // Reject -> hidden again
    let (status, body) = app
        .admin_moderate(fx.product_id, review_id, "reject", &admin)
        .await?;
    assert_eq!(status, 200);
    assert_eq!(body["review"]["status"].as_str(), Some("rejected"));
    let listing = app.get_reviews(fx.product_id).await?;
    assert_eq!(listing["total_reviews"].as_i64(), Some(0));

    // A plain customer token must not reach the admin endpoints
    let (status, _) = app
        .admin_moderate(fx.product_id, review_id, "approve", &fx.customer_token)
        .await?;
    assert!(
        status == 401 || status == 403,
        "non-admin must be refused, got {status}"
    );
    Ok(())
}

/// The public listing must carry only the public shape: no customer_id,
/// no order_id, no status.
#[tokio::test]
async fn public_listing_shape_has_no_ids() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let fx = eligible_fixture(&app).await?;
    let admin = app.admin_token().await?;

    let (status, body) = app
        .post_review(
            fx.product_id,
            fx.order_id,
            Some(&fx.customer_token),
            5,
            "shape",
        )
        .await?;
    assert_eq!(status, 200);
    let review_id = Uuid::parse_str(body["review"]["id"].as_str().unwrap())?;
    let (status, _) = app
        .admin_moderate(fx.product_id, review_id, "approve", &admin)
        .await?;
    assert_eq!(status, 200);

    let listing = app.get_reviews(fx.product_id).await?;
    let review = &listing["reviews"][0];
    let object = review.as_object().expect("review is an object");
    let mut keys: Vec<&str> = object.keys().map(|k| k.as_str()).collect();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "author_name",
            "content",
            "created_at",
            "id",
            "rating",
            "title"
        ],
        "public review shape must be exactly the public fields"
    );
    Ok(())
}

/// A customer with no usable name is labelled neutrally, never by email.
#[tokio::test]
async fn nameless_customer_labelled_verified_buyer() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    // Whitespace-only names pass the account minimum but trim to nothing
    let (customer, password) = app.create_named_customer(" ", " ").await?;
    let token = app.login(&customer.email, &password).await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order(&customer, product_id, "paid", "delivered")
        .await?;

    let (status, body) = app
        .post_review(product_id, order_id, Some(&token), 5, "anon")
        .await?;
    assert_eq!(status, 200);
    assert_eq!(
        body["review"]["author_name"].as_str(),
        Some("Verified buyer"),
        "nameless customer must get the neutral label, not their email"
    );
    assert!(!body["review"]["author_name"]
        .as_str()
        .unwrap()
        .contains('@'));
    Ok(())
}

/// The surname is abbreviated to its initial in the public display name.
#[tokio::test]
async fn surname_abbreviated_to_initial() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, password) = app.create_named_customer("Ada", "Lovelace").await?;
    let token = app.login(&customer.email, &password).await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order(&customer, product_id, "paid", "delivered")
        .await?;

    let (status, body) = app
        .post_review(product_id, order_id, Some(&token), 5, "initials")
        .await?;
    assert_eq!(status, 200);
    assert_eq!(body["review"]["author_name"].as_str(), Some("Ada L."));
    Ok(())
}

/// Content over the 5,000-character maximum is refused with 400.
#[tokio::test]
async fn oversized_content_refused() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let fx = eligible_fixture(&app).await?;
    let long = "x".repeat(5001);
    let (status, _) = app
        .post_review(
            fx.product_id,
            fx.order_id,
            Some(&fx.customer_token),
            5,
            &long,
        )
        .await?;
    assert_eq!(status, 400, "oversized content must be refused with 400");
    Ok(())
}

/// A submission racing the pre-check lands on the unique index; the API must
/// answer with the same 400 refusal, not a 500.
#[tokio::test]
async fn racing_duplicate_maps_to_400() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let fx = eligible_fixture(&app).await?;

    // Simulate the race winner: a row already exists for (product, order)
    sqlx::query(
        r#"
        INSERT INTO product_reviews (
            id, product_id, customer_id, order_id, author_name, rating,
            content, status, created_at, updated_at
        ) VALUES ($1, $2, NULL, $3, 'Racer', 5, 'won the race', 'pending', NOW(), NOW())
        "#,
    )
    .bind(Uuid::new_v4())
    .bind(fx.product_id)
    .bind(fx.order_id)
    .execute(&app.db_pool)
    .await?;

    // The pre-check would refuse a second POST for this pair, so drive the
    // INSERT path directly: this is what the loser of the race hits.
    let repo = rcommerce_core::repository::postgres::review_repository::PostgresProductReviewRepository::new(
        app.app_state.db.clone(),
    );
    let err = repo
        .create(
            rcommerce_core::repository::postgres::review_repository::NewProductReview {
                product_id: fx.product_id,
                customer_id: None,
                order_id: Some(fx.order_id),
                author_name: "Loser",
                rating: 5,
                title: None,
                content: "lost the race",
                status: "pending",
            },
        )
        .await
        .expect_err("second insert must fail");
    assert!(
        matches!(err, rcommerce_core::Error::Validation(_)),
        "unique violation must map to a validation error, got: {err:?}"
    );
    Ok(())
}

/// End to end through the real fulfilment route: a confirmed, paid order is
/// marked shipped by an admin, and the buyer can then review it. Nothing
/// live writes 'delivered'; 'shipped' is the state real orders reach.
#[tokio::test]
async fn shipped_order_via_fulfilment_route_is_reviewable() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, password) = app.create_test_customer().await?;
    let token = app.login(&customer.email, &password).await?;
    let admin = app.admin_token().await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order_full(Some(&customer), product_id, "confirmed", "paid", "pending")
        .await?;

    // Admin ships the order through the real fulfilment route
    let response = app
        .http_client
        .post(format!(
            "{}/api/v1/orders/{}/fulfillments",
            app.base_url(),
            order_id
        ))
        .bearer_auth(&admin)
        .json(&serde_json::json!({
            "carrier": "dhl",
            "tracking_number": "TRACK-123",
        }))
        .send()
        .await?;
    assert_eq!(
        response.status().as_u16(),
        201,
        "fulfilment route must ship the order: {}",
        response.text().await.unwrap_or_default()
    );
    let status: String =
        sqlx::query_scalar("SELECT fulfillment_status::text FROM orders WHERE id = $1")
            .bind(order_id)
            .fetch_one(&app.db_pool)
            .await?;
    assert_eq!(status, "shipped");

    // The buyer can now review
    let (status, body) = app
        .post_review(product_id, order_id, Some(&token), 5, "arrived safe")
        .await?;
    assert_eq!(status, 200, "shipped order must be reviewable: {body}");
    Ok(())
}

/// A guest order has no account; whoever posts its id gets the same 404 as
/// a foreign order, and the handler must not panic on the NULL customer_id.
#[tokio::test]
async fn guest_order_refused_404() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, password) = app.create_test_customer().await?;
    let token = app.login(&customer.email, &password).await?;
    let product_id = app.create_test_product("P").await?;
    let guest_order = app
        .create_order_full(None, product_id, "completed", "paid", "shipped")
        .await?;

    let (status, _) = app
        .post_review(product_id, guest_order, Some(&token), 5, "not mine")
        .await?;
    assert_eq!(status, 404, "guest order must get the ownership 404");
    Ok(())
}

/// Another customer's order is refused with the same 404 as an unknown one.
#[tokio::test]
async fn foreign_customer_order_refused() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (buyer, _) = app.create_test_customer().await?;
    let (stranger, password) = app.create_test_customer().await?;
    let stranger_token = app.login(&stranger.email, &password).await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order(&buyer, product_id, "paid", "delivered")
        .await?;

    let (status, _) = app
        .post_review(product_id, order_id, Some(&stranger_token), 5, "not mine")
        .await?;
    assert_eq!(status, 404, "a foreign order must get the ownership 404");
    Ok(())
}

/// A refunded order is no longer a verified purchase.
#[tokio::test]
async fn refunded_order_refused() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, password) = app.create_test_customer().await?;
    let token = app.login(&customer.email, &password).await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order(&customer, product_id, "refunded", "delivered")
        .await?;

    let (status, _) = app
        .post_review(product_id, order_id, Some(&token), 5, "refunded")
        .await?;
    assert_eq!(status, 403, "refunded order must get 403");
    Ok(())
}

/// The reviewable-orders endpoint lists exactly the caller's eligible,
/// not-yet-reviewed orders for the product.
#[tokio::test]
async fn reviewable_orders_endpoint_lists_eligible_only() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, password) = app.create_test_customer().await?;
    let token = app.login(&customer.email, &password).await?;
    let product_id = app.create_test_product("P").await?;

    let eligible = app
        .create_order(&customer, product_id, "paid", "shipped")
        .await?;
    let _unpaid = app
        .create_order(&customer, product_id, "pending", "shipped")
        .await?;
    let _unshipped = app
        .create_order(&customer, product_id, "paid", "pending")
        .await?;
    let other_product = app.create_test_product("Q").await?;
    let _other_product_order = app
        .create_order(&customer, other_product, "paid", "shipped")
        .await?;

    let orders = app.get_reviewable_orders(product_id, &token).await?;
    let ids: Vec<Uuid> = orders.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, vec![eligible], "only the eligible order is listed");
    assert!(
        orders[0].1.starts_with("T-"),
        "the picker needs the order number, got {:?}",
        orders[0].1
    );

    // After reviewing, the order drops off the list
    let (status, _) = app
        .post_review(product_id, eligible, Some(&token), 5, "done")
        .await?;
    assert_eq!(status, 200);
    let orders = app.get_reviewable_orders(product_id, &token).await?;
    assert!(orders.is_empty(), "a reviewed order is no longer listed");
    Ok(())
}

/// The schema default for status is 'pending': a row inserted without an
/// explicit status (a bare SQL insert, an importer path that forgot) is held
/// for moderation, never auto-published.
#[tokio::test]
async fn status_column_defaults_to_pending() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let product_id = app.create_test_product("P").await?;
    let review_id = Uuid::new_v4();
    sqlx::query(
        r#"
        INSERT INTO product_reviews (
            id, product_id, author_name, rating, content, created_at, updated_at
        ) VALUES ($1, $2, 'Bare insert', 4, 'no explicit status', NOW(), NOW())
        "#,
    )
    .bind(review_id)
    .bind(product_id)
    .execute(&app.db_pool)
    .await?;
    let status: String = sqlx::query_scalar("SELECT status FROM product_reviews WHERE id = $1")
        .bind(review_id)
        .fetch_one(&app.db_pool)
        .await?;
    assert_eq!(status, "pending", "schema default must hold reviews");

    // And it is not publicly visible
    let listing = app.get_reviews(product_id).await?;
    assert_eq!(listing["total_reviews"].as_i64(), Some(0));
    Ok(())
}

/// A PARTIALLY refunded shipped order stays reviewable: the payment_status
/// enum has no partial state, so a partial refund leaves the order 'paid'
/// and the gate treats it as a verified purchase. Accepted semantics per
/// the security review — this test says so explicitly. A FULLY refunded
/// order is refused (see refunded_order_refused).
#[tokio::test]
async fn partially_refunded_shipped_order_stays_reviewable() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let fx = eligible_fixture(&app).await?;
    // Record a partial refund against the order; its payment_status stays
    // 'paid' (the refund route only flips it on a full refund)
    let payment_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO payments (id, order_id, amount, gateway, status, created_at, updated_at) VALUES ($1, $2, 25.00, 'mock', 'paid', NOW(), NOW())",
    )
    .bind(payment_id)
    .bind(fx.order_id)
    .execute(&app.db_pool)
    .await?;
    sqlx::query(
        "INSERT INTO refunds (id, payment_id, order_id, amount, status, created_at, updated_at) VALUES ($1, $2, $3, 5.00, 'paid', NOW(), NOW())",
    )
    .bind(Uuid::new_v4())
    .bind(payment_id)
    .bind(fx.order_id)
    .execute(&app.db_pool)
    .await?;

    let (status, body) = app
        .post_review(
            fx.product_id,
            fx.order_id,
            Some(&fx.customer_token),
            4,
            "kept most of it",
        )
        .await?;
    assert_eq!(
        status, 200,
        "a partially refunded shipped order stays reviewable: {body}"
    );
    Ok(())
}

#[tokio::test]
async fn sixth_submission_in_an_hour_is_rate_limited() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, password) = app.create_test_customer().await?;
    let token = app.login(&customer.email, &password).await?;
    let product_id = app.create_test_product("P").await?;

    // Five separate eligible orders -> five accepted reviews
    for i in 0..5 {
        let order_id = app
            .create_order(&customer, product_id, "paid", "delivered")
            .await?;
        let (status, body) = app
            .post_review(
                product_id,
                order_id,
                Some(&token),
                5,
                &format!("review {i}"),
            )
            .await?;
        assert_eq!(status, 200, "submission {} must succeed: {body}", i + 1);
    }

    // Sixth -> 429
    let order_id = app
        .create_order(&customer, product_id, "paid", "delivered")
        .await?;
    let (status, body) = app
        .post_review(product_id, order_id, Some(&token), 5, "one too many")
        .await?;
    assert_eq!(status, 429, "sixth submission must be rate-limited: {body}");
    Ok(())
}
