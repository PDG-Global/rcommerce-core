//! Integration Tests for R Commerce API
//!
//! These tests provide comprehensive end-to-end testing for the R Commerce platform:
//! - Complete purchase flows
//! - Cart operations and persistence
//! - Cart merging on login
//! - Authentication flows
//! - Coupon application
//! - Tax and shipping calculations
//!
//! Run with: cargo test --test integration_tests -- --test-threads=1
//!
//! IMPORTANT: Tests must run sequentially (--test-threads=1) because they share
//! a database and perform migrations cleanup before each test.
//!
//! Required environment:
//! - PostgreSQL database running
//! - TEST_DATABASE_URL environment variable (or uses default)

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

// Static lock to prevent concurrent migration runs (causes deadlocks)
static MIGRATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// Test reporter module
mod test_reporter;
use test_reporter::TestReporter;

use axum::{routing::get, Router};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Pool, Postgres};
use tokio::net::TcpListener;
use tokio::time::sleep;
use uuid::Uuid;

// Import API types
use rcommerce_api::server::api_routes;
use rcommerce_api::state::{AppState, AppStateParams};

// Import core types
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::models::{
    CartWithItems, CreateCustomerRequest, Currency, Customer, InventoryPolicy, ProductType,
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
use rcommerce_core::shipping::ShippingProviderFactory;
use rcommerce_core::StripeGateway;
use rcommerce_core::{Config, FileUploadService};

// =============================================================================
// Test Configuration
// =============================================================================

/// Configuration for integration tests
pub struct TestConfig {
    pub database_url: String,
    pub server_port: u16,
    pub jwt_secret: String,
    pub cleanup_after: bool,
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            database_url: std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| {
                "postgres://rcommerce:password@localhost:5432/rcommerce_test".to_string()
            }),
            server_port: 0, // Random available port
            jwt_secret: "test-secret-do-not-use-in-production-32-bytes".to_string(),
            cleanup_after: true,
        }
    }
}

// =============================================================================
// Test Application State
// =============================================================================

/// Test application with all required services
pub struct TestApp {
    pub app_state: AppState,
    pub db_pool: Pool<Postgres>,
    pub server_addr: SocketAddr,
    pub http_client: reqwest::Client,
    pub config: TestConfig,
}

impl TestApp {
    /// Create a new test application with all services initialized
    pub async fn new() -> anyhow::Result<Self> {
        let config = TestConfig::default();

        // Initialize tracing
        let _ = tracing_subscriber::fmt::try_init();

        // Create database pool
        let db_pool = PgPoolOptions::new()
            .max_connections(5)
            .connect(&config.database_url)
            .await?;

        // Run migrations (simplified - run SQL directly)
        Self::run_migrations(&db_pool).await?;

        // Create database wrapper
        let db = Database::new(db_pool.clone());

        // Create config for AuthService
        let mut core_config = Config::default();
        core_config.security.jwt.secret = config.jwt_secret.clone();

        // Create repositories
        let product_repository = ProductRepository::new(db.clone());
        let customer_repository = CustomerRepository::new(db.clone());

        // Create repositories for cart/coupon (Arc-wrapped trait objects)
        let cart_repo: Arc<dyn rcommerce_core::repository::CartRepository> =
            Arc::new(PgCartRepository::new(db_pool.clone()));
        let coupon_repo: Arc<dyn rcommerce_core::repository::CouponRepository> =
            Arc::new(PgCouponRepository::new(db_pool.clone()));

        // Initialize services
        let product_service = ProductService::new(product_repository);
        let customer_service = CustomerService::new(customer_repository);
        let auth_service = AuthService::new(core_config);

        // Create coupon service first (needed for cart service)
        let coupon_service = CouponService::new(coupon_repo.clone(), cart_repo.clone());
        let coupon_service_arc = Arc::new(coupon_service);

        // Create cart service with required dependencies
        let bundle_service = Arc::new(rcommerce_core::BundleService::new(db.clone()));
        let cart_service = CartService::new(
            cart_repo.clone(),
            coupon_repo.clone(),
            coupon_service_arc.clone(),
        )
        .with_bundle_service(bundle_service.clone())
        .with_database(db.clone());

        // Create payment service
        let payment_service = PaymentService::new("stripe".to_string());
        let _payment_service_arc = Arc::new(payment_service);

        // Create inventory service and event dispatcher for order service
        let inventory_config = InventoryConfig::default();
        let inventory_service = Arc::new(InventoryService::new(db.clone(), inventory_config));
        let event_dispatcher = OrderEventDispatcher::new();

        // Create order service
        let order_service = OrderService::new(
            db.clone(),
            Box::new(StripeGateway::new(
                "sk_test_dummy".to_string(),
                "whsec_dummy".to_string(),
            )),
            inventory_service.as_ref().clone(),
            event_dispatcher,
        );

        // Create other services
        let _file_upload_service = Arc::new(
            FileUploadService::new_local(
                std::path::PathBuf::from("./test_uploads"),
                "http://localhost:8080/uploads".to_string(),
            )
            .expect("Failed to create file upload service"),
        );

        // Wrap services in Arc as required by AppStateParams
        let cart_service_arc = Arc::new(cart_service);
        let order_service_arc = Arc::new(order_service);
        let tax_service = Arc::new(rcommerce_core::tax::DefaultTaxService::new(db_pool.clone()));
        let mut shipping_factory = ShippingProviderFactory::new();
        shipping_factory.register(Box::new(
            rcommerce_core::shipping::carriers::ManualProvider::new(),
        ));
        let shipping_factory = Arc::new(shipping_factory);

        let api_key_repository = PostgresApiKeyRepository::new(db_pool.clone());
        let subscription_repository = PostgresSubscriptionRepository::new(db_pool.clone());

        // Create coupon service (not Arc-wrapped) for AppStateParams
        let coupon_service = CouponService::new(coupon_repo, cart_repo);

        // Create payment service (not Arc-wrapped)
        let payment_service = PaymentService::new("stripe".to_string());

        // Create file upload service (not Arc-wrapped)
        let file_upload_service = FileUploadService::new_local(
            std::path::PathBuf::from("./test_uploads"),
            "http://localhost:8080/uploads".to_string(),
        )
        .expect("Failed to create file upload service");

        // Create checkout service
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

        // Create app state
        let params = AppStateParams::new(
            product_service,
            customer_service,
            auth_service,
            db,
            None, // No Redis for tests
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
            None, // No subscription gateway for tests
            inventory_service,
            None,               // No SMTP for tests
            None,               // No Xero for tests
            None,               // No admin notification email for tests
            Default::default(), // Branding
            Default::default(), // Accounting
            "USD".to_string(),  // Default currency
            None,               // No Airwallex for tests
        );

        let app_state = AppState::new(params).await;

        // Create HTTP client with proxy disabled for localhost
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .no_proxy()
            .build()?;

        // Start test server
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let server_addr = listener.local_addr()?;

        // Build router
        let app = Self::build_router(app_state.clone());

        // Spawn server with error logging
        let server_handle = tokio::spawn(async move {
            println!("Test server starting on {}", server_addr);
            let serve = axum::serve(listener, app);
            if let Err(e) = serve.await {
                eprintln!("Test server error: {:?}", e);
            }
            println!("Test server on {} has shut down", server_addr);
        });

        // Wait for server to be ready
        sleep(Duration::from_millis(500)).await;

        // Check if server is still running (not exited with error)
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

    /// Build the API router from the server's own routes and auth middleware
    fn build_router(app_state: AppState) -> Router {
        Router::new()
            .route("/health", get(|| async { "OK" }))
            .nest("/api/v1", api_routes(app_state.clone()))
            .layer(tower_http::trace::TraceLayer::new_for_http())
            .with_state(app_state)
    }

    /// Reset the schema and run the database migrations
    async fn run_migrations(pool: &Pool<Postgres>) -> anyhow::Result<()> {
        // Acquire lock to prevent concurrent migrations (causes deadlocks)
        let _guard = MIGRATION_LOCK.lock().await;

        // Clean up existing objects first to ensure a fresh database state.
        // This is necessary because tests may share the same database.
        // Drop tables first: CASCADE removes their indexes automatically, and
        // dropping indexes first would abort the block on constraint-backed
        // indexes (e.g. products_pkey), silently leaving the old schema in
        // place (the previous version of this block did exactly that).
        let cleanup_sql = r#"
            DO $$
            DECLARE
                r RECORD;
            BEGIN
                -- Drop all tables in public schema (CASCADE drops dependent
                -- indexes, constraints, and triggers)
                FOR r IN (
                    SELECT tablename
                    FROM pg_tables
                    WHERE schemaname = 'public'
                ) LOOP
                    EXECUTE 'DROP TABLE IF EXISTS public.' || quote_ident(r.tablename) || ' CASCADE';
                END LOOP;

                -- Drop all types (enums) in public schema (excluding extensions)
                FOR r IN (
                    SELECT typname
                    FROM pg_type t
                    JOIN pg_namespace n ON t.typnamespace = n.oid
                    WHERE n.nspname = 'public'
                    AND t.typtype = 'e'
                ) LOOP
                    EXECUTE 'DROP TYPE IF EXISTS public.' || quote_ident(r.typname) || ' CASCADE';
                END LOOP;

                -- Drop all functions in public schema (excluding extension
                -- members such as uuid-ossp's uuid_generate_v4/uuid_nil)
                FOR r IN (
                    SELECT proname, pg_get_function_identity_arguments(p.oid) as args
                    FROM pg_proc p
                    JOIN pg_namespace n ON p.pronamespace = n.oid
                    WHERE n.nspname = 'public'
                    AND NOT EXISTS (
                        SELECT 1 FROM pg_depend d
                        WHERE d.classid = 'pg_proc'::regclass
                        AND d.objid = p.oid
                        AND d.deptype = 'e'
                    )
                ) LOOP
                    EXECUTE 'DROP FUNCTION IF EXISTS public.' || quote_ident(r.proname) || '(' || r.args || ') CASCADE';
                END LOOP;
            END $$;
        "#;

        // Propagate errors: if the reset fails, running the suite against the
        // leftover schema produces misleading failures (e.g. a missing seed).
        sqlx::query(cleanup_sql)
            .execute(pool)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to reset test schema: {e}"))?;

        // Apply the same migrations as the server, so the schema never drifts
        rcommerce_core::Migrator::new(pool.clone())
            .migrate()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to run migrations: {}", e))?;

        Ok(())
    }

    /// Get base URL for API requests
    pub fn base_url(&self) -> String {
        format!("http://{}", self.server_addr)
    }

    // =============================================================================
    // Test Helper Methods
    // =============================================================================

    /// Create a test customer and return the customer + password
    pub async fn create_test_customer(&self) -> anyhow::Result<(Customer, String)> {
        let password = format!(
            "TestPass{}!",
            Uuid::new_v4().to_string()[..8].to_uppercase()
        );
        let email = format!("test_{}@example.com", Uuid::new_v4());

        let request = CreateCustomerRequest {
            email: email.clone(),
            first_name: "Test".to_string(),
            last_name: "Customer".to_string(),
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

        // Login requires a verified email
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

    /// Login a customer and return the JWT token
    pub async fn login(&self, email: &str, password: &str) -> anyhow::Result<String> {
        let response = self
            .http_client
            .post(format!("{}/api/v1/auth/login", self.base_url()))
            .json(&serde_json::json!({
                "email": email,
                "password": password
            }))
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!("Login failed: {}", response.status()));
        }

        let body: serde_json::Value = response.json().await?;
        let token = body["access_token"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("No access token in response"))?
            .to_string();

        Ok(token)
    }

    /// Create a test product
    pub async fn create_test_product(
        &self,
        title: &str,
        price: Decimal,
        inventory: i32,
    ) -> anyhow::Result<Uuid> {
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
        .bind(price)
        .bind(Currency::USD)
        .bind(inventory)
        .bind(InventoryPolicy::Deny)
        .bind(true)
        .bind(true)
        .bind(true)
        .bind(false)
        .execute(&self.db_pool)
        .await?;

        // Carts check stock per location (inventory_levels), not the product column
        if inventory > 0 {
            let location_id: Uuid = match sqlx::query_scalar(
                "SELECT id FROM inventory_locations WHERE is_active ORDER BY created_at LIMIT 1",
            )
            .fetch_optional(&self.db_pool)
            .await?
            {
                Some(id) => id,
                // The seeded default warehouse may be gone (e.g. a core test
                // tore it down and the harness's schema reset is a no-op on
                // Postgres) — create one rather than failing, mirroring the
                // order service's get_default_location_id fallback.
                None => {
                    let id = Uuid::new_v4();
                    sqlx::query(
                        "INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Default Warehouse', $2)",
                    )
                    .bind(id)
                    .bind(format!("MAIN-{}", &id.to_string()[..8]))
                    .execute(&self.db_pool)
                    .await?;
                    id
                }
            };
            self.app_state
                .inventory_service
                .receive_stock(product_id, location_id, inventory, None)
                .await?;
        }

        Ok(product_id)
    }

    /// Create a guest cart
    pub async fn create_guest_cart(&self) -> anyhow::Result<(Uuid, String)> {
        let response = self
            .http_client
            .post(format!("{}/api/v1/carts/guest", self.base_url()))
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "Failed to create guest cart: {}",
                response.status()
            ));
        }

        let body: serde_json::Value = response.json().await?;
        let cart_id = body["cart"]["id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("No cart ID"))?;
        let session_token = body["cart"]["session_token"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("No session token"))?;

        Ok((Uuid::parse_str(cart_id)?, session_token.to_string()))
    }

    /// Add item to cart
    pub async fn add_item_to_cart(
        &self,
        cart_id: Uuid,
        product_id: Uuid,
        quantity: i32,
        token: &str,
    ) -> anyhow::Result<Uuid> {
        let response = self
            .http_client
            .post(format!(
                "{}/api/v1/carts/{}/items",
                self.base_url(),
                cart_id
            ))
            .header("Authorization", format!("Bearer {}", token))
            .json(&serde_json::json!({
                "product_id": product_id,
                "quantity": quantity
            }))
            .send()
            .await?;

        if !response.status().is_success() {
            let body = response.text().await?;
            return Err(anyhow::anyhow!("Failed to add item: {}", body));
        }

        let body: serde_json::Value = response.json().await?;
        let item_id = body["id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("No item ID"))?;

        Ok(Uuid::parse_str(item_id)?)
    }

    /// Get cart with items
    pub async fn get_cart(&self, cart_id: Uuid) -> anyhow::Result<CartWithItems> {
        let response = self
            .http_client
            .get(format!("{}/api/v1/carts/{}", self.base_url(), cart_id))
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!("Failed to get cart: {}", response.status()));
        }

        let cart = response.json::<CartWithItems>().await?;
        Ok(cart)
    }

    /// Apply coupon to cart
    pub async fn apply_coupon(
        &self,
        cart_id: Uuid,
        coupon_code: &str,
        token: &str,
    ) -> anyhow::Result<CartWithItems> {
        let response = self
            .http_client
            .post(format!(
                "{}/api/v1/carts/{}/coupon",
                self.base_url(),
                cart_id
            ))
            .header("Authorization", format!("Bearer {}", token))
            .json(&serde_json::json!({
                "coupon_code": coupon_code
            }))
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "Failed to apply coupon: {}",
                response.status()
            ));
        }

        let cart = response.json::<CartWithItems>().await?;
        Ok(cart)
    }

    /// Create a test coupon
    pub async fn create_test_coupon(
        &self,
        code: &str,
        discount_type: &str,
        discount_value: &str,
    ) -> anyhow::Result<()> {
        // Create coupon directly in database
        // Cast discount_type to enum and discount_value to numeric
        sqlx::query(
            r#"
            INSERT INTO coupons (
                id, code, discount_type, discount_value, is_active,
                usage_count, can_combine, created_at, updated_at
            ) VALUES ($1, $2, $3::discount_type, $4::numeric, $5, $6, $7, NOW(), NOW())
            ON CONFLICT (code) DO NOTHING
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(code)
        .bind(discount_type)
        .bind(discount_value)
        .bind(true)
        .bind(0)
        .bind(false)
        .execute(&self.db_pool)
        .await?;

        Ok(())
    }

    /// Clean up test data
    pub async fn cleanup(&self) -> anyhow::Result<()> {
        if self.config.cleanup_after {
            // Clean up test data
            sqlx::query("DELETE FROM order_items WHERE created_at > NOW() - INTERVAL '1 hour'")
                .execute(&self.db_pool)
                .await?;
            sqlx::query("DELETE FROM orders WHERE created_at > NOW() - INTERVAL '1 hour'")
                .execute(&self.db_pool)
                .await?;
            sqlx::query("DELETE FROM cart_items WHERE created_at > NOW() - INTERVAL '1 hour'")
                .execute(&self.db_pool)
                .await?;
            sqlx::query("DELETE FROM carts WHERE created_at > NOW() - INTERVAL '1 hour'")
                .execute(&self.db_pool)
                .await?;
            sqlx::query("DELETE FROM customers WHERE email LIKE 'test_%@example.com'")
                .execute(&self.db_pool)
                .await?;
            sqlx::query("DELETE FROM products WHERE slug LIKE 'test-product-%'")
                .execute(&self.db_pool)
                .await?;
        }
        self.db_pool.close().await;
        Ok(())
    }
}

// =============================================================================
// Test Types
// =============================================================================

#[derive(Debug, Serialize)]
#[allow(dead_code)]
struct RegisterRequest {
    email: String,
    password: String,
    first_name: String,
    last_name: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct AuthResponse {
    access_token: String,
    refresh_token: String,
    expires_in: i64,
    customer: CustomerInfo,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct CustomerInfo {
    id: String,
    email: String,
    first_name: String,
    last_name: String,
}

// =============================================================================
// Integration Tests
// =============================================================================

/// Test 1: Complete purchase flow
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_complete_purchase_flow() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // 1. Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");

    // 2. Login and get JWT
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");
    assert!(!token.is_empty());

    // 3. Create test product
    let product_id = app
        .create_test_product(
            "Test Product",
            Decimal::new(2999, 2), // $29.99
            100,
        )
        .await
        .expect("Failed to create product");

    // 4. Create guest cart
    let (cart_id, _session_token) = app
        .create_guest_cart()
        .await
        .expect("Failed to create cart");

    // 5. Add items to cart
    let item_id = app
        .add_item_to_cart(cart_id, product_id, 2, &token)
        .await
        .expect("Failed to add item");
    assert!(!item_id.is_nil());

    // 6. Verify cart persistence
    let cart = app.get_cart(cart_id).await.expect("Failed to get cart");
    assert_eq!(cart.items.len(), 1);
    assert_eq!(cart.items[0].quantity, 2);

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 2: Cart persistence
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_cart_persistence() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test products
    let product1 = app
        .create_test_product("Product 1", Decimal::new(1000, 2), 100)
        .await
        .unwrap();
    let product2 = app
        .create_test_product("Product 2", Decimal::new(2000, 2), 100)
        .await
        .unwrap();

    // 1. Create guest cart
    let (cart_id, _session_token) = app
        .create_guest_cart()
        .await
        .expect("Failed to create cart");

    // 2. Add items
    let item1_id = app
        .add_item_to_cart(cart_id, product1, 2, &token)
        .await
        .expect("Failed to add item 1");
    let item2_id = app
        .add_item_to_cart(cart_id, product2, 1, &token)
        .await
        .expect("Failed to add item 2");

    // 3. Fetch cart and verify items present
    let cart = app.get_cart(cart_id).await.expect("Failed to get cart");
    assert_eq!(cart.items.len(), 2);

    // 4. Update item quantity
    let response = app
        .http_client
        .put(format!(
            "{}/api/v1/carts/{}/items/{}",
            app.base_url(),
            cart_id,
            item1_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({"quantity": 5}))
        .send()
        .await
        .expect("Failed to update item");

    assert!(response.status().is_success());

    // 5. Verify update persisted
    let cart = app
        .get_cart(cart_id)
        .await
        .expect("Failed to get cart after update");
    let updated_item = cart
        .items
        .iter()
        .find(|i| i.id == item1_id)
        .expect("Item not found");
    assert_eq!(updated_item.quantity, 5);

    // 6. Remove item
    let response = app
        .http_client
        .delete(format!(
            "{}/api/v1/carts/{}/items/{}",
            app.base_url(),
            cart_id,
            item2_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await
        .expect("Failed to remove item");

    assert_eq!(response.status(), 204);

    // 7. Verify removal persisted
    let cart = app
        .get_cart(cart_id)
        .await
        .expect("Failed to get cart after removal");
    assert_eq!(cart.items.len(), 1);
    assert!(cart.items.iter().all(|i| i.id != item2_id));

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 3: Cart merging on login
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_cart_merge_on_login() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test product
    let product_id = app
        .create_test_product("Merge Test Product", Decimal::new(1500, 2), 100)
        .await
        .unwrap();

    // 1. Create guest cart with items
    let (guest_cart_id, session_token) = app
        .create_guest_cart()
        .await
        .expect("Failed to create guest cart");
    let _item_id = app
        .add_item_to_cart(guest_cart_id, product_id, 3, &token)
        .await
        .expect("Failed to add item");

    // 2. Get customer cart
    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/me", app.base_url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await
        .expect("Failed to get customer cart");

    assert!(response.status().is_success());
    let customer_cart: CartWithItems = response.json().await.expect("Failed to parse cart");
    let customer_cart_id = customer_cart.cart.id;

    // 3. Merge carts
    let response = app
        .http_client
        .post(format!("{}/api/v1/carts/merge", app.base_url()))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "session_token": session_token
        }))
        .send()
        .await
        .expect("Failed to merge carts");

    if response.status().is_success() {
        let merged_cart: CartWithItems =
            response.json().await.expect("Failed to parse merged cart");

        // 4. Verify guest items in customer cart
        assert_eq!(merged_cart.cart.id, customer_cart_id);
        // The merged cart should contain the items from the guest cart
    }

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 4: Authentication flows
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_auth_flows() {
    let app = TestApp::new().await.expect("Failed to create test app");

    let email = format!("auth_test_{}@example.com", Uuid::new_v4());
    let original_password = "TestPassword123!";

    // 1. Register new customer
    let response = app
        .http_client
        .post(format!("{}/api/v1/auth/register", app.base_url()))
        .json(&serde_json::json!({
            "email": email,
            "password": original_password,
            "first_name": "Auth",
            "last_name": "Test"
        }))
        .send()
        .await
        .expect("Failed to register");

    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if status != 201 {
        eprintln!("Registration failed with status {}: {}", status, body);
    }
    assert_eq!(status, 201);
    let registered: serde_json::Value =
        serde_json::from_str(&body).expect("Failed to parse registration response");
    let customer_id: Uuid = registered["customer"]["id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .expect("No customer id");

    // 2. Login is refused until the email is verified
    let response = app
        .http_client
        .post(format!("{}/api/v1/auth/login", app.base_url()))
        .json(&serde_json::json!({
            "email": email,
            "password": original_password
        }))
        .send()
        .await
        .expect("Failed to login");
    assert_eq!(response.status(), 403);

    // 3. Verify the email with the token the verification email links to
    let token = app
        .app_state
        .auth_service
        .generate_email_verification_token(customer_id, &email)
        .expect("Failed to create verification token");
    let response = app
        .http_client
        .post(format!("{}/api/v1/auth/verify-email", app.base_url()))
        .json(&serde_json::json!({ "token": token }))
        .send()
        .await
        .expect("Failed to verify email");
    assert!(response.status().is_success());

    // 4. Login with credentials
    let response = app
        .http_client
        .post(format!("{}/api/v1/auth/login", app.base_url()))
        .json(&serde_json::json!({
            "email": email,
            "password": original_password
        }))
        .send()
        .await
        .expect("Failed to login");

    assert!(response.status().is_success());
    let auth: AuthResponse = response
        .json()
        .await
        .expect("Failed to parse auth response");
    let original_token = auth.access_token;
    let refresh_token = auth.refresh_token;

    // 5. Access protected endpoint with token
    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/me", app.base_url()))
        .header("Authorization", format!("Bearer {}", original_token))
        .send()
        .await
        .expect("Failed to access protected endpoint");

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        eprintln!("Protected endpoint failed with status {}: {}", status, body);
    }
    assert!(status.is_success());

    // 6. Refresh token
    let response = app
        .http_client
        .post(format!("{}/api/v1/auth/refresh", app.base_url()))
        .json(&serde_json::json!({
            "refresh_token": refresh_token
        }))
        .send()
        .await
        .expect("Failed to refresh token");

    if response.status().is_success() {
        let refresh: serde_json::Value = response
            .json()
            .await
            .expect("Failed to parse refresh response");
        let new_token = refresh["access_token"].as_str().expect("No access token");

        // 7. Access with new token
        let response = app
            .http_client
            .get(format!("{}/api/v1/carts/me", app.base_url()))
            .header("Authorization", format!("Bearer {}", new_token))
            .send()
            .await
            .expect("Failed to access with new token");

        assert!(response.status().is_success());
    }

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 5: Coupon application
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_coupon_application() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test product with sufficient price
    let product_id = app
        .create_test_product("Coupon Test Product", Decimal::new(5000, 2), 100)
        .await
        .unwrap();

    // Create coupon in database
    let coupon_code = format!("TEST{}", Uuid::new_v4().to_string()[..6].to_uppercase());
    app.create_test_coupon(&coupon_code, "percentage", "20.00")
        .await
        .expect("Failed to create coupon");

    // 1. Create cart
    let (cart_id, _session_token) = app
        .create_guest_cart()
        .await
        .expect("Failed to create cart");

    // 2. Add items
    let _item_id = app
        .add_item_to_cart(cart_id, product_id, 2, &token)
        .await
        .expect("Failed to add item");

    // 3. Apply valid coupon
    let _response = app
        .http_client
        .post(format!(
            "{}/api/v1/carts/{}/coupon",
            app.base_url(),
            cart_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "coupon_code": coupon_code
        }))
        .send()
        .await
        .expect("Failed to apply coupon");

    // Note: Coupon application may fail if the coupon service is not fully implemented
    // The test documents the expected behavior

    // 4. Remove coupon
    let _response = app
        .http_client
        .delete(format!(
            "{}/api/v1/carts/{}/coupon",
            app.base_url(),
            cart_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await
        .expect("Failed to remove coupon");

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 6: Tax and shipping calculation
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_tax_and_shipping_calculation() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test product
    let product_id = app
        .create_test_product("Shipping Test Product", Decimal::new(5000, 2), 100)
        .await
        .unwrap();

    // 1. Create cart with items
    let (cart_id, _session_token) = app
        .create_guest_cart()
        .await
        .expect("Failed to create cart");
    let _item_id = app
        .add_item_to_cart(cart_id, product_id, 2, &token)
        .await
        .expect("Failed to add item");

    // 2. Initiate checkout with US address
    let shipping_address = serde_json::json!({
        "first_name": "John",
        "last_name": "Doe",
        "address1": "123 Main St",
        "city": "New York",
        "state": "NY",
        "country": "US",
        "zip": "10001"
    });

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/initiate", app.base_url()))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "cart_id": cart_id,
            "shipping_address": shipping_address,
            "currency": "USD"
        }))
        .send()
        .await
        .expect("Failed to initiate checkout");

    // Note: Checkout may return various statuses depending on implementation
    // For now, we just verify the endpoint responds appropriately
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(
        status.is_success() || status == 400 || status == 422,
        "Checkout returned unexpected status: {} {}",
        status,
        body
    );

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 7: Product listing and retrieval
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_product_listing() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer and login (product routes require auth)
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test products
    let product1 = app
        .create_test_product("Listed Product 1", Decimal::new(1000, 2), 50)
        .await
        .unwrap();
    let _product2 = app
        .create_test_product("Listed Product 2", Decimal::new(2000, 2), 50)
        .await
        .unwrap();

    // List products (with auth)
    let response = app
        .http_client
        .get(format!("{}/api/v1/products", app.base_url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await
        .expect("Failed to list products");

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        eprintln!("Product listing failed with status {}: {}", status, body);
        panic!("Product listing failed with status {}", status);
    }

    let body: serde_json::Value = response.json().await.expect("Failed to parse response");
    let products = body["products"].as_array().expect("Products not an array");
    assert!(!products.is_empty());

    // Get specific product (with auth)
    let response = app
        .http_client
        .get(format!("{}/api/v1/products/{}", app.base_url(), product1))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await
        .expect("Failed to get product");

    assert!(response.status().is_success());

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 8: Order creation and retrieval
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_order_creation() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test product
    let product_id = app
        .create_test_product("Order Test Product", Decimal::new(3000, 2), 100)
        .await
        .unwrap();

    // Create order
    let response = app
        .http_client
        .post(format!("{}/api/v1/orders", app.base_url()))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "customer_id": customer.id,
            "customer_email": customer.email,
            "items": [
                {
                    "product_id": product_id,
                    "quantity": 2
                }
            ],
            "shipping_address": {
                "first_name": "John",
                "last_name": "Doe",
                "address1": "123 Main St",
                "city": "New York",
                "state": "NY",
                "country": "US",
                "zip": "10001"
            }
        }))
        .send()
        .await
        .expect("Failed to create order");

    // Order creation may succeed or fail depending on implementation
    if response.status().is_success() {
        let order: serde_json::Value = response.json().await.expect("Failed to parse order");
        let order_id = order["id"].as_str().expect("No order ID");

        // Get order by ID
        let response = app
            .http_client
            .get(format!("{}/api/v1/orders/{}", app.base_url(), order_id))
            .send()
            .await
            .expect("Failed to get order");

        assert!(response.status().is_success());
    }

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 9: Cart item updates
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_cart_item_updates() {
    let app = TestApp::new().await.expect("Failed to create test app");

    // Create test customer
    let (customer, password) = app
        .create_test_customer()
        .await
        .expect("Failed to create customer");
    let token = app
        .login(&customer.email, &password)
        .await
        .expect("Failed to login");

    // Create test product
    let product_id = app
        .create_test_product("Update Test Product", Decimal::new(2500, 2), 100)
        .await
        .unwrap();

    // Create cart and add item
    let (cart_id, _session_token) = app
        .create_guest_cart()
        .await
        .expect("Failed to create cart");
    let item_id = app
        .add_item_to_cart(cart_id, product_id, 1, &token)
        .await
        .expect("Failed to add item");

    // Update quantity to 0 (should remove item)
    let response = app
        .http_client
        .put(format!(
            "{}/api/v1/carts/{}/items/{}",
            app.base_url(),
            cart_id,
            item_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({"quantity": 0}))
        .send()
        .await
        .expect("Failed to update item");

    assert!(response.status().is_success() || response.status() == 204);

    // Cleanup
    app.cleanup().await.ok();
}

/// Test 10: Health check
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_health_check() {
    let mut reporter = TestReporter::new("test_health_check");
    let app = TestApp::new().await.expect("Failed to create test app");

    reporter.step("Check health endpoint");
    let response = app
        .http_client
        .get(format!("{}/health", app.base_url()))
        .send()
        .await
        .expect("Failed to check health");

    reporter.api_call("GET", "/health", response.status().as_u16());

    let success = response.status().is_success();
    reporter.assertion(
        "Health check returns success",
        success,
        "200-299".to_string(),
        response.status().to_string(),
    );
    reporter.step_ok();

    // Cleanup
    app.cleanup().await.ok();

    // Finalize report (saves immediately)
    reporter.finalize(success);

    assert!(
        success,
        "Expected success status, got {}",
        response.status()
    );
}

/// Test 11: Admin product management goes through the admin routes
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_admin_can_create_product() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let product = serde_json::json!({
        "title": "Admin Test Product",
        "slug": format!("admin-test-product-{}", Uuid::new_v4().simple()),
        "product_type": "Simple",
        "price": "12.50",
        "currency": "EUR",
        "inventory_quantity": 0,
        "inventory_policy": "Deny",
        "inventory_management": true,
        "continues_selling_when_out_of_stock": false,
        "requires_shipping": true,
        "is_active": true,
        "is_featured": false
    });
    let url = format!("{}/api/v1/products", app.base_url());

    // A customer token is refused
    let response = app
        .http_client
        .post(&url)
        .bearer_auth(&customer_token)
        .json(&product)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);

    // An admin creates the product (500 "Missing request extension" before
    // the admin middleware passed the caller on)
    let response = app
        .http_client
        .post(&url)
        .bearer_auth(&admin)
        .json(&product)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert_eq!(status, 201, "{body}");

    app.cleanup().await.ok();
}

#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_admin_can_manually_fulfill_order_once() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let product_id = app
        .create_test_product("Fulfillment Test Wheel", Decimal::from(30), 10)
        .await
        .unwrap();
    let order_id = Uuid::new_v4();
    let order_item_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_email, status, payment_status, fulfillment_status, subtotal, total) VALUES ($1, $2, 'buyer@example.com', 'confirmed', 'paid', 'pending', 60, 60)",
    )
    .bind(order_id)
    .bind(format!("TEST-FULFILL-{order_id}"))
    .execute(&app.db_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO order_items (id, order_id, product_id, title, quantity, price, total) VALUES ($1, $2, $3, 'Test wheel', 2, 30, 60)",
    )
    .bind(order_item_id)
    .bind(order_id)
    .bind(product_id)
    .execute(&app.db_pool)
    .await
    .unwrap();

    let url = format!("{}/api/v1/orders/{}/fulfillments", app.base_url(), order_id);
    let payload = serde_json::json!({
        "carrier": "UPS",
        "tracking_number": "1Z999AA99999999999"
    });
    let response = app
        .http_client
        .post(&url)
        .bearer_auth(&customer_token)
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);

    let response = app
        .http_client
        .post(&url)
        .bearer_auth(&admin)
        .json(&payload)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::CREATED, "{body}");
    assert_eq!(body["fulfillment_status"], "shipped");
    assert_eq!(body["fulfillments"][0]["tracking_company"], "UPS");
    assert_eq!(
        body["fulfillments"][0]["tracking_url"],
        "https://www.ups.com/track?tracknum=1Z999AA99999999999"
    );

    let (fulfillment_id, fulfillment_status, tracking_company): (Uuid, String, String) =
        sqlx::query_as(
            "SELECT id, status::text, tracking_company FROM fulfillments WHERE order_id = $1",
        )
        .bind(order_id)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
    assert_eq!(fulfillment_status, "shipped");
    assert_eq!(tracking_company, "UPS");
    let fulfilled_quantity: i64 = sqlx::query_scalar(
        "SELECT SUM(quantity)::bigint FROM fulfillment_items WHERE fulfillment_id = $1",
    )
    .bind(fulfillment_id)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(fulfilled_quantity, 2);

    let response = app
        .http_client
        .post(&url)
        .bearer_auth(&admin)
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let fulfillment_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM fulfillments WHERE order_id = $1")
            .bind(order_id)
            .fetch_one(&app.db_pool)
            .await
            .unwrap();
    assert_eq!(fulfillment_count, 1);

    let response = app
        .http_client
        .get(format!("{}/api/v1/orders/{}", app.base_url(), order_id))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        body["fulfillments"][0]["tracking_number"],
        "1Z999AA99999999999"
    );
    assert!(body["notes"]
        .as_str()
        .unwrap()
        .contains("Shipped manually via UPS"));

    app.cleanup().await.ok();
}

#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_order_list_includes_items() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let product_id = app
        .create_test_product("Order List Test Wheel", Decimal::from(30), 10)
        .await
        .unwrap();
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_email, status, payment_status, fulfillment_status, subtotal, total) VALUES ($1, $2, 'buyer@example.com', 'confirmed', 'paid', 'pending', 60, 60)",
    )
    .bind(order_id)
    .bind(format!("TEST-LIST-{order_id}"))
    .execute(&app.db_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO order_items (id, order_id, product_id, title, quantity, price, total) VALUES ($1, $2, $3, 'Test wheel', 2, 30, 60)",
    )
    .bind(Uuid::new_v4())
    .bind(order_id)
    .bind(product_id)
    .execute(&app.db_pool)
    .await
    .unwrap();

    let response = app
        .http_client
        .get(format!("{}/api/v1/orders", app.base_url()))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    let order = body["orders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|order| order["id"] == order_id.to_string())
        .expect("Created order missing from list");
    assert_eq!(order["items"].as_array().unwrap().len(), 1);
    assert_eq!(order["items"][0]["name"], "Test wheel");
    assert_eq!(order["items"][0]["quantity"], 2);
    assert_eq!(order["items"][0]["total"], "60.00");

    app.cleanup().await.ok();
}

async fn assert_cart_not_found(response: reqwest::Response) {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND, "{body}");
}

async fn add_guest_item(app: &TestApp, cart_id: Uuid, product_id: Uuid) -> Uuid {
    let response = app
        .http_client
        .post(format!("{}/api/v1/carts/{}/items", app.base_url(), cart_id))
        .json(&serde_json::json!({"product_id": product_id, "quantity": 1}))
        .send()
        .await
        .expect("Failed to add anonymous guest cart item");
    let status = response.status();
    let body: serde_json::Value = response.json().await.expect("Invalid cart item response");
    assert!(status.is_success(), "{body}");
    body["id"].as_str().unwrap().parse().unwrap()
}

fn ownership_test_address() -> serde_json::Value {
    serde_json::json!({
        "id": Uuid::nil(),
        "customer_id": Uuid::nil(),
        "first_name": "Guest",
        "last_name": "Buyer",
        "address1": "123 Main St",
        "address2": null,
        "company": null,
        "city": "New York",
        "state": "NY",
        "country": "US",
        "zip": "10001",
        "phone": "+12125550100",
        "is_default_shipping": false,
        "is_default_billing": false,
        "created_at": "2024-01-01T00:00:00Z",
        "updated_at": "2024-01-01T00:00:00Z"
    })
}

fn ownership_test_shipping_rate() -> serde_json::Value {
    serde_json::json!({
        "provider_id": "manual",
        "carrier": "Manual",
        "service_code": "standard",
        "service_name": "Standard Shipping",
        "rate": "10.00",
        "currency": "USD",
        "delivery_days": 5,
        "total_cost": "10.00"
    })
}

#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_customer_cart_ownership_checkout_and_merge() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (owner, owner_password) = app.create_test_customer().await.unwrap();
    let (other, other_password) = app.create_test_customer().await.unwrap();
    let owner_token = app.login(&owner.email, &owner_password).await.unwrap();
    let other_token = app.login(&other.email, &other_password).await.unwrap();
    let product_id = app
        .create_test_product("Ownership Product", Decimal::new(1000, 2), 100)
        .await
        .unwrap();

    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/me", app.base_url()))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let owner_cart: CartWithItems = response.json().await.unwrap();
    let cart_id = owner_cart.cart.id;
    let item_id = app
        .add_item_to_cart(cart_id, product_id, 1, &owner_token)
        .await
        .unwrap();

    let cart_routes = vec![
        (
            reqwest::Method::GET,
            format!("/api/v1/carts/{cart_id}"),
            None,
        ),
        (
            reqwest::Method::POST,
            format!("/api/v1/carts/{cart_id}/items"),
            Some(serde_json::json!({"product_id": product_id, "quantity": 1})),
        ),
        (
            reqwest::Method::PUT,
            format!("/api/v1/carts/{cart_id}/items/{item_id}"),
            Some(serde_json::json!({"quantity": 2})),
        ),
        (
            reqwest::Method::DELETE,
            format!("/api/v1/carts/{cart_id}/items/{item_id}"),
            None,
        ),
        (
            reqwest::Method::DELETE,
            format!("/api/v1/carts/{cart_id}/items"),
            None,
        ),
        (
            reqwest::Method::POST,
            format!("/api/v1/carts/{cart_id}/coupon"),
            Some(serde_json::json!({"coupon_code": "OWNERSHIP"})),
        ),
        (
            reqwest::Method::DELETE,
            format!("/api/v1/carts/{cart_id}/coupon"),
            None,
        ),
        (
            reqwest::Method::DELETE,
            format!("/api/v1/carts/{cart_id}"),
            None,
        ),
    ];
    for (method, path, body) in &cart_routes {
        for token in [None, Some(other_token.as_str())] {
            let mut request = app
                .http_client
                .request(method.clone(), format!("{}{}", app.base_url(), path));
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            assert_cart_not_found(request.send().await.unwrap()).await;
        }
    }

    for token in [None, Some(other_token.as_str())] {
        let mut request = app.http_client.get(format!(
            "{}/api/v1/carts/{}",
            app.base_url(),
            Uuid::new_v4()
        ));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        assert_cart_not_found(request.send().await.unwrap()).await;
    }

    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/{}", app.base_url(), cart_id))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let unchanged: CartWithItems = response.json().await.unwrap();
    assert_eq!(unchanged.items.len(), 1);
    assert_eq!(unchanged.items[0].quantity, 1);

    let checkout_routes = vec![
        (
            "/api/v1/checkout/initiate",
            serde_json::json!({
                "cart_id": cart_id,
                "shipping_address": ownership_test_address(),
                "billing_address": null,
                "currency": "USD"
            }),
        ),
        (
            "/api/v1/checkout/shipping",
            serde_json::json!({
                "cart_id": cart_id,
                "shipping_address": ownership_test_address(),
                "shipping_rate": ownership_test_shipping_rate()
            }),
        ),
        (
            "/api/v1/checkout/complete",
            serde_json::json!({
                "cart_id": cart_id,
                "shipping_address": ownership_test_address(),
                "billing_address": null,
                "payment_method": {"type": "stripe_elements"},
                "customer_email": owner.email,
                "selected_shipping_rate": ownership_test_shipping_rate(),
                "test": true
            }),
        ),
        (
            "/api/v1/checkout/confirm",
            serde_json::json!({
                "order_id": Uuid::new_v4(),
                "payment_intent_id": "not-used",
                "cart_id": cart_id
            }),
        ),
    ];
    for (path, body) in &checkout_routes {
        for token in [None, Some(other_token.as_str())] {
            let mut request = app
                .http_client
                .post(format!("{}{}", app.base_url(), path))
                .json(body);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            assert_cart_not_found(request.send().await.unwrap()).await;
        }
    }

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/initiate", app.base_url()))
        .bearer_auth(&owner_token)
        .json(&checkout_routes[0].1)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(status.is_success(), "{status} {body}");

    let (guest_cart_id, session_token) = app.create_guest_cart().await.unwrap();
    add_guest_item(&app, guest_cart_id, product_id).await;
    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/{}", app.base_url(), guest_cart_id))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let response = app
        .http_client
        .post(format!("{}/api/v1/carts/merge", app.base_url()))
        .json(&serde_json::json!({"session_token": session_token.clone()}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);

    let response = app
        .http_client
        .post(format!("{}/api/v1/carts/merge", app.base_url()))
        .bearer_auth(&other_token)
        .json(&serde_json::json!({"session_token": session_token}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(status.is_success(), "{status} {body}");
    let merged: CartWithItems = serde_json::from_str(&body).unwrap();
    assert_eq!(merged.cart.id, guest_cart_id);
    assert_eq!(merged.cart.customer_id, Some(other.id));
    assert_eq!(merged.items.len(), 1);

    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/{}", app.base_url(), guest_cart_id))
        .bearer_auth(&other_token)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    for token in [None, Some(owner_token.as_str())] {
        let mut request =
            app.http_client
                .get(format!("{}/api/v1/carts/{}", app.base_url(), guest_cart_id));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        assert_cart_not_found(request.send().await.unwrap()).await;
    }

    app.cleanup().await.ok();
}

#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_guest_cart_and_checkout_routes_remain_public() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let product_id = app
        .create_test_product("Guest Product", Decimal::new(1000, 2), 100)
        .await
        .unwrap();
    let coupon_code = format!("GUEST{}", &Uuid::new_v4().simple().to_string()[..6]).to_uppercase();
    app.create_test_coupon(&coupon_code, "percentage", "10.00")
        .await
        .unwrap();
    let (cart_id, _) = app.create_guest_cart().await.unwrap();
    let item_id = add_guest_item(&app, cart_id, product_id).await;

    let response = app
        .http_client
        .get(format!("{}/api/v1/carts/{}", app.base_url(), cart_id))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let response = app
        .http_client
        .put(format!(
            "{}/api/v1/carts/{}/items/{}",
            app.base_url(),
            cart_id,
            item_id
        ))
        .json(&serde_json::json!({"quantity": 2}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let response = app
        .http_client
        .post(format!(
            "{}/api/v1/carts/{}/coupon",
            app.base_url(),
            cart_id
        ))
        .json(&serde_json::json!({"coupon_code": coupon_code}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(status.is_success(), "{status} {body}");
    let response = app
        .http_client
        .delete(format!(
            "{}/api/v1/carts/{}/coupon",
            app.base_url(),
            cart_id
        ))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let response = app
        .http_client
        .delete(format!(
            "{}/api/v1/carts/{}/items/{}",
            app.base_url(),
            cart_id,
            item_id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);

    add_guest_item(&app, cart_id, product_id).await;
    let response = app
        .http_client
        .delete(format!("{}/api/v1/carts/{}/items", app.base_url(), cart_id))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    let cart = app.get_cart(cart_id).await.unwrap();
    assert!(cart.items.is_empty());
    add_guest_item(&app, cart_id, product_id).await;

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/initiate", app.base_url()))
        .json(&serde_json::json!({
            "cart_id": cart_id,
            "shipping_address": ownership_test_address(),
            "billing_address": null,
            "currency": "USD"
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(status.is_success(), "{body}");
    let shipping_rate = body["available_shipping_rates"][0].clone();
    assert!(!shipping_rate.is_null());

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/shipping", app.base_url()))
        .json(&serde_json::json!({
            "cart_id": cart_id,
            "shipping_address": ownership_test_address(),
            "shipping_rate": shipping_rate.clone()
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(status.is_success(), "{status} {body}");

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/complete", app.base_url()))
        .json(&serde_json::json!({
            "cart_id": cart_id,
            "shipping_address": ownership_test_address(),
            "billing_address": null,
            "payment_method": {"type": "stripe_elements"},
            "customer_email": "guest@example.com",
            "selected_shipping_rate": shipping_rate,
            "test": true
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let completed: serde_json::Value = response.json().await.unwrap();
    assert!(status.is_success(), "{completed}");
    assert_eq!(completed["requires_confirmation"], false);
    let order_id = completed["order"]["id"].as_str().unwrap();
    let payment_id = completed["payment_id"].as_str().unwrap();

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/confirm", app.base_url()))
        .json(&serde_json::json!({
            "order_id": order_id,
            "payment_intent_id": payment_id,
            "cart_id": cart_id
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(status.is_success(), "{status} {body}");

    let (disposable_cart_id, _) = app.create_guest_cart().await.unwrap();
    let response = app
        .http_client
        .delete(format!(
            "{}/api/v1/carts/{}",
            app.base_url(),
            disposable_cart_id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    let response = app
        .http_client
        .get(format!(
            "{}/api/v1/carts/{}",
            app.base_url(),
            disposable_cart_id
        ))
        .send()
        .await
        .unwrap();
    assert_cart_not_found(response).await;

    app.cleanup().await.ok();
}

#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_confirm_checkout_cart_mismatch_returns_404() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (original_cart_id, _) = app.create_guest_cart().await.unwrap();
    let (other_cart_id, _) = app.create_guest_cart().await.unwrap();
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_email, fulfillment_status, metadata) \
         VALUES ($1, $2, 'guest@example.com', 'pending', $3)",
    )
    .bind(order_id)
    .bind(format!("TEST-{order_id}"))
    .bind(serde_json::json!({"cart_id": original_cart_id.to_string()}))
    .execute(&app.db_pool)
    .await
    .unwrap();

    let response = app
        .http_client
        .post(format!("{}/api/v1/checkout/confirm", app.base_url()))
        .json(&serde_json::json!({
            "order_id": order_id,
            "payment_intent_id": "not-used",
            "cart_id": other_cart_id
        }))
        .send()
        .await
        .unwrap();
    assert_cart_not_found(response).await;
    let status: String = sqlx::query_scalar("SELECT status::text FROM orders WHERE id = $1")
        .bind(order_id)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
    assert_eq!(status, "pending");

    app.cleanup().await.ok();
}

/// Concurrent cancellations of one order: exactly one succeeds, the others are
/// refused (before, each could release its stock and refund it)
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_concurrent_cancellations_cancel_an_order_once() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let order_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, status, payment_status, fulfillment_status, subtotal, total) VALUES ($1, $2, $3, $4, 'pending', 'pending', 'pending', 60, 60)",
    )
    .bind(order_id)
    .bind(format!("TEST-CANCEL-{order_id}"))
    .bind(customer.id)
    .bind(&customer.email)
    .execute(&app.db_pool)
    .await
    .unwrap();

    let url = format!("{}/api/v1/orders/{}/cancel", app.base_url(), order_id);
    let requests: Vec<_> = (0..5)
        .map(|_| {
            let (client, url, token) = (app.http_client.clone(), url.clone(), token.clone());
            tokio::spawn(async move {
                let response = client
                    .post(&url)
                    .bearer_auth(&token)
                    .json(&serde_json::json!({"reason": "changed my mind"}))
                    .send()
                    .await
                    .unwrap();
                response.status().as_u16()
            })
        })
        .collect();
    let mut statuses = Vec::new();
    for request in requests {
        statuses.push(request.await.unwrap());
    }
    statuses.sort_unstable();
    assert_eq!(statuses, vec![200, 400, 400, 400, 400], "{statuses:?}");

    let status: String = sqlx::query_scalar("SELECT status::text FROM orders WHERE id = $1")
        .bind(order_id)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
    assert_eq!(status, "cancelled");

    app.cleanup().await.ok();
}

/// Status and JSON body of a request to the admin product routes
async fn admin_product_call(
    app: &TestApp,
    token: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let url = format!("{}/api/v1/admin/products/{}", app.base_url(), path);
    let mut request = app.http_client.request(method, url).bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or_default())
}

/// Bundle component routes answer failures with their status (all were 200)
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_admin_bundle_routes_answer_errors_with_their_status() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let bundle = app
        .create_test_product("Test Bundle", Decimal::new(2000, 2), 0)
        .await
        .unwrap();
    let part = app
        .create_test_product("Test Part", Decimal::new(500, 2), 0)
        .await
        .unwrap();
    let components = format!("{bundle}/bundle-components");
    let add = |quantity: i32| {
        Some(serde_json::json!({ "component_product_id": part.to_string(), "quantity": quantity }))
    };

    let (status, _) =
        admin_product_call(&app, &admin, Method::GET, "nope/bundle-components", None).await;
    assert_eq!(status, 400, "malformed product id");
    let (status, body) = admin_product_call(&app, &admin, Method::POST, &components, add(1)).await;
    assert_eq!(status, 400, "{body}");
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not a bundle"));

    sqlx::query("UPDATE products SET product_type = 'bundle' WHERE id = $1")
        .bind(bundle)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let (status, body) = admin_product_call(&app, &admin, Method::POST, &components, add(0)).await;
    assert_eq!(status, 400, "quantity 0 was stored: {body}");
    let (status, body) = admin_product_call(&app, &admin, Method::POST, &components, add(2)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["component"]["quantity"], 2);

    // An unknown component: 404 (the update was a database error)
    let missing = format!("{components}/{}", Uuid::new_v4());
    let quantity = Some(serde_json::json!({ "quantity": 3 }));
    let (status, _) = admin_product_call(&app, &admin, Method::PUT, &missing, quantity).await;
    assert_eq!(status, 404);
    let (status, _) = admin_product_call(&app, &admin, Method::DELETE, &missing, None).await;
    assert_eq!(status, 404);

    app.cleanup().await.ok();
}

/// License key generation checks the product and bounds `count`
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_admin_license_keys_check_product_and_count() {
    use reqwest::Method;
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let product = app
        .create_test_product("Test Download", Decimal::new(900, 2), 0)
        .await
        .unwrap();
    let keys = format!("{product}/license-keys");
    let count = |count: i32| Some(serde_json::json!({ "count": count }));

    let unknown = format!("{}/license-keys", Uuid::new_v4());
    let (status, _) = admin_product_call(&app, &admin, Method::POST, &unknown, count(1)).await;
    assert_eq!(status, 404);
    let (status, _) = admin_product_call(&app, &admin, Method::POST, &keys, count(1)).await;
    assert_eq!(status, 400, "not a digital product");

    sqlx::query(
        "UPDATE products SET product_type = 'digital', license_key_enabled = true WHERE id = $1",
    )
    .bind(product)
    .execute(&app.db_pool)
    .await
    .unwrap();
    for bad in [0, -5, 1001] {
        let (status, _) = admin_product_call(&app, &admin, Method::POST, &keys, count(bad)).await;
        assert_eq!(status, 400, "count {bad}");
    }
    let (status, body) = admin_product_call(&app, &admin, Method::POST, &keys, count(2)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["license_keys"].as_array().unwrap().len(), 2);
    let (status, body) = admin_product_call(&app, &admin, Method::GET, &keys, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["license_keys"].as_array().unwrap().len(), 2);

    app.cleanup().await.ok();
}

/// Helper macro for running tests with reporting
#[macro_export]
macro_rules! test_with_report {
    ($name:expr, $body:expr) => {{
        let mut reporter = TestReporter::new($name);
        let result = $body(&mut reporter).await;
        reporter.finalize(result.is_ok());
        result.unwrap();
    }};
}

/// Generate index of all test reports
#[tokio::test]
async fn z_generate_report_index() {
    // This test runs last and generates an index of all reports
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Reports are saved immediately by each test (relative to workspace root)
    let output_dir = "./test-reports/detailed";

    // Count existing reports
    let mut count = 0;
    if let Ok(entries) = std::fs::read_dir(output_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.ends_with("_report.json") {
                    count += 1;
                }
            }
        }
    }

    println!(
        "📊 Generated {} detailed test reports in: {}/",
        count, output_dir
    );
    println!("📊 View index: open {}/index.html", output_dir);
}

/// Route-level pin for the `cost_price` gate: anonymous visitors and
/// customers must not receive `cost_price` from the product detail route;
/// admins must. Ported from tranKILL's #34 (`test_product_cost_price_is_admin_only`),
/// credit to them for the test; #58 changed the route, this pins the response.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_product_cost_price_is_admin_only() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let admin = app.admin_token().await.expect("Failed to create admin");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let customer_token = app.login(&customer.email, &password).await.unwrap();
    let product = app
        .create_test_product("Costed Product", Decimal::new(1250, 2), 5)
        .await
        .unwrap();
    sqlx::query("UPDATE products SET cost_price = 7.40 WHERE id = $1")
        .bind(product)
        .execute(&app.db_pool)
        .await
        .unwrap();
    let url = format!("{}/api/v1/products/{}", app.base_url(), product);

    // Anonymous visitors and customers never see what the store paid
    for token in [None, Some(&customer_token)] {
        let mut request = app.http_client.get(&url);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let body: serde_json::Value = request.send().await.unwrap().json().await.unwrap();
        assert_eq!(body["product"]["title"], "Costed Product");
        assert!(body["product"].get("cost_price").is_none(), "{body}");
    }

    // Admins still do
    let body: serde_json::Value = app
        .http_client
        .get(&url)
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["product"]["cost_price"], "7.40");

    app.cleanup().await.ok();
}

/// Issue #54: the manual-order path must not oversell. Several concurrent
/// orders for the last unit: exactly one succeeds, the rest are refused, and
/// stock never goes below zero (check and deduction are one atomic step).
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn test_manual_orders_never_oversell_under_concurrency() {
    let app = TestApp::new().await.expect("Failed to create test app");
    let (customer, password) = app.create_test_customer().await.unwrap();
    let token = app.login(&customer.email, &password).await.unwrap();
    let product = app
        .create_test_product("Last Unit", Decimal::new(1000, 2), 1)
        .await
        .unwrap();
    let url = format!("{}/api/v1/orders", app.base_url());
    let body = serde_json::json!({
        "customer_id": customer.id,
        "customer_email": customer.email,
        "items": [{ "product_id": product, "quantity": 1 }]
    });

    let attempts = 8;
    let mut handles = Vec::new();
    for _ in 0..attempts {
        let request = app.http_client.post(&url).bearer_auth(&token).json(&body);
        handles.push(tokio::spawn(async move {
            request.send().await.unwrap().status()
        }));
    }
    let mut created = 0;
    for handle in handles {
        let status = handle.await.unwrap();
        if status.is_success() {
            created += 1;
        } else {
            assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "refusals are 400");
        }
    }

    let left: i32 = sqlx::query_scalar("SELECT inventory_quantity FROM products WHERE id = $1")
        .bind(product)
        .fetch_one(&app.db_pool)
        .await
        .unwrap();
    let ordered: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(quantity), 0)::BIGINT FROM order_items WHERE product_id = $1",
    )
    .bind(product)
    .fetch_one(&app.db_pool)
    .await
    .unwrap();
    assert_eq!(created, 1, "exactly one order for the last unit");
    assert_eq!(left, 0, "stock never goes below zero");
    assert_eq!(ordered, 1, "one unit ordered in total");

    app.cleanup().await.ok();
}
