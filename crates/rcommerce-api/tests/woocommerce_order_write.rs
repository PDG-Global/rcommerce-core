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

//! WooCommerce order-write security tests (items 1+2), plus the read-side
//! status-label pin (#137 item 1, Woo site): an on-hold order must report
//! "on-hold" to Woo clients on both the single-order and list surfaces.
//!
//! The `/wp-json/wc/v3/orders/:id` write path must require an orders-write
//! scope, must not let a customer key touch another customer's order, must
//! refuse cancel/refund (those go through the dedicated flows), and must
//! enforce the order-status transition table. A resource-scoped admin
//! (`products:admin`) must not pass a full-admin ownership bypass.
//!
//! Run with: cargo test --test woocommerce_order_write -- --test-threads=1
//! Requires PostgreSQL + TEST_DATABASE_URL (or the default).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

static MIGRATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
        // The WooCommerce compat layer mounts in run(), not api_routes();
        // mount it here the same way
        let app = Router::new()
            .route("/health", get(|| async { "OK" }))
            .nest("/api/v1", api_routes(app_state.clone()));
        let app = rcommerce_api::routes::woocommerce::mount_wc_compat(
            app,
            Arc::new(PostgresApiKeyRepository::new(db_pool.clone())),
        );
        let app = app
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

    /// GET the caller's reviewable orders for a product
    pub async fn get_reviewable_orders(
        &self,
        product_id: Uuid,
        token: &str,
    ) -> anyhow::Result<Vec<Uuid>> {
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
        Ok(body["order_ids"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .filter_map(|v| Uuid::parse_str(v).ok())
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

use sha2::{Digest, Sha256};

impl TestApp {
    /// Create an API key with the given scopes, optionally bound to a
    /// customer; returns the full key ("prefix.secret") for the
    /// Authorization header
    pub async fn create_api_key(
        &self,
        customer_id: Option<Uuid>,
        scopes: &[&str],
    ) -> anyhow::Result<(String, String)> {
        use rcommerce_core::repository::api_key_repository::{
            ApiKeyRepository, CreateApiKeyRequest,
        };
        let prefix = format!("rk_{}", &Uuid::new_v4().to_string()[..8]);
        let secret = Uuid::new_v4().to_string();
        let full_key = format!("{}.{}", prefix, secret);
        let hash = hex::encode(Sha256::digest(full_key.as_bytes()));
        let repo = rcommerce_core::repository::PostgresApiKeyRepository::new(self.db_pool.clone());
        repo.create(CreateApiKeyRequest {
            customer_id,
            key_prefix: prefix.clone(),
            key_hash: hash,
            name: "test key".to_string(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            expires_at: None,
            rate_limit_per_minute: None,
        })
        .await?;
        let _ = full_key;
        Ok((prefix, secret))
    }

    /// PUT a WooCommerce order status update with an API key
    pub async fn wc_update_order_status(
        &self,
        order_id: Uuid,
        key: &(String, String),
        status: &str,
    ) -> anyhow::Result<(u16, serde_json::Value)> {
        let response = self
            .http_client
            .put(format!(
                "{}/wp-json/wc/v3/orders/{}",
                self.base_url(),
                order_id
            ))
            // WooCommerce consumer credentials: ck_<prefix> / cs_<secret>
            // as HTTP Basic, the way the ERP sends them
            .basic_auth(format!("ck_{}", key.0), Some(format!("cs_{}", key.1)))
            .json(&serde_json::json!({ "status": status }))
            .send()
            .await?;
        let status_code = response.status().as_u16();
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        Ok((status_code, body))
    }

    /// GET a WooCommerce order with an API key (read-side status-label pin)
    pub async fn wc_get_order(
        &self,
        order_id: Uuid,
        key: &(String, String),
    ) -> anyhow::Result<(u16, serde_json::Value)> {
        let response = self
            .http_client
            .get(format!(
                "{}/wp-json/wc/v3/orders/{}",
                self.base_url(),
                order_id
            ))
            .basic_auth(format!("ck_{}", key.0), Some(format!("cs_{}", key.1)))
            .send()
            .await?;
        let status_code = response.status().as_u16();
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        Ok((status_code, body))
    }

    /// The WooCommerce integer id the tracking routes take
    pub async fn wc_order_int(&self, order_id: Uuid) -> anyhow::Result<i64> {
        let n: i64 = sqlx::query_scalar(
            "SELECT abs(('x' || encode(substring(uuid_send(id) from 1 for 8), 'hex'))::bit(64)::bigint) FROM orders WHERE id = $1",
        )
        .bind(order_id)
        .fetch_one(&self.db_pool)
        .await?;
        Ok(n)
    }

    /// Current fulfillment status straight from the DB
    pub async fn fulfillment_status(&self, order_id: Uuid) -> anyhow::Result<Option<String>> {
        let s: Option<String> =
            sqlx::query_scalar("SELECT fulfillment_status::text FROM orders WHERE id = $1")
                .bind(order_id)
                .fetch_one(&self.db_pool)
                .await?;
        Ok(s)
    }

    /// POST a shipment tracking (Woo Shipment Tracking plugin shape)
    pub async fn wc_create_tracking(
        &self,
        wc_order_int: i64,
        key: &(String, String),
    ) -> anyhow::Result<(u16, serde_json::Value)> {
        let response = self
            .http_client
            .post(format!(
                "{}/wp-json/wc/v3/orders/{}/shipment-trackings",
                self.base_url(),
                wc_order_int
            ))
            .basic_auth(format!("ck_{}", key.0), Some(format!("cs_{}", key.1)))
            .json(&serde_json::json!({
                "tracking_number": "1Z-TEST-1",
                "tracking_provider": "DHL",
                "tracking_link": "https://tracking.example/1Z-TEST-1",
            }))
            .send()
            .await?;
        let status = response.status().as_u16();
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        Ok((status, body))
    }

    /// POST an order note
    pub async fn wc_create_note(
        &self,
        order_id: Uuid,
        key: &(String, String),
        note: &str,
    ) -> anyhow::Result<u16> {
        let response = self
            .http_client
            .post(format!(
                "{}/wp-json/wc/v3/orders/{}/notes",
                self.base_url(),
                order_id
            ))
            .basic_auth(format!("ck_{}", key.0), Some(format!("cs_{}", key.1)))
            .json(&serde_json::json!({ "note": note }))
            .send()
            .await?;
        Ok(response.status().as_u16())
    }

    /// Current order status straight from the DB
    pub async fn order_status(&self, order_id: Uuid) -> anyhow::Result<String> {
        let status: String = sqlx::query_scalar("SELECT status::text FROM orders WHERE id = $1")
            .bind(order_id)
            .fetch_one(&self.db_pool)
            .await?;
        Ok(status)
    }

    /// Seed an inventory level + a COMMITTED reservation for an order's product,
    /// the way checkout + successful payment leave them: available already
    /// decremented at commit, reserved holding the claim. Returns
    /// (reservation_id, location_id). The level starts with available 100 and
    /// reserved = quantity.
    pub async fn seed_committed_reservation(
        &self,
        order_id: Uuid,
        product_id: Uuid,
        quantity: i32,
    ) -> anyhow::Result<(Uuid, Uuid)> {
        let location_id = Uuid::new_v4();
        let tag = &location_id.to_string()[..8];
        sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, $2, $3)")
            .bind(location_id)
            .bind(format!("Loc {tag}"))
            .bind(format!("L{tag}"))
            .execute(&self.db_pool)
            .await?;
        sqlx::query(
            "INSERT INTO inventory_levels (product_id, variant_id, location_id, available_quantity, reserved_quantity) \
             VALUES ($1, NULL, $2, 100, $3)",
        )
        .bind(product_id)
        .bind(location_id)
        .bind(quantity)
        .execute(&self.db_pool)
        .await?;
        let reservation_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO stock_reservations (id, product_id, variant_id, location_id, order_id, quantity, status, expires_at) \
             VALUES ($1, $2, NULL, $3, $4, $5, 'committed', NOW() + INTERVAL '1 day')",
        )
        .bind(reservation_id)
        .bind(product_id)
        .bind(location_id)
        .bind(order_id)
        .bind(quantity)
        .execute(&self.db_pool)
        .await?;
        Ok((reservation_id, location_id))
    }

    /// Reservation status straight from the DB
    pub async fn reservation_status(&self, reservation_id: Uuid) -> anyhow::Result<String> {
        let s: String =
            sqlx::query_scalar("SELECT status::text FROM stock_reservations WHERE id = $1")
                .bind(reservation_id)
                .fetch_one(&self.db_pool)
                .await?;
        Ok(s)
    }

    /// reserved_quantity for a product's no-variant level at a location
    pub async fn reserved_quantity(
        &self,
        product_id: Uuid,
        location_id: Uuid,
    ) -> anyhow::Result<i32> {
        let q: i32 = sqlx::query_scalar(
            "SELECT reserved_quantity FROM inventory_levels \
             WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL",
        )
        .bind(product_id)
        .bind(location_id)
        .fetch_one(&self.db_pool)
        .await?;
        Ok(q)
    }

    /// available_quantity for a product's no-variant level at a location
    pub async fn available_quantity(
        &self,
        product_id: Uuid,
        location_id: Uuid,
    ) -> anyhow::Result<i32> {
        let q: i32 = sqlx::query_scalar(
            "SELECT available_quantity FROM inventory_levels \
             WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL",
        )
        .bind(product_id)
        .bind(location_id)
        .fetch_one(&self.db_pool)
        .await?;
        Ok(q)
    }
}

/// A paid order being prepared (rcommerce 'confirmed' = Woo 'processing')
async fn confirmed_order(
    app: &TestApp,
    customer: &rcommerce_core::models::Customer,
) -> anyhow::Result<(Uuid, Uuid)> {
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order_full(Some(customer), product_id, "confirmed", "paid", "pending")
        .await?;
    Ok((order_id, product_id))
}

#[tokio::test]
async fn read_only_key_cannot_write() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let (order_id, _) = confirmed_order(&app, &customer).await?;
    let key = app.create_api_key(None, &["orders:read"]).await?;

    let (status, _) = app
        .wc_update_order_status(order_id, &key, "completed")
        .await?;
    assert_eq!(status, 403, "a read-only key must not write order status");
    assert_eq!(app.order_status(order_id).await?, "confirmed");
    Ok(())
}

#[tokio::test]
async fn customer_key_cannot_write_orders_at_all() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (owner, _) = app.create_test_customer().await?;
    let (stranger, _) = app.create_test_customer().await?;
    let (order_id, _) = confirmed_order(&app, &owner).await?;

    // Another customer's order
    let strangers_key = app
        .create_api_key(Some(stranger.id), &["orders:read", "orders:write"])
        .await?;
    let (status, _) = app
        .wc_update_order_status(order_id, &strangers_key, "completed")
        .await?;
    assert_eq!(status, 403, "a customer key must not write another's order");
    assert_eq!(app.order_status(order_id).await?, "confirmed");

    // Not even its own: status changes come only from store-level keys
    let own_key = app
        .create_api_key(Some(owner.id), &["orders:read", "orders:write"])
        .await?;
    let (status, _) = app
        .wc_update_order_status(order_id, &own_key, "completed")
        .await?;
    assert_eq!(
        status, 403,
        "a customer key must not write even its own order"
    );
    assert_eq!(
        app.order_status(order_id).await?,
        "confirmed",
        "and the refused write must not have landed"
    );
    Ok(())
}

#[tokio::test]
async fn products_admin_is_not_an_order_admin() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (owner, _) = app.create_test_customer().await?;
    let (order_id, _) = confirmed_order(&app, &owner).await?;
    // A resource-scoped admin used to pass is_admin() and bypass ownership;
    // a store-level products:admin key without orders:write must not write
    let key = app.create_api_key(None, &["products:admin"]).await?;

    let (status, _) = app
        .wc_update_order_status(order_id, &key, "completed")
        .await?;
    assert_eq!(status, 403, "a resource admin must not write orders");
    assert_eq!(
        app.order_status(order_id).await?,
        "confirmed",
        "and the refused write must not have landed"
    );
    Ok(())
}

#[tokio::test]
async fn cancel_and_refund_are_refused() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let (order_id, _) = confirmed_order(&app, &customer).await?;
    let key = app.create_api_key(None, &["admin"]).await?;

    for target in ["cancelled", "refunded"] {
        let (status, body) = app.wc_update_order_status(order_id, &key, target).await?;
        assert_eq!(status, 400, "{target} must be refused: {body}");
        assert_eq!(app.order_status(order_id).await?, "confirmed");
    }
    Ok(())
}

#[tokio::test]
async fn pending_cannot_jump_to_completed() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order_full(Some(&customer), product_id, "pending", "pending", "pending")
        .await?;
    let key = app.create_api_key(None, &["admin"]).await?;

    let (status, _) = app
        .wc_update_order_status(order_id, &key, "completed")
        .await?;
    assert_eq!(status, 400, "pending -> completed must be refused");
    assert_eq!(app.order_status(order_id).await?, "pending");
    Ok(())
}

#[tokio::test]
async fn unpaid_order_cannot_move_forward() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order_full(Some(&customer), product_id, "pending", "pending", "pending")
        .await?;
    let key = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;

    // Step 1 of the two-call incident shape: pending --processing--> confirmed
    let (status, body) = app
        .wc_update_order_status(order_id, &key, "processing")
        .await?;
    assert_eq!(status, 400, "an unpaid order must not move forward: {body}");
    assert_eq!(
        app.order_status(order_id).await?,
        "pending",
        "and the refused write must not have landed"
    );

    // The direct jump stays refused as well
    let (status, _) = app
        .wc_update_order_status(order_id, &key, "completed")
        .await?;
    assert_eq!(status, 400);
    assert_eq!(app.order_status(order_id).await?, "pending");

    // But holding an unpaid order is fine (the ERP may park it)
    let (status, body) = app
        .wc_update_order_status(order_id, &key, "on-hold")
        .await?;
    assert_eq!(status, 200, "pending -> on-hold is allowed unpaid: {body}");
    Ok(())
}

#[tokio::test]
async fn terminal_order_accepts_no_change() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order_full(
            Some(&customer),
            product_id,
            "completed",
            "paid",
            "delivered",
        )
        .await?;
    let key = app.create_api_key(None, &["admin"]).await?;

    let (status, _) = app
        .wc_update_order_status(order_id, &key, "pending")
        .await?;
    assert_eq!(status, 400, "a terminal order must not move");
    assert_eq!(app.order_status(order_id).await?, "completed");
    Ok(())
}

#[tokio::test]
async fn erp_chain_works() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order_full(Some(&customer), product_id, "pending", "paid", "pending")
        .await?;

    // ERP key: exactly what the integration needs, nothing more
    let erp = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;
    let (status, body) = app
        .wc_update_order_status(order_id, &erp, "processing")
        .await?;
    assert_eq!(status, 200, "pending -> processing must work: {body}");
    assert_eq!(app.order_status(order_id).await?, "confirmed");

    let (status, body) = app
        .wc_update_order_status(order_id, &erp, "completed")
        .await?;
    assert_eq!(status, 200, "processing -> completed must work: {body}");
    assert_eq!(app.order_status(order_id).await?, "completed");

    // Idempotent re-send stays a 200 no-op
    let (status, _) = app
        .wc_update_order_status(order_id, &erp, "completed")
        .await?;
    assert_eq!(status, 200, "re-sending the current status must be a no-op");
    Ok(())
}

#[tokio::test]
async fn exports_key_cannot_push_tracking_or_notes() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let (order_id, _) = confirmed_order(&app, &customer).await?;
    let wc_int = app.wc_order_int(order_id).await?;
    // A read-only accounting key, even with exports:read, must not flip an
    // order to shipped or annotate it
    let key = app.create_api_key(None, &["exports:read"]).await?;

    let (status, _) = app.wc_create_tracking(wc_int, &key).await?;
    assert_eq!(status, 403, "an exports key must not push tracking");
    assert_eq!(
        app.fulfillment_status(order_id).await?.as_deref(),
        Some("pending")
    );

    let status = app.wc_create_note(order_id, &key, "hello").await?;
    assert_eq!(status, 403, "an exports key must not add notes");
    Ok(())
}

#[tokio::test]
async fn customer_key_cannot_push_tracking_or_notes() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let (order_id, _) = confirmed_order(&app, &customer).await?;
    let wc_int = app.wc_order_int(order_id).await?;
    let key = app
        .create_api_key(Some(customer.id), &["orders:read", "orders:write"])
        .await?;

    let (status, _) = app.wc_create_tracking(wc_int, &key).await?;
    assert_eq!(status, 403, "a customer key must not push tracking");
    assert_eq!(
        app.fulfillment_status(order_id).await?.as_deref(),
        Some("pending")
    );

    let status = app.wc_create_note(order_id, &key, "hello").await?;
    assert_eq!(status, 403, "a customer key must not add notes");
    Ok(())
}

#[tokio::test]
async fn erp_key_pushes_tracking_and_order_ships() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let (order_id, _) = confirmed_order(&app, &customer).await?;
    let wc_int = app.wc_order_int(order_id).await?;
    let erp = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;

    let (status, body) = app.wc_create_tracking(wc_int, &erp).await?;
    assert!(
        status == 200 || status == 201,
        "ERP tracking push must work: {body}"
    );
    assert_eq!(
        app.fulfillment_status(order_id).await?.as_deref(),
        Some("shipped"),
        "the tracking push marks the order shipped"
    );

    // A repeat push succeeds but does not re-transition (and so does not
    // re-email — the email fires only on the real transition)
    let (status, _) = app.wc_create_tracking(wc_int, &erp).await?;
    assert!(status == 200 || status == 201);
    assert_eq!(
        app.fulfillment_status(order_id).await?.as_deref(),
        Some("shipped")
    );
    Ok(())
}

#[tokio::test]
async fn unknown_status_refused_with_clear_error() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let (order_id, _) = confirmed_order(&app, &customer).await?;
    let key = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;

    let (status, body) = app
        .wc_update_order_status(order_id, &key, "frobnicate")
        .await?;
    assert_eq!(status, 400, "an unknown status must be refused");
    assert_eq!(
        body["code"].as_str(),
        Some("woocommerce_rest_invalid_status"),
        "with the invalid-status code: {body}"
    );
    assert_eq!(
        body["message"].as_str(),
        Some("Invalid order status."),
        "and the clear unknown-status message, not a misleading transition one: {body}"
    );
    assert_eq!(app.order_status(order_id).await?, "confirmed");
    Ok(())
}

#[tokio::test]
async fn delivered_order_is_not_downgraded_to_shipped() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order_full(
            Some(&customer),
            product_id,
            "completed",
            "paid",
            "delivered",
        )
        .await?;
    let key = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;

    // Re-sending completed (idempotent ERP retry) must not drag the
    // fulfilment back to shipped
    let (status, _) = app
        .wc_update_order_status(order_id, &key, "completed")
        .await?;
    assert_eq!(status, 200);
    assert_eq!(
        app.fulfillment_status(order_id).await?.as_deref(),
        Some("delivered"),
        "a delivered order must not be downgraded"
    );
    Ok(())
}

/// GET a Woo path with an API key; returns the status code
async fn wc_get(app: &TestApp, path: &str, key: &(String, String)) -> anyhow::Result<u16> {
    let response = app
        .http_client
        .get(format!("{}/wp-json/wc/v3{}", app.base_url(), path))
        .basic_auth(format!("ck_{}", key.0), Some(format!("cs_{}", key.1)))
        .send()
        .await?;
    Ok(response.status().as_u16())
}

#[tokio::test]
async fn exports_key_cannot_read_orders_or_customers() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let key = app.create_api_key(None, &["exports:read"]).await?;
    assert_eq!(wc_get(&app, "/orders", &key).await?, 403);
    assert_eq!(wc_get(&app, "/customers", &key).await?, 403);
    Ok(())
}

#[tokio::test]
async fn scoped_read_is_enforced_per_resource() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    // products:read reads products but not orders
    let key = app.create_api_key(None, &["products:read"]).await?;
    assert_eq!(wc_get(&app, "/products", &key).await?, 200);
    assert_eq!(wc_get(&app, "/orders", &key).await?, 403);
    Ok(())
}

#[tokio::test]
async fn erp_key_reads_still_work() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let erp = app
        .create_api_key(
            None,
            &[
                "orders:read",
                "orders:write",
                "products:read",
                "customers:read",
            ],
        )
        .await?;
    assert_eq!(wc_get(&app, "/orders", &erp).await?, 200);
    assert_eq!(wc_get(&app, "/customers", &erp).await?, 200);
    assert_eq!(wc_get(&app, "/products", &erp).await?, 200);
    Ok(())
}

#[tokio::test]
async fn system_status_is_operator_only() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let erp = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;
    assert_eq!(wc_get(&app, "/system_status", &erp).await?, 403);
    let admin = app.create_api_key(None, &["admin"]).await?;
    assert_eq!(wc_get(&app, "/system_status", &admin).await?, 200);
    Ok(())
}

#[tokio::test]
async fn customer_key_cannot_read_the_woo_layer() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let key = app
        .create_api_key(Some(customer.id), &["orders:read", "customers:read"])
        .await?;
    assert_eq!(wc_get(&app, "/orders", &key).await?, 403);
    assert_eq!(wc_get(&app, "/customers", &key).await?, 403);
    Ok(())
}

#[tokio::test]
async fn unpaid_order_tracking_push_is_refused() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order_full(Some(&customer), product_id, "pending", "pending", "pending")
        .await?;
    let wc_int = app.wc_order_int(order_id).await?;
    let erp = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;

    let (status, body) = app.wc_create_tracking(wc_int, &erp).await?;
    assert_eq!(
        status, 400,
        "an unpaid order's tracking push is refused: {body}"
    );
    assert_eq!(
        body["code"].as_str(),
        Some("woocommerce_rest_invalid_status")
    );

    // And nothing landed: fulfilment untouched, no tracking row
    assert_eq!(
        app.fulfillment_status(order_id).await?.as_deref(),
        Some("pending")
    );
    let count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM shipment_tracking WHERE order_id = $1")
            .bind(wc_int)
            .fetch_one(&app.db_pool)
            .await?;
    assert_eq!(count.0, 0, "the refused push created no tracking row");
    Ok(())
}

#[tokio::test]
async fn tracking_push_for_an_unknown_order_404s_without_writing() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let erp = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;
    // A numeric id no order maps to
    let (status, body) = app.wc_create_tracking(9_999_999, &erp).await?;
    assert_eq!(status, 404, "an unknown order id is a 404: {body}");
    assert_eq!(body["code"].as_str(), Some("woocommerce_rest_invalid_id"));
    let count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM shipment_tracking WHERE order_id = $1")
            .bind(9_999_999_i64)
            .fetch_one(&app.db_pool)
            .await?;
    assert_eq!(
        count.0, 0,
        "no tracking row is written for an unknown order"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Woo/ERP shipment ends the committed stock claim (reserved-stock drift fix).
// Only the manual-fulfillment route used to do this; the Woo status + tracking
// routes marked orders shipped without ending the claim, so reserved_quantity
// stayed high for goods that already left. Each test seeds a committed
// reservation the way checkout + payment leave one and asserts the claim ends.
// Run with --test-threads=1 (the harness resets the schema per test).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn woo_completed_ends_committed_claim() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P").await?;
    // paid order being prepared (rcommerce confirmed = Woo processing)
    let order_id = app
        .create_order_full(Some(&customer), product_id, "confirmed", "paid", "pending")
        .await?;
    let (reservation_id, location_id) = app
        .seed_committed_reservation(order_id, product_id, 12)
        .await?;
    let erp = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;

    assert_eq!(app.reserved_quantity(product_id, location_id).await?, 12);
    let (status, body) = app
        .wc_update_order_status(order_id, &erp, "completed")
        .await?;
    assert_eq!(status, 200, "processing -> completed must work: {body}");
    assert_eq!(app.order_status(order_id).await?, "completed");
    assert_eq!(
        app.fulfillment_status(order_id).await?.as_deref(),
        Some("shipped")
    );
    // The claim ended: reservation fulfilled, reserved dropped by the units,
    // available unchanged (it was already decremented at commit).
    assert_eq!(app.reservation_status(reservation_id).await?, "fulfilled");
    assert_eq!(app.reserved_quantity(product_id, location_id).await?, 0);
    assert_eq!(app.available_quantity(product_id, location_id).await?, 100);
    Ok(())
}

#[tokio::test]
async fn woo_tracking_ends_committed_claim() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order_full(Some(&customer), product_id, "confirmed", "paid", "pending")
        .await?;
    let (reservation_id, location_id) = app
        .seed_committed_reservation(order_id, product_id, 7)
        .await?;
    let wc_int = app.wc_order_int(order_id).await?;
    let erp = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;

    let (status, body) = app.wc_create_tracking(wc_int, &erp).await?;
    assert!(
        status == 200 || status == 201,
        "ERP tracking push must work: {body}"
    );
    assert_eq!(
        app.fulfillment_status(order_id).await?.as_deref(),
        Some("shipped")
    );
    assert_eq!(app.reservation_status(reservation_id).await?, "fulfilled");
    assert_eq!(app.reserved_quantity(product_id, location_id).await?, 0);
    assert_eq!(app.available_quantity(product_id, location_id).await?, 100);
    Ok(())
}

#[tokio::test]
async fn woo_ship_idempotent_status_then_tracking() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order_full(Some(&customer), product_id, "confirmed", "paid", "pending")
        .await?;
    let (reservation_id, location_id) = app
        .seed_committed_reservation(order_id, product_id, 12)
        .await?;
    let wc_int = app.wc_order_int(order_id).await?;
    let erp = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;

    // status -> completed fulfils the claim once
    let (status, _) = app
        .wc_update_order_status(order_id, &erp, "completed")
        .await?;
    assert_eq!(status, 200);
    assert_eq!(app.reserved_quantity(product_id, location_id).await?, 0);
    assert_eq!(app.reservation_status(reservation_id).await?, "fulfilled");

    // a later tracking push must not decrement again: the order is already
    // shipped (no re-transition) and no committed claim is left
    let (status, _) = app.wc_create_tracking(wc_int, &erp).await?;
    assert!(status == 200 || status == 201);
    assert_eq!(app.reserved_quantity(product_id, location_id).await?, 0);
    assert_eq!(app.available_quantity(product_id, location_id).await?, 100);

    // a re-sent completed status is a no-op on stock too
    let (status, _) = app
        .wc_update_order_status(order_id, &erp, "completed")
        .await?;
    assert_eq!(status, 200);
    assert_eq!(app.reserved_quantity(product_id, location_id).await?, 0);
    assert_eq!(app.reservation_status(reservation_id).await?, "fulfilled");
    Ok(())
}

#[tokio::test]
async fn woo_ship_idempotent_tracking_then_status() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P").await?;
    let order_id = app
        .create_order_full(Some(&customer), product_id, "confirmed", "paid", "pending")
        .await?;
    let (reservation_id, location_id) = app
        .seed_committed_reservation(order_id, product_id, 9)
        .await?;
    let wc_int = app.wc_order_int(order_id).await?;
    let erp = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;

    // tracking ships + fulfils first
    let (status, _) = app.wc_create_tracking(wc_int, &erp).await?;
    assert!(status == 200 || status == 201);
    assert_eq!(app.reserved_quantity(product_id, location_id).await?, 0);
    assert_eq!(app.reservation_status(reservation_id).await?, "fulfilled");

    // a later completed status must not decrement again (already shipped, no
    // committed claim left)
    let (status, _) = app
        .wc_update_order_status(order_id, &erp, "completed")
        .await?;
    assert_eq!(status, 200);
    assert_eq!(app.order_status(order_id).await?, "completed");
    assert_eq!(app.reserved_quantity(product_id, location_id).await?, 0);
    assert_eq!(app.available_quantity(product_id, location_id).await?, 100);

    // a re-sent tracking push is a no-op on stock
    let (status, _) = app.wc_create_tracking(wc_int, &erp).await?;
    assert!(status == 200 || status == 201);
    assert_eq!(app.reserved_quantity(product_id, location_id).await?, 0);
    Ok(())
}

#[tokio::test]
async fn woo_partly_shipped_order_left_alone() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P").await?;
    // a partly-shipped order: fulfillment_status 'partial', paid, confirmed
    let order_id = app
        .create_order_full(Some(&customer), product_id, "confirmed", "paid", "partial")
        .await?;
    let (reservation_id, location_id) = app
        .seed_committed_reservation(order_id, product_id, 5)
        .await?;
    let wc_int = app.wc_order_int(order_id).await?;
    let erp = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;

    // A tracking push on a partly-shipped order does not transition it (the
    // UPDATE only matches pending/processing) and must not fulfil the claim.
    let (status, _) = app.wc_create_tracking(wc_int, &erp).await?;
    assert!(status == 200 || status == 201);
    assert_eq!(
        app.fulfillment_status(order_id).await?.as_deref(),
        Some("partial"),
        "tracking must not transition a partly-shipped order"
    );
    assert_eq!(app.reservation_status(reservation_id).await?, "committed");
    assert_eq!(app.reserved_quantity(product_id, location_id).await?, 5);

    // A completed status on a partly-shipped order must NOT end the remaining
    // committed claim — the unshipped units are still reserved.
    let (status, _) = app
        .wc_update_order_status(order_id, &erp, "completed")
        .await?;
    assert_eq!(status, 200);
    assert_eq!(
        app.reservation_status(reservation_id).await?,
        "committed",
        "partly-shipped claim must stay committed"
    );
    assert_eq!(app.reserved_quantity(product_id, location_id).await?, 5);
    Ok(())
}

// ---------------------------------------------------------------------------
// #124 review (O7/O8): the Woo status and tracking fulfilment routes carry
// the same sorted reservation pass as the admin route. Two orders sharing
// two products in OPPOSITE reservation insertion order, shipped concurrently
// through the real Woo routes with a staged overlap: without the ORDER BY
// the second shipment holds the far product while the first holds the near
// one -> 40P01. pg_locks transactionid-wait counts gate the staging.
// ---------------------------------------------------------------------------

/// Seed two orders sharing products lo/hi at one location, reservations in
/// opposite insertion order, levels reserved 2 (1 per order) each.
async fn seed_woo_race(
    app: &TestApp,
) -> anyhow::Result<(Uuid, Uuid, Uuid, Uuid, Uuid, (String, String))> {
    let (customer, _) = app.create_test_customer().await?;
    let p1 = app.create_test_product("Race 1").await?;
    let p2 = app.create_test_product("Race 2").await?;
    // Sort by actual UUID: the sorted pass takes lo first, and the unsorted
    // heap order follows the reservation insertion order below.
    let (lo, hi) = if p1 < p2 { (p1, p2) } else { (p2, p1) };
    let location_id = Uuid::new_v4();
    let tag = &location_id.to_string()[..8];
    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, $2, $3)")
        .bind(location_id)
        .bind(format!("Race {tag}"))
        .bind(format!("R{tag}"))
        .execute(&app.db_pool)
        .await?;
    let order1 = app
        .create_order_full(Some(&customer), lo, "confirmed", "paid", "pending")
        .await?;
    let order2 = app
        .create_order_full(Some(&customer), hi, "confirmed", "paid", "pending")
        .await?;
    for pid in [lo, hi] {
        sqlx::query("INSERT INTO inventory_levels (product_id, variant_id, location_id, available_quantity, reserved_quantity) VALUES ($1, NULL, $2, 100, 2)")
            .bind(pid).bind(location_id)
            .execute(&app.db_pool).await?;
        // second item so both orders carry both lines
        for oid in [order1, order2] {
            sqlx::query("INSERT INTO order_items (order_id, product_id, title, quantity, price, total) VALUES ($1, $2, 'Race line', 1, 10, 10)")
                .bind(oid).bind(pid)
                .execute(&app.db_pool).await?;
        }
    }
    // order1 reservations (lo, hi); order2 (hi, lo) — opposite heap order.
    for (oid, pids) in [(order1, [lo, hi]), (order2, [hi, lo])] {
        for pid in pids {
            sqlx::query("INSERT INTO stock_reservations (id, product_id, variant_id, location_id, order_id, quantity, status, expires_at) VALUES ($1, $2, NULL, $3, $4, 1, 'committed', NOW() + INTERVAL '1 day')")
                .bind(Uuid::new_v4()).bind(pid).bind(location_id).bind(oid)
                .execute(&app.db_pool).await?;
        }
    }
    let erp = app
        .create_api_key(None, &["orders:read", "orders:write"])
        .await?;
    Ok((lo, hi, location_id, order1, order2, erp))
}

async fn woo_race_waits(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
         WHERE NOT l.granted AND l.locktype IN ('transactionid', 'tuple') \
         AND a.state = 'active' AND a.pid <> pg_backend_pid() \
                 AND a.datname = current_database() \
         AND a.query ILIKE '%inventory_levels%'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn woo_status_opposite_order_shipments_no_deadlock() -> anyhow::Result<()> {
    let app = std::sync::Arc::new(TestApp::new().await?);
    let (lo, hi, location_id, order1, order2, erp) = seed_woo_race(&app).await?;
    {
        let mut hold = app.db_pool.begin().await?;
        sqlx::query("SELECT id FROM inventory_levels WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL FOR UPDATE")
            .bind(lo).bind(location_id)
            .execute(&mut *hold).await?;
        let (a1, a2) = (app.clone(), app.clone());
        let (o1, o2) = (order1, order2);
        let (k1, k2) = (erp.clone(), erp.clone());
        let f1 = tokio::spawn(async move { a1.wc_update_order_status(o1, &k1, "completed").await });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while woo_race_waits(&app.db_pool).await < 1 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            woo_race_waits(&app.db_pool).await >= 1,
            "staging gate timed out: shipment 1 not queued on the held level row — the race below would not be forced"
        );
        let f2 = tokio::spawn(async move { a2.wc_update_order_status(o2, &k2, "completed").await });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while woo_race_waits(&app.db_pool).await < 2 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            woo_race_waits(&app.db_pool).await >= 2,
            "staging gate timed out: shipment 2 not queued behind shipment 1 — the race below would not be forced"
        );
        hold.commit().await?;
        let (s1, b1) = f1.await??;
        let (s2, b2) = f2.await??;
        assert_eq!(s1, 200, "shipment 1 must not deadlock: {b1}");
        assert_eq!(s2, 200, "shipment 2 must not deadlock: {b2}");
    }
    for pid in [lo, hi] {
        assert_eq!(app.reserved_quantity(pid, location_id).await?, 0);
        assert_eq!(app.available_quantity(pid, location_id).await?, 100);
    }
    Ok(())
}

#[tokio::test]
async fn woo_tracking_opposite_order_shipments_no_deadlock() -> anyhow::Result<()> {
    let app = std::sync::Arc::new(TestApp::new().await?);
    let (lo, hi, location_id, order1, order2, erp) = seed_woo_race(&app).await?;
    let wc1 = app.wc_order_int(order1).await?;
    let wc2 = app.wc_order_int(order2).await?;
    let mut hold = app.db_pool.begin().await?;
    sqlx::query("SELECT id FROM inventory_levels WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL FOR UPDATE")
        .bind(lo).bind(location_id)
        .execute(&mut *hold).await?;
    let (a1, a2) = (app.clone(), app.clone());
    let (k1, k2) = (erp.clone(), erp.clone());
    let f1 = tokio::spawn(async move { a1.wc_create_tracking(wc1, &k1).await });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while woo_race_waits(&app.db_pool).await < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        woo_race_waits(&app.db_pool).await >= 1,
        "staging gate timed out: shipment 1 not queued on the held level row — the race below would not be forced"
    );
    let f2 = tokio::spawn(async move { a2.wc_create_tracking(wc2, &k2).await });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while woo_race_waits(&app.db_pool).await < 2 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        woo_race_waits(&app.db_pool).await >= 2,
        "staging gate timed out: shipment 2 not queued behind shipment 1 — the race below would not be forced"
    );
    hold.commit().await?;
    let (s1, b1) = f1.await??;
    let (s2, b2) = f2.await??;
    assert!(s1 == 200 || s1 == 201, "tracking 1 must not deadlock: {b1}");
    assert!(s2 == 200 || s2 == 201, "tracking 2 must not deadlock: {b2}");
    for pid in [lo, hi] {
        assert_eq!(app.reserved_quantity(pid, location_id).await?, 0);
        assert_eq!(app.available_quantity(pid, location_id).await?, 100);
    }
    Ok(())
}

/// An on-hold order must report "on-hold" to Woo clients, not "pending":
/// map_order feeds the mapper the database label (as_label), so the
/// on_hold arm fires. Debug-lowercase ("onhold") missed that arm and
/// misreported the order as "pending" (#137 item 1, Woo site).
/// Single-order and list share map_order;
/// both are pinned here. A genuinely pending order is the control.
#[tokio::test]
async fn on_hold_order_reports_on_hold_on_get_and_list() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P").await?;
    let on_hold = app
        .create_order_full(Some(&customer), product_id, "on_hold", "paid", "pending")
        .await?;
    let pending = app
        .create_order_full(Some(&customer), product_id, "pending", "paid", "pending")
        .await?;
    let key = app.create_api_key(None, &["orders:read"]).await?;

    let (status, body) = app.wc_get_order(on_hold, &key).await?;
    assert_eq!(status, 200, "on-hold order get must succeed: {body}");
    assert_eq!(body["status"], "on-hold", "single-order status: {body}");

    // Control: a genuinely pending order still reports "pending".
    let (status, body) = app.wc_get_order(pending, &key).await?;
    assert_eq!(status, 200, "pending order get must succeed: {body}");
    assert_eq!(body["status"], "pending", "pending control: {body}");

    // The list surface shares map_order.
    let response = app
        .http_client
        .get(format!("{}/wp-json/wc/v3/orders", app.base_url()))
        .basic_auth(format!("ck_{}", key.0), Some(format!("cs_{}", key.1)))
        .send()
        .await?;
    assert_eq!(response.status().as_u16(), 200, "order list must succeed");
    let list: serde_json::Value = response.json().await?;
    let arr = list.as_array().expect("order list is an array");
    let on_hold_int = app.wc_order_int(on_hold).await?.to_string();
    let entry = arr
        .iter()
        .find(|o| o["id"].as_str() == Some(on_hold_int.as_str()))
        .expect("the on-hold order must appear in the list");
    assert_eq!(entry["status"], "on-hold", "list status: {entry}");
    Ok(())
}

/// GET the Woo order list with an optional status filter (per_page=100 so a
/// shared scratch DB's older rows can't push this test's fresh orders off the
/// page). Returns (http status, listed ids, body).
async fn wc_order_list(
    app: &TestApp,
    key: &(String, String),
    status: Option<&str>,
) -> anyhow::Result<(u16, Vec<String>, serde_json::Value)> {
    let mut req = app
        .http_client
        .get(format!("{}/wp-json/wc/v3/orders", app.base_url()))
        .basic_auth(format!("ck_{}", key.0), Some(format!("cs_{}", key.1)))
        .query(&[("per_page", "100")]);
    if let Some(s) = status {
        req = req.query(&[("status", s)]);
    }
    let response = req.send().await?;
    let code = response.status().as_u16();
    let body: serde_json::Value = response.json().await?;
    let ids = body
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|o| o["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok((code, ids, body))
}

/// #145: `status=any` is the standard WooCommerce "all statuses" value — it
/// must return orders of every status, not a silent pending-only subset.
/// No status parameter is the control and behaves the same.
#[tokio::test]
async fn status_any_returns_orders_of_every_status() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P-any").await?;
    let key = app.create_api_key(None, &["orders:read"]).await?;
    let mut ids = Vec::new();
    for status in [
        "pending",
        "confirmed",
        "processing",
        "on_hold",
        "completed",
        "cancelled",
        "refunded",
    ] {
        ids.push(
            app.create_order_full(Some(&customer), product_id, status, "paid", "pending")
                .await?,
        );
    }
    for filter in [Some("any"), None] {
        let (code, listed, body) = wc_order_list(&app, &key, filter).await?;
        assert_eq!(code, 200, "filter {filter:?} must succeed: {body}");
        for id in &ids {
            let int = app.wc_order_int(*id).await?.to_string();
            assert!(
                listed.contains(&int),
                "filter {filter:?} must include order {id} ({int}): {listed:?}"
            );
        }
    }
    Ok(())
}

/// #145: a comma-separated status list matches the union of the listed
/// statuses, and nothing else.
#[tokio::test]
async fn status_comma_list_matches_union() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P-list").await?;
    let key = app.create_api_key(None, &["orders:read"]).await?;
    let confirmed = app
        .create_order_full(Some(&customer), product_id, "confirmed", "paid", "pending")
        .await?;
    let processing = app
        .create_order_full(Some(&customer), product_id, "processing", "paid", "pending")
        .await?;
    let on_hold = app
        .create_order_full(Some(&customer), product_id, "on_hold", "paid", "pending")
        .await?;
    let pending = app
        .create_order_full(Some(&customer), product_id, "pending", "paid", "pending")
        .await?;
    let completed = app
        .create_order_full(Some(&customer), product_id, "completed", "paid", "shipped")
        .await?;

    let (code, listed, body) = wc_order_list(&app, &key, Some("processing,on-hold")).await?;
    assert_eq!(code, 200, "comma list must succeed: {body}");
    for id in [confirmed, processing, on_hold] {
        let int = app.wc_order_int(id).await?.to_string();
        assert!(
            listed.contains(&int),
            "union must include {id} ({int}): {listed:?}"
        );
    }
    for id in [pending, completed] {
        let int = app.wc_order_int(id).await?.to_string();
        assert!(
            !listed.contains(&int),
            "union must exclude {id} ({int}): {listed:?}"
        );
    }
    Ok(())
}

/// #145: `status=processing` matches BOTH internal statuses that
/// map_order_status reports as "processing" (confirmed and processing).
#[tokio::test]
async fn status_processing_matches_confirmed_and_processing() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P-proc").await?;
    let key = app.create_api_key(None, &["orders:read"]).await?;
    let confirmed = app
        .create_order_full(Some(&customer), product_id, "confirmed", "paid", "pending")
        .await?;
    let processing = app
        .create_order_full(Some(&customer), product_id, "processing", "paid", "pending")
        .await?;
    let pending = app
        .create_order_full(Some(&customer), product_id, "pending", "paid", "pending")
        .await?;

    let (code, listed, body) = wc_order_list(&app, &key, Some("processing")).await?;
    assert_eq!(code, 200, "processing filter must succeed: {body}");
    for id in [confirmed, processing] {
        let int = app.wc_order_int(id).await?.to_string();
        assert!(
            listed.contains(&int),
            "processing must include {id} ({int}): {listed:?}"
        );
    }
    let int = app.wc_order_int(pending).await?.to_string();
    assert!(
        !listed.contains(&int),
        "processing must exclude pending {int}: {listed:?}"
    );
    Ok(())
}

/// #145: unknown status values are refused with a 400 and a clear Woo error
/// code — never a 200 with a silent pending-only subset.
#[tokio::test]
async fn list_unknown_status_refused_with_400() -> anyhow::Result<()> {
    let app = TestApp::new().await?;
    let (customer, _) = app.create_test_customer().await?;
    let product_id = app.create_test_product("P-bad").await?;
    let key = app.create_api_key(None, &["orders:read"]).await?;
    app.create_order_full(Some(&customer), product_id, "pending", "paid", "pending")
        .await?;

    for bad in ["bogus", "trash", "processing,bogus", "processing,", "ANY"] {
        let (code, _, body) = wc_order_list(&app, &key, Some(bad)).await?;
        assert_eq!(code, 400, "status={bad} must be refused: {body}");
        assert_eq!(
            body["code"], "woocommerce_rest_invalid_status",
            "status={bad} error code: {body}"
        );
    }
    Ok(())
}
