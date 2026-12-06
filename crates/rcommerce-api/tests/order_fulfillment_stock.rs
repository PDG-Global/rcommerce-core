//! Route-level test: a real shipment through the admin fulfillment route ends
//! the committed stock claim, and a later full refund does not restock goods
//! that already shipped (available must not rise).
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; skips gracefully without it.
use std::sync::Arc;

use axum::{extract::State, Extension, Json};
use rcommerce_api::middleware::JwtAuth;
use rcommerce_api::routes::order::{create_fulfillment, CreateFulfillmentRequest};
use rcommerce_api::state::{AppState, AppStateParams};
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::payment::agnostic::PaymentService;
use rcommerce_core::payment::gateways::MockPaymentGateway;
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
use sqlx::PgPool;
use uuid::Uuid;

fn test_db_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres@localhost:5432/rcommerce_scratch".to_string())
}

async fn test_pool() -> Option<PgPool> {
    let url = test_db_url();
    let pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Skipping fulfillment-stock test: cannot connect to {url}: {e}");
            return None;
        }
    };
    if let Err(e) = rcommerce_core::ensure_test_migrations(&pool).await {
        eprintln!("Skipping fulfillment-stock test: migration failed: {e}");
        return None;
    }
    Some(pool)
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

fn admin() -> JwtAuth {
    JwtAuth {
        customer_id: Uuid::new_v4(),
        email: "admin@example.com".to_string(),
        permissions: vec!["admin".to_string()],
    }
}

async fn levels(pool: &PgPool, product_id: Uuid, location_id: Uuid) -> (i32, i32) {
    sqlx::query_as::<_, (i32, i32)>(
        "SELECT available_quantity, reserved_quantity FROM inventory_levels \
         WHERE product_id = $1 AND location_id = $2 AND variant_id IS NULL",
    )
    .bind(product_id)
    .bind(location_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn ship_through_admin_route_then_full_refund_does_not_restock() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let mut payment_service = PaymentService::new("mock".to_string());
    payment_service.register_gateway("mock".to_string(), Box::new(MockPaymentGateway::new()));
    let state = test_app_state(pool.clone(), payment_service).await;

    // Seed a product/location with 10 units, a paid order of 2 units, and a
    // committed reservation; levels reflect the commit (available 8, reserved 2).
    let product_id = Uuid::new_v4();
    let location_id = Uuid::new_v4();
    let order_id = Uuid::new_v4();
    let reservation_id = Uuid::new_v4();
    let customer_id = Uuid::new_v4();
    sqlx::query("INSERT INTO customers (id, email, first_name, last_name, currency) VALUES ($1, $2, 'Test', 'Buyer', 'USD')")
        .bind(customer_id)
        .bind(format!("fulfill-{customer_id}@example.com"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO products (id, title, slug, price, inventory_quantity) VALUES ($1, 'Fulfill Test', $2, 10, 10)")
        .bind(product_id)
        .bind(format!("fulfill-{product_id}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Fulfill WH', $2)")
        .bind(location_id)
        .bind(format!("FUL-{}", &location_id.to_string()[..8]))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO inventory_levels (product_id, location_id, available_quantity, reserved_quantity) VALUES ($1, $2, 8, 2)")
        .bind(product_id)
        .bind(location_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, status, payment_status, fulfillment_status) VALUES ($1, $2, $3, 'fulfill@example.com', 'USD', 20, 20, 'confirmed', 'paid', 'pending')")
        .bind(order_id)
        .bind(format!("FUL-{order_id}"))
        .bind(customer_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO order_items (order_id, product_id, title, quantity, price, total) VALUES ($1, $2, 'Fulfill Test', 2, 10, 20)")
        .bind(order_id)
        .bind(product_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO payments (id, order_id, amount, currency, status, gateway, gateway_payment_id) VALUES ($1, $2, 20, 'USD', 'paid', 'mock', $3)")
        .bind(Uuid::new_v4())
        .bind(order_id)
        .bind(format!("intent_fulfill_{order_id}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO stock_reservations (id, product_id, location_id, order_id, quantity, status, expires_at) VALUES ($1, $2, $3, $4, 2, 'committed', NOW() + INTERVAL '30 minutes')")
        .bind(reservation_id)
        .bind(product_id)
        .bind(location_id)
        .bind(order_id)
        .execute(&pool)
        .await
        .unwrap();

    // Real shipment through the admin route.
    let (status, _body) = create_fulfillment(
        State(state.clone()),
        Extension(admin()),
        axum::extract::Path(order_id),
        Json(CreateFulfillmentRequest {
            carrier: "dhl".to_string(),
            tracking_number: "1234567890".to_string(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(status, axum::http::StatusCode::CREATED);

    // Shipping ended the claim: reserved 0, available unchanged at 8.
    assert_eq!(levels(&pool, product_id, location_id).await, (8, 0));
    let res_status: String =
        sqlx::query_scalar("SELECT status::text FROM stock_reservations WHERE id = $1")
            .bind(reservation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(res_status, "fulfilled");

    // A later full refund must NOT restock shipped goods: available stays 8.
    let payment_id: Uuid =
        sqlx::query_scalar("SELECT id FROM payments WHERE order_id = $1 LIMIT 1")
            .bind(order_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("UPDATE payments SET status = 'refunded' WHERE id = $1")
        .bind(payment_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO refunds (id, payment_id, order_id, amount, currency, reason, status, gateway_refund_id, settled_at, created_at, updated_at) VALUES ($1, $2, $3, 20, 'USD', 'test', 'refunded', $4, NOW(), NOW(), NOW())")
        .bind(Uuid::new_v4())
        .bind(payment_id)
        .bind(order_id)
        .bind(format!("refund_fulfill_{order_id}"))
        .execute(&pool)
        .await
        .unwrap();
    let _ = state
        .order_service
        .reconcile_order_refund(order_id)
        .await
        .unwrap();

    assert_eq!(levels(&pool, product_id, location_id).await, (8, 0));
    let product_stock: i32 =
        sqlx::query_scalar("SELECT inventory_quantity FROM products WHERE id = $1")
            .bind(product_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(product_stock, 10);
}
