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

//! The legacy write endpoints are gone from the router: each one answers
//! 404/405 even to an authenticated customer or admin, while the routes that
//! replaced or survived them are still mounted.
//!
//! These tests mount the real `/api/v1` router in-process with a lazily
//! connected pool, so no database is needed: routing and the admin check on
//! refunds are decided before any query runs.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use reqwest::{Method, StatusCode};
use sqlx::PgPool;
use tokio::net::TcpListener;
use uuid::Uuid;

use rcommerce_api::state::{AppState, AppStateParams};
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

const JWT_SECRET: &str = "test-secret-do-not-use-in-production-32-bytes";

/// A full AppState over a pool that never connects (nothing here reaches the
/// database before routing or the role check answers).
async fn lazy_app_state() -> AppState {
    let url = std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres@localhost/rcommerce_test".to_string());
    let db_pool = PgPool::connect_lazy(&url).expect("lazy pool");
    let db = Database::new(db_pool.clone());

    let mut core_config = Config::default();
    core_config.security.jwt.secret = JWT_SECRET.to_string();

    let product_service = ProductService::new(ProductRepository::new(db.clone()));
    let customer_service = CustomerService::new(CustomerRepository::new(db.clone()));
    let auth_service = AuthService::new(core_config);

    let cart_repo: Arc<dyn rcommerce_core::repository::CartRepository> =
        Arc::new(PgCartRepository::new(db_pool.clone()));
    let coupon_repo: Arc<dyn rcommerce_core::repository::CouponRepository> =
        Arc::new(PgCouponRepository::new(db_pool.clone()));
    let coupon_service = CouponService::new(coupon_repo.clone(), cart_repo.clone());
    let cart_service = Arc::new(
        CartService::new(
            cart_repo.clone(),
            coupon_repo.clone(),
            Arc::new(coupon_service.clone()),
        )
        .with_database(db.clone()),
    );

    // No gateways at all: nothing can be charged or acknowledged here.
    let payment_service = PaymentService::new("stripe".to_string());

    let inventory_service = Arc::new(InventoryService::new(
        db.clone(),
        InventoryConfig::default(),
    ));
    let gateway = || StripeGateway::new("sk_test_dummy".to_string(), "whsec_dummy".to_string());
    let order_service = Arc::new(OrderService::new(
        db.clone(),
        Box::new(gateway()),
        inventory_service.as_ref().clone(),
        OrderEventDispatcher::new(),
    ));
    let tax_service = Arc::new(rcommerce_core::tax::DefaultTaxService::new(db_pool.clone()));
    let shipping_factory = Arc::new(ShippingProviderFactory::new());
    let checkout_service = Arc::new(CheckoutService::new(
        cart_service.clone(),
        tax_service.clone(),
        order_service.clone(),
        Arc::new(gateway()),
        shipping_factory.clone(),
        CheckoutConfig::default(),
    ));
    let file_upload_service = FileUploadService::new_local(
        std::path::PathBuf::from("./test_uploads_removed_routes"),
        "http://localhost:8080/uploads".to_string(),
    )
    .expect("local upload service");

    let params = AppStateParams::new(
        product_service,
        customer_service,
        auth_service,
        db,
        None,
        PostgresApiKeyRepository::new(db_pool.clone()),
        PostgresSubscriptionRepository::new(db_pool),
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
    );
    AppState::new(params).await
}

struct Api {
    state: AppState,
    base: String,
    client: reqwest::Client,
}

impl Api {
    async fn start() -> Self {
        let state = lazy_app_state().await;
        let app = Router::new()
            .nest("/api/v1", rcommerce_api::server::api_routes(state.clone()))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .no_proxy()
            .build()
            .unwrap();
        Self {
            state,
            base: format!("http://{addr}/api/v1"),
            client,
        }
    }

    fn token(&self, role: CustomerRole) -> String {
        self.state
            .auth_service
            .generate_access_token(Uuid::new_v4(), "actor@example.com", &role)
            .expect("access token")
    }

    async fn call(&self, method: Method, path: &str, token: Option<&str>) -> StatusCode {
        self.call_with_body(method, path, token, "{}").await
    }

    async fn call_with_body(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: &'static str,
    ) -> StatusCode {
        let mut request = self
            .client
            .request(method, format!("{}{}", self.base, path))
            .header("content-type", "application/json")
            .body(body);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        request.send().await.expect("request").status()
    }

    /// The route must not exist for anyone. Authenticated customers and admins
    /// get 404 (no such path) or 405 (path exists, method gone). Anonymous
    /// callers may additionally see 401 when the path still exists for another
    /// method, because the auth layer answers before the method fallback.
    async fn assert_gone(&self, method: Method, path: &str) {
        let anonymous = self.call(method.clone(), path, None).await;
        assert!(
            matches!(
                anonymous,
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::UNAUTHORIZED
            ),
            "{method} {path} anonymously: expected 401/404/405, got {anonymous}"
        );
        let customer = self.token(CustomerRole::Customer);
        let admin = self.token(CustomerRole::Admin);
        for (who, token) in [("customer", &customer), ("admin", &admin)] {
            let status = self.call(method.clone(), path, Some(token)).await;
            assert!(
                matches!(
                    status,
                    StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
                ),
                "{method} {path} as {who}: expected 404/405, got {status}"
            );
        }
    }
}

#[tokio::test]
async fn post_orders_is_not_routed() {
    let api = Api::start().await;
    api.assert_gone(Method::POST, "/orders").await;
    // The path itself is still served for reads (the admin UI lists orders).
    let customer = api.token(CustomerRole::Customer);
    let status = api.call(Method::GET, "/orders", Some(&customer)).await;
    assert!(
        !matches!(
            status,
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ),
        "GET /orders must still be routed, got {status}"
    );
}

#[tokio::test]
async fn post_payments_is_not_routed() {
    let api = Api::start().await;
    api.assert_gone(Method::POST, "/payments").await;
}

#[tokio::test]
async fn post_payments_complete_is_not_routed() {
    let api = Api::start().await;
    api.assert_gone(
        Method::POST,
        &format!("/payments/{}/complete", Uuid::new_v4()),
    )
    .await;
    api.assert_gone(Method::POST, "/payments/stripe:pi_123/complete")
        .await;
}

#[tokio::test]
async fn post_payments_methods_is_not_routed() {
    let api = Api::start().await;
    api.assert_gone(Method::POST, "/payments/methods").await;
}

#[tokio::test]
async fn post_payment_methods_is_not_routed() {
    let api = Api::start().await;
    api.assert_gone(Method::POST, "/payment-methods").await;
}

#[tokio::test]
async fn get_customer_payment_methods_is_not_routed() {
    let api = Api::start().await;
    api.assert_gone(
        Method::GET,
        &format!("/customers/{}/payment-methods", Uuid::new_v4()),
    )
    .await;
}

#[tokio::test]
async fn delete_payment_method_is_not_routed() {
    let api = Api::start().await;
    api.assert_gone(Method::DELETE, "/payment-methods/tok_123")
        .await;
}

#[tokio::test]
async fn refund_route_still_requires_admin() {
    let api = Api::start().await;
    let path = format!("/payments/{}/refund", Uuid::new_v4());
    let body = r#"{"reason":"customer_request"}"#;

    let anonymous = api.call_with_body(Method::POST, &path, None, body).await;
    assert_eq!(anonymous, StatusCode::UNAUTHORIZED);

    let customer = api.token(CustomerRole::Customer);
    let as_customer = api
        .call_with_body(Method::POST, &path, Some(&customer), body)
        .await;
    assert_eq!(as_customer, StatusCode::FORBIDDEN);

    // An admin passes the role check; what follows is the payment lookup
    // (not found or, without a database, a server error), never 401/403/404.
    let admin = api.token(CustomerRole::Admin);
    let as_admin = api
        .call_with_body(Method::POST, &path, Some(&admin), body)
        .await;
    assert!(
        !matches!(
            as_admin,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::METHOD_NOT_ALLOWED
        ),
        "admin refund must reach the handler, got {as_admin}"
    );
}

#[tokio::test]
async fn webhooks_for_an_unregistered_gateway_are_rejected() {
    let api = Api::start().await;
    // No gateway is registered under "mock" (a release build has none to
    // register), so the webhook route cannot acknowledge anything for it.
    let status = api.call(Method::POST, "/webhooks/mock", None).await;
    assert!(
        status.is_client_error(),
        "webhook for an unknown gateway must be rejected, got {status}"
    );
}
