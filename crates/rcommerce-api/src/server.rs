use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rcommerce_core::db::{job_names, run_exclusive};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;
use tower::Service;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn};

use crate::middleware::{
    admin_middleware, auth_middleware, optional_auth_middleware, rate_limit_middleware,
    security_headers_middleware, ClientIp, ClientIpResolver, RateLimiter,
};

use crate::state::{AppState, AppStateParams};
use rcommerce_core::cache::RedisPool;
use rcommerce_core::config::{CorsConfig, RateLimitConfig, TlsConfig};
use rcommerce_core::inventory::{InventoryConfig, InventoryService};
use rcommerce_core::notification::channels::email::SmtpConfig;
use rcommerce_core::order::lifecycle::OrderEventDispatcher;
use rcommerce_core::payment::agnostic::PaymentService;
use rcommerce_core::payment::gateways::airwallex::AirwallexGateway;
use rcommerce_core::payment::gateways::airwallex_agnostic::AirwallexAgnosticGateway;
use rcommerce_core::payment::gateways::alipay_agnostic::AliPayAgnosticGateway;
use rcommerce_core::payment::gateways::stripe::StripeGateway;
use rcommerce_core::payment::gateways::stripe_agnostic::StripeAgnosticGateway;
use rcommerce_core::payment::gateways::wechatpay_agnostic::WeChatPayAgnosticGateway;
#[cfg(feature = "mock-gateway")]
use rcommerce_core::payment::gateways::MockPaymentGateway;
use rcommerce_core::repository::{
    create_pool, CustomerRepository, Database, PgCartRepository, PgCouponRepository,
    PostgresApiKeyRepository, PostgresSubscriptionRepository, ProductRepository,
};
use rcommerce_core::services::{
    AuthService, BundleService, CartService, CheckoutConfig, CheckoutService, CouponService,
    CustomerService, OrderService, ProductService,
};
use rcommerce_core::shipping::ShippingProviderFactory;
use rcommerce_core::tax::DefaultTaxService;
use rcommerce_core::{Config, Result};
use std::sync::Arc;

pub async fn run(config: Config) -> Result<()> {
    // Check if TLS is enabled
    if config.tls.enabled {
        run_tls_server(config).await
    } else {
        run_http_server(config).await
    }
}

/// Run HTTP server (non-TLS mode)
async fn run_http_server(config: Config) -> Result<()> {
    let addr = SocketAddr::from((
        config
            .server
            .host
            .parse::<std::net::IpAddr>()
            .map_err(|e| rcommerce_core::Error::Config(format!("Invalid host: {}", e)))?,
        config.server.port,
    ));

    let app = build_app(&config).await?;

    info!("R Commerce API server listening on http://{}", addr);
    log_routes(&config);

    // Start server. Peer addresses feed the trusted-proxy-aware client IP
    // resolution used by the limiters and the API-key audit trail.
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| rcommerce_core::Error::Network(e.to_string()))?;

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .map_err(|e| rcommerce_core::Error::Network(e.to_string()))?;

    Ok(())
}

/// The HTTP application: one store, or one router per `[stores]` entry,
/// chosen by host name. Background loops (order sweeper, subscription
/// billing) start for each store.
pub async fn build_app(config: &Config) -> Result<Router> {
    let stores = config.expand_stores()?;
    if stores.is_empty() {
        let app_state = create_app_state(config).await?;
        spawn_abandoned_order_sweeper(config, &app_state);
        spawn_subscription_billing_loop(config, &app_state);
        spawn_state_cleanup(&app_state);
        Ok(build_router(
            app_state,
            None,
            &config.server.cors,
            &config.rate_limiting,
        ))
    } else {
        build_multi_store_router(config, stores).await
    }
}

/// One router per store, chosen by the request's host name. Per-IP rate
/// limiting applies once across all stores, so a client does not get a
/// separate budget per store.
async fn build_multi_store_router(
    config: &Config,
    stores: Vec<rcommerce_core::stores::StoreConfig>,
) -> Result<Router> {
    let store_rate_limit = RateLimitConfig {
        enabled: false,
        ..config.rate_limiting.clone()
    };
    let mut routers = HashMap::new();
    for store in stores {
        info!(
            "Store {} ({:?}): {}",
            store.definition.slug,
            store.definition.role,
            store.definition.hostnames.join(", ")
        );
        let app_state = create_app_state(&store.config).await?;
        spawn_abandoned_order_sweeper(&store.config, &app_state);
        spawn_subscription_billing_loop(&store.config, &app_state);
        spawn_state_cleanup(&app_state);
        let router = build_router(
            app_state,
            None,
            &store.config.server.cors,
            &store_rate_limit,
        );
        for host in store.definition.hostnames {
            routers.insert(host, router.clone());
        }
    }

    let dispatcher = StoreDispatcher {
        routers: Arc::new(routers),
        trust_forwarded_host: config.server.trust_forwarded_host,
    };
    let mut app = Router::new().fallback(move |request: Request<Body>| {
        let dispatcher = dispatcher.clone();
        async move { dispatcher.dispatch(request).await }
    });
    if config.rate_limiting.enabled {
        let limiter = RateLimiter::new(&config.rate_limiting);
        schedule_limiter_cleanup(limiter.clone());
        app = app.layer(middleware::from_fn_with_state(
            limiter,
            rate_limit_middleware,
        ));
    }
    // Outermost: the shared rate limiter runs before any store's router, so the
    // dispatcher resolves the client IP itself (each store's router does it again)
    let resolver = ClientIpResolver::from_config(&config.rate_limiting)
        .map_err(rcommerce_core::Error::Config)?;
    app = app.layer(middleware::from_fn_with_state(resolver, resolve_client_ip));
    Ok(app)
}

/// Client IP for the store dispatcher's layers, from the base configuration's
/// trusted proxies. Fails closed (403) like `client_ip_middleware`.
async fn resolve_client_ip(
    axum::extract::State(resolver): axum::extract::State<ClientIpResolver>,
    mut request: Request<Body>,
    next: middleware::Next,
) -> Response {
    match resolver.resolve_request(&request) {
        Ok(ip) => {
            request.extensions_mut().insert(ClientIp(ip));
            next.run(request).await
        }
        Err(err) => {
            warn!("Client IP resolution failed: {:?}", err);
            StatusCode::FORBIDDEN.into_response()
        }
    }
}

/// Routes each request to the store serving its host name
#[derive(Clone)]
struct StoreDispatcher {
    routers: Arc<HashMap<String, Router>>,
    trust_forwarded_host: bool,
}

impl StoreDispatcher {
    async fn dispatch(&self, request: Request<Body>) -> Response {
        let router = request_host(&request, self.trust_forwarded_host)
            .and_then(|host| self.routers.get(&host).cloned());
        match router {
            Some(mut router) => {
                let ready = std::future::poll_fn(|cx| {
                    Service::<Request<Body>>::poll_ready(&mut router, cx)
                })
                .await;
                match ready {
                    Ok(()) => match router.call(request).await {
                        Ok(response) => response,
                        Err(never) => match never {},
                    },
                    Err(never) => match never {},
                }
            }
            None => (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": { "message": "Unknown store", "code": 404, "category": "not_found" }
                })),
            )
                .into_response(),
        }
    }
}

/// The host name a request is for: `Host` (or the HTTP/2 authority), or the
/// first `X-Forwarded-Host` value when a trusted proxy sets it
fn request_host(request: &Request<Body>, trust_forwarded_host: bool) -> Option<String> {
    let headers = request.headers();
    let forwarded = trust_forwarded_host
        .then(|| headers.get("x-forwarded-host"))
        .flatten()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::to_string);
    let host = forwarded
        .or_else(|| {
            headers
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        })
        .or_else(|| request.uri().authority().map(|a| a.as_str().to_string()))?;
    let host = rcommerce_core::stores::normalize_hostname(&host);
    (!host.is_empty()).then_some(host)
}

/// Run HTTPS server with TLS
///
/// This implementation:
/// 1. Starts an HTTP server on port 80 for ACME challenges and redirects
/// 2. Sets up TLS configuration with rustls (TLS 1.3 only)
/// 3. Starts an HTTPS server on port 443
/// 4. Supports both manual certificates and Let's Encrypt
async fn run_tls_server(config: Config) -> Result<()> {
    if !config.stores.is_empty() {
        return Err(rcommerce_core::Error::Config(
            "Several stores need TLS terminated by a reverse proxy: set tls.enabled = false              and serve HTTP behind the proxy (see docs/deployment/multi-store.md)"
                .to_string(),
        ));
    }

    // Validate TLS configuration
    if let Err(e) = config.tls.validate() {
        return Err(rcommerce_core::Error::Config(format!(
            "TLS configuration error: {}",
            e
        )));
    }

    let https_addr = SocketAddr::from((
        config
            .server
            .host
            .parse::<std::net::IpAddr>()
            .map_err(|e| rcommerce_core::Error::Config(format!("Invalid host: {}", e)))?,
        config.tls.https_port,
    ));

    let http_addr = SocketAddr::from((
        config
            .server
            .host
            .parse::<std::net::IpAddr>()
            .map_err(|e| rcommerce_core::Error::Config(format!("Invalid host: {}", e)))?,
        config.tls.http_port,
    ));

    // Initialize application state
    let app_state = create_app_state(&config).await?;
    spawn_abandoned_order_sweeper(&config, &app_state);
    spawn_subscription_billing_loop(&config, &app_state);
    spawn_state_cleanup(&app_state);

    // Build main API router (HTTPS)
    let api_app = build_router(
        app_state.clone(),
        Some(config.tls.clone()),
        &config.server.cors,
        &config.rate_limiting,
    );

    // Build HTTP challenge router (HTTP port 80)
    let http_app = build_http_challenge_router(app_state.clone());

    info!("R Commerce API server starting with TLS enabled");
    info!("HTTPS server will listen on https://{}", https_addr);
    info!("HTTP challenge server will listen on http://{}", http_addr);
    log_routes(&config);

    // Start HTTP challenge server (port 80) - handles ACME challenges and redirects
    let http_listener = tokio::net::TcpListener::bind(http_addr)
        .await
        .map_err(|e| {
            rcommerce_core::Error::Network(format!(
            "Failed to bind HTTP port {}: {}. Note: Binding port 80 may require root privileges.",
            config.tls.http_port, e
        ))
        })?;

    let http_server = tokio::spawn(async move {
        if let Err(e) = axum::serve(http_listener, http_app).await {
            error!("HTTP challenge server error: {}", e);
        }
    });

    // Start HTTPS server based on certificate type
    let https_server = if config.tls.uses_lets_encrypt() {
        start_lets_encrypt_server(https_addr, api_app, &config.tls).await?
    } else {
        start_manual_tls_server(https_addr, api_app, &config.tls).await?
    };

    // Wait for both servers
    tokio::select! {
        _ = http_server => {
            warn!("HTTP challenge server terminated");
        }
        _ = https_server => {
            warn!("HTTPS server terminated");
        }
    }

    Ok(())
}

/// Start HTTPS server with manual certificates
async fn start_manual_tls_server(
    addr: SocketAddr,
    app: Router,
    tls_config: &TlsConfig,
) -> Result<tokio::task::JoinHandle<()>> {
    use axum_server::tls_rustls::RustlsConfig;

    let cert_file = tls_config.cert_file.as_ref().ok_or_else(|| {
        rcommerce_core::Error::Config("Certificate file not specified".to_string())
    })?;
    let key_file = tls_config.key_file.as_ref().ok_or_else(|| {
        rcommerce_core::Error::Config("Private key file not specified".to_string())
    })?;

    info!("Loading TLS certificates from {:?}", cert_file);

    // Load certificates using axum-server's RustlsConfig
    let rustls_config = RustlsConfig::from_pem_file(cert_file, key_file)
        .await
        .map_err(|e| {
            rcommerce_core::Error::Config(format!("Failed to load TLS certificates: {}", e))
        })?;

    info!("TLS certificates loaded successfully");
    info!("Starting HTTPS server with manual certificates on {}", addr);

    let handle = tokio::spawn(async move {
        if let Err(e) = axum_server::bind_rustls(addr, rustls_config)
            .serve(app.into_make_service_with_connect_info::<SocketAddr>())
            .await
        {
            error!("HTTPS server error: {}", e);
        }
    });

    Ok(handle)
}

/// Start HTTPS server with Let's Encrypt automatic certificates
#[cfg(feature = "letsencrypt")]
async fn start_lets_encrypt_server(
    addr: SocketAddr,
    app: Router,
    tls_config: &TlsConfig,
) -> Result<tokio::task::JoinHandle<()>> {
    use futures::StreamExt;
    use rustls_acme::caches::DirCache;
    use rustls_acme::AcmeConfig;

    let le_config = tls_config
        .lets_encrypt
        .as_ref()
        .ok_or_else(|| rcommerce_core::Error::Config("Let's Encrypt not configured".to_string()))?;

    info!(
        "Starting HTTPS server with Let's Encrypt for domains: {:?}",
        le_config.domains
    );

    // Prepare domains and contact email
    let domains: Vec<String> = le_config.domains.clone();
    let emails: Vec<String> = vec![format!("mailto:{}", le_config.email)];
    let cache_dir = le_config.cache_dir.clone();
    let use_staging = !le_config.use_staging; // rustls-acme uses `prod` flag, we use `use_staging`

    // Ensure cache directory exists
    if let Err(e) = tokio::fs::create_dir_all(&cache_dir).await {
        warn!("Failed to create cache directory: {}", e);
    }

    // Set up ACME configuration following rustls-acme example pattern
    let mut state = AcmeConfig::new(domains)
        .contact(emails)
        .cache(DirCache::new(cache_dir))
        .directory_lets_encrypt(use_staging)
        .state();

    let acceptor = state.axum_acceptor(state.default_rustls_config());

    // Spawn ACME event loop for certificate management
    tokio::spawn(async move {
        loop {
            match state.next().await {
                Some(Ok(ok)) => info!("ACME event: {:?}", ok),
                Some(Err(err)) => error!("ACME error: {:?}", err),
                None => {
                    warn!("ACME state stream ended");
                    break;
                }
            }
        }
    });

    info!("Let's Encrypt HTTPS server ready on {}", addr);

    let handle = tokio::spawn(async move {
        if let Err(e) = axum_server::bind(addr)
            .acceptor(acceptor)
            .serve(app.into_make_service_with_connect_info::<SocketAddr>())
            .await
        {
            error!("HTTPS server error: {}", e);
        }
    });

    Ok(handle)
}

/// Stub for when letsencrypt feature is disabled
#[cfg(not(feature = "letsencrypt"))]
async fn start_lets_encrypt_server(
    _addr: SocketAddr,
    _app: Router,
    _tls_config: &TlsConfig,
) -> Result<tokio::task::JoinHandle<()>> {
    Err(rcommerce_core::Error::Config(
        "Let's Encrypt support not compiled in. Rebuild with --features letsencrypt".to_string(),
    ))
}

/// Build HTTP challenge router for port 80
/// Handles ACME HTTP-01 challenges and redirects everything else to HTTPS
fn build_http_challenge_router(app_state: AppState) -> Router {
    Router::new()
        // ACME HTTP-01 challenge endpoint
        .route(
            "/.well-known/acme-challenge/{token}",
            get(handle_acme_challenge),
        )
        // Health check (also available on HTTP)
        .route("/health", get(health_check))
        // Redirect all other requests to HTTPS
        .fallback(handle_http_redirect)
        .with_state(app_state)
}

/// Handle ACME HTTP-01 challenge
async fn handle_acme_challenge(
    axum::extract::Path(token): axum::extract::Path<String>,
) -> impl axum::response::IntoResponse {
    info!("ACME challenge request for token: {}", token);

    // In a real implementation, this would look up the challenge response
    // from the Let's Encrypt manager based on the token
    // For now, return a placeholder response
    (
        axum::http::StatusCode::OK,
        format!("Challenge response for token: {}", token),
    )
}

/// Redirect HTTP requests to HTTPS, on the host the request named in its `Host`
/// header (or its URI); `X-Forwarded-Host` is not read, so a client can't choose
/// where it is sent
async fn handle_http_redirect(
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()));
    let Some(host) = host else {
        return (axum::http::StatusCode::BAD_REQUEST, "No host").into_response();
    };
    let path = uri.path();
    let query = uri.query().map(|q| format!("?{}", q)).unwrap_or_default();
    let https_url = format!("https://{}{}{}", host, path, query);

    (
        axum::http::StatusCode::MOVED_PERMANENTLY,
        [(axum::http::header::LOCATION, https_url)],
        "Redirecting to HTTPS...",
    )
        .into_response()
}

#[derive(Default, Clone)]
struct PaymentCredentials {
    stripe_secret_key: Option<String>,
    stripe_webhook_secret: Option<String>,
    airwallex_client_id: Option<String>,
    airwallex_api_key: Option<String>,
    airwallex_webhook_secret: Option<String>,
}

impl PaymentCredentials {
    fn resolve(config: &Config) -> Self {
        fn present(value: Option<String>) -> Option<String> {
            value.filter(|value| !value.trim().is_empty())
        }

        Self {
            stripe_secret_key: present(
                config
                    .payment
                    .stripe
                    .secret_key
                    .clone()
                    .or_else(|| env_fallback(config, "STRIPE_API_KEY")),
            ),
            stripe_webhook_secret: present(
                config
                    .payment
                    .stripe
                    .webhook_secret
                    .clone()
                    .or_else(|| env_fallback(config, "STRIPE_WEBHOOK_SECRET")),
            ),
            airwallex_client_id: present(
                config
                    .payment
                    .airwallex
                    .client_id
                    .clone()
                    .or_else(|| env_fallback(config, "AIRWALLEX_CLIENT_ID")),
            ),
            airwallex_api_key: present(
                config
                    .payment
                    .airwallex
                    .api_key
                    .clone()
                    .or_else(|| env_fallback(config, "AIRWALLEX_API_KEY")),
            ),
            airwallex_webhook_secret: present(
                config
                    .payment
                    .airwallex
                    .webhook_secret
                    .clone()
                    .or_else(|| env_fallback(config, "AIRWALLEX_WEBHOOK_SECRET")),
            ),
        }
    }
}

fn required_webhook_secret(
    gateway: &str,
    secret: &Option<String>,
    config_key: &str,
    env_var: &str,
) -> Result<String> {
    secret
        .as_ref()
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .ok_or_else(|| {
            rcommerce_core::Error::Config(format!(
                "{} is enabled but its webhook secret is missing or empty; set {} or {}",
                gateway, config_key, env_var
            ))
        })
}

fn stripe_webhook_secret(credentials: &PaymentCredentials) -> Result<String> {
    required_webhook_secret(
        "Stripe",
        &credentials.stripe_webhook_secret,
        "payment.stripe.webhook_secret",
        "STRIPE_WEBHOOK_SECRET",
    )
}

fn airwallex_webhook_secret(credentials: &PaymentCredentials) -> Result<String> {
    required_webhook_secret(
        "Airwallex",
        &credentials.airwallex_webhook_secret,
        "payment.airwallex.webhook_secret",
        "AIRWALLEX_WEBHOOK_SECRET",
    )
}

fn validate_enabled_gateway_webhook_secrets(
    config: &Config,
    credentials: &PaymentCredentials,
) -> Result<()> {
    if config.payment.stripe.enabled {
        stripe_webhook_secret(credentials)?;
    }
    if config.payment.airwallex.enabled {
        airwallex_webhook_secret(credentials)?;
    }
    Ok(())
}

/// Whether this build includes the mock payment gateway. It is compiled in
/// only with the `mock-gateway` cargo feature (development and test tooling);
/// a release build with default features cannot register it.
const MOCK_GATEWAY_AVAILABLE: bool = cfg!(feature = "mock-gateway");

const MOCK_GATEWAY_UNAVAILABLE: &str = "the mock payment gateway is not included in this build \
     (it requires the `mock-gateway` cargo feature, which is for development and test tooling \
     only); set payment.test_mode = false and select a real default gateway";

/// `payment.test_mode = true` registers the mock gateway, so it is only valid
/// in a build that contains it. Checked before anything else at startup.
fn validate_test_mode(config: &Config, mock_available: bool) -> Result<()> {
    if config.payment.test_mode && !mock_available {
        return Err(rcommerce_core::Error::Config(format!(
            "payment.test_mode = true is not supported by this build: {}",
            MOCK_GATEWAY_UNAVAILABLE
        )));
    }
    Ok(())
}

#[derive(Debug)]
enum LegacyGatewaySelection {
    Mock,
    Stripe {
        secret_key: String,
        webhook_secret: String,
    },
    Airwallex {
        client_id: String,
        api_key: String,
        webhook_secret: String,
    },
}

fn resolve_legacy_gateway(
    config: &Config,
    credentials: &PaymentCredentials,
) -> Result<LegacyGatewaySelection> {
    resolve_legacy_gateway_with(config, credentials, MOCK_GATEWAY_AVAILABLE)
}

fn resolve_legacy_gateway_with(
    config: &Config,
    credentials: &PaymentCredentials,
    mock_available: bool,
) -> Result<LegacyGatewaySelection> {
    match config.payment.default_gateway.as_str() {
        "mock" if !mock_available => Err(rcommerce_core::Error::Config(
            MOCK_GATEWAY_UNAVAILABLE.to_string(),
        )),
        "mock" if config.payment.test_mode => Ok(LegacyGatewaySelection::Mock),
        "mock" => Err(rcommerce_core::Error::Config(
            "The mock payment gateway requires payment.test_mode = true".to_string(),
        )),
        "stripe" => {
            if !config.payment.stripe.enabled {
                return Err(rcommerce_core::Error::Config(
                    "Stripe is selected as the default gateway but is not enabled".to_string(),
                ));
            }
            let secret_key = credentials.stripe_secret_key.clone().ok_or_else(|| {
                rcommerce_core::Error::Config(
                    "Stripe is selected but STRIPE_API_KEY/secret_key is missing".to_string(),
                )
            })?;
            let webhook_secret = stripe_webhook_secret(credentials)?;
            Ok(LegacyGatewaySelection::Stripe {
                secret_key,
                webhook_secret,
            })
        }
        "airwallex" => {
            if !config.payment.airwallex.enabled {
                return Err(rcommerce_core::Error::Config(
                    "Airwallex is selected as the default gateway but is not enabled".to_string(),
                ));
            }
            let client_id = credentials.airwallex_client_id.clone().ok_or_else(|| {
                rcommerce_core::Error::Config(
                    "Airwallex is selected but AIRWALLEX_CLIENT_ID/client_id is missing"
                        .to_string(),
                )
            })?;
            let api_key = credentials.airwallex_api_key.clone().ok_or_else(|| {
                rcommerce_core::Error::Config(
                    "Airwallex is selected but AIRWALLEX_API_KEY/api_key is missing".to_string(),
                )
            })?;
            let webhook_secret = airwallex_webhook_secret(credentials)?;
            Ok(LegacyGatewaySelection::Airwallex {
                client_id,
                api_key,
                webhook_secret,
            })
        }
        selected => Err(rcommerce_core::Error::Config(format!(
            "Unsupported checkout gateway '{}'; select stripe or airwallex \
             (or mock with test_mode = true in a build with the mock-gateway feature)",
            selected
        ))),
    }
}

fn build_legacy_gateway(
    selection: &LegacyGatewaySelection,
) -> Result<Box<dyn rcommerce_core::payment::PaymentGateway>> {
    Ok(match selection {
        #[cfg(feature = "mock-gateway")]
        LegacyGatewaySelection::Mock => Box::new(MockPaymentGateway::new()),
        #[cfg(not(feature = "mock-gateway"))]
        LegacyGatewaySelection::Mock => {
            return Err(rcommerce_core::Error::Config(
                MOCK_GATEWAY_UNAVAILABLE.to_string(),
            ))
        }
        LegacyGatewaySelection::Stripe {
            secret_key,
            webhook_secret,
        } => Box::new(StripeGateway::new(
            secret_key.clone(),
            webhook_secret.clone(),
        )),
        LegacyGatewaySelection::Airwallex {
            client_id,
            api_key,
            webhook_secret,
        } => Box::new(AirwallexGateway::new(
            client_id.clone(),
            api_key.clone(),
            webhook_secret.clone(),
        )),
    })
}

/// Register the mock gateway when `payment.test_mode` asks for it. Only a
/// build with the `mock-gateway` feature contains the gateway; elsewhere
/// `validate_test_mode` has already refused such a configuration.
#[cfg(feature = "mock-gateway")]
fn register_mock_gateway(payment_service: &mut PaymentService, config: &Config) {
    if config.payment.test_mode {
        payment_service.register_gateway("mock".to_string(), Box::new(MockPaymentGateway::new()));
        warn!("Mock payment gateway enabled (test mode)");
    }
}

#[cfg(not(feature = "mock-gateway"))]
fn register_mock_gateway(_payment_service: &mut PaymentService, _config: &Config) {}

fn refund_gateway(
    gateway: &str,
    config: &Config,
    credentials: &PaymentCredentials,
) -> Option<Arc<dyn rcommerce_core::payment::PaymentGateway>> {
    match gateway {
        #[cfg(feature = "mock-gateway")]
        "mock" if config.payment.test_mode => Some(Arc::new(MockPaymentGateway::new())),
        "stripe" if config.payment.stripe.enabled => Some(Arc::new(StripeGateway::new(
            credentials.stripe_secret_key.clone()?,
            credentials.stripe_webhook_secret.clone()?,
        ))),
        "airwallex" if config.payment.airwallex.enabled => Some(Arc::new(AirwallexGateway::new(
            credentials.airwallex_client_id.clone()?,
            credentials.airwallex_api_key.clone()?,
            credentials.airwallex_webhook_secret.clone()?,
        ))),
        _ => None,
    }
}

/// Create application state
async fn create_app_state(config: &Config) -> Result<AppState> {
    validate_test_mode(config, MOCK_GATEWAY_AVAILABLE)?;
    let payment_credentials = PaymentCredentials::resolve(config);
    validate_enabled_gateway_webhook_secrets(config, &payment_credentials)?;
    let legacy_gateway_selection = resolve_legacy_gateway(config, &payment_credentials)?;

    // Validate the trusted-proxy CIDRs before anything else touches them;
    // a typo here must fail startup, not silently disable proxy handling.
    if let Err(e) = config.rate_limiting.trusted_proxy_nets() {
        return Err(rcommerce_core::Error::Config(e));
    }

    // Initialize database connection
    info!("Connecting to PostgreSQL database...");
    let pool = create_pool(
        &config.database.host,
        config.database.port,
        &config.database.database,
        &config.database.username,
        &config.database.password,
        config.database.pool_size,
    )
    .await?;
    let db = Database::new(pool);

    // Initialize repositories
    let product_repo = ProductRepository::new(db.clone());
    let customer_repo = CustomerRepository::new(db.clone());
    let api_key_repo = PostgresApiKeyRepository::new(db.pool().clone());
    let subscription_repo = PostgresSubscriptionRepository::new(db.pool().clone());
    let coupon_repo = Arc::new(PgCouponRepository::new(db.pool().clone()));
    let cart_repo = Arc::new(PgCartRepository::new(db.pool().clone()));

    // Initialize services
    let product_service = ProductService::new(product_repo);
    let customer_service = CustomerService::new(customer_repo);
    let auth_service = AuthService::new(config.clone());
    let coupon_service = CouponService::new(coupon_repo.clone(), cart_repo.clone());
    let bundle_service = Arc::new(BundleService::new(db.clone()));
    let cart_service = CartService::new(
        cart_repo.clone(),
        coupon_repo.clone(),
        Arc::new(coupon_service.clone()),
    )
    .with_bundle_service(bundle_service.clone())
    .with_database(db.clone());

    // Initialize payment service with gateways
    let default_gateway = config.payment.default_gateway.clone();
    let mut payment_service = PaymentService::new(default_gateway);

    register_mock_gateway(&mut payment_service, config);

    // Register Stripe gateway if enabled and API key is available
    if config.payment.stripe.enabled {
        if let Some(stripe_key) = payment_credentials.stripe_secret_key.clone() {
            let webhook_secret = stripe_webhook_secret(&payment_credentials)?;
            let stripe_gateway = Box::new(StripeAgnosticGateway::new(stripe_key, webhook_secret));
            payment_service.register_gateway("stripe".to_string(), stripe_gateway);
            info!("Stripe gateway registered");
        } else {
            warn!("Stripe gateway enabled but API key not found");
        }
    }

    // Register WeChat Pay gateway if enabled
    if config.payment.wechatpay.enabled {
        if let (Some(mch_id), Some(app_id), Some(api_key), Some(serial_no), Some(private_key)) = (
            config
                .payment
                .wechatpay
                .mch_id
                .clone()
                .or_else(|| env_fallback(config, "WECHATPAY_MCH_ID")),
            config
                .payment
                .wechatpay
                .app_id
                .clone()
                .or_else(|| env_fallback(config, "WECHATPAY_APP_ID")),
            config
                .payment
                .wechatpay
                .api_key
                .clone()
                .or_else(|| env_fallback(config, "WECHATPAY_API_KEY")),
            config
                .payment
                .wechatpay
                .serial_no
                .clone()
                .or_else(|| env_fallback(config, "WECHATPAY_SERIAL_NO")),
            config
                .payment
                .wechatpay
                .private_key
                .clone()
                .or_else(|| env_fallback(config, "WECHATPAY_PRIVATE_KEY")),
        ) {
            let wechatpay_gateway = Box::new(WeChatPayAgnosticGateway::new(
                mch_id,
                api_key,
                app_id,
                serial_no,
                private_key,
                config.payment.wechatpay.sandbox,
            ));
            payment_service.register_gateway("wechatpay".to_string(), wechatpay_gateway);
            info!(
                "WeChat Pay gateway registered (sandbox: {})",
                config.payment.wechatpay.sandbox
            );
        } else {
            warn!("WeChat Pay gateway enabled but configuration incomplete");
        }
    }

    // Register AliPay gateway if enabled
    if config.payment.alipay.enabled {
        if let (Some(app_id), Some(private_key), Some(alipay_public_key)) = (
            config
                .payment
                .alipay
                .app_id
                .clone()
                .or_else(|| env_fallback(config, "ALIPAY_APP_ID")),
            config
                .payment
                .alipay
                .private_key
                .clone()
                .or_else(|| env_fallback(config, "ALIPAY_PRIVATE_KEY")),
            config
                .payment
                .alipay
                .alipay_public_key
                .clone()
                .or_else(|| env_fallback(config, "ALIPAY_PUBLIC_KEY")),
        ) {
            let alipay_gateway = Box::new(AliPayAgnosticGateway::new(
                app_id,
                private_key,
                alipay_public_key,
                config.payment.alipay.sandbox,
            ));
            payment_service.register_gateway("alipay".to_string(), alipay_gateway);
            info!(
                "AliPay gateway registered (sandbox: {})",
                config.payment.alipay.sandbox
            );
        } else {
            warn!("AliPay gateway enabled but configuration incomplete");
        }
    }

    // Register Airwallex gateway if enabled
    if config.payment.airwallex.enabled {
        if let (Some(client_id), Some(api_key)) = (
            payment_credentials.airwallex_client_id.clone(),
            payment_credentials.airwallex_api_key.clone(),
        ) {
            let webhook_secret = airwallex_webhook_secret(&payment_credentials)?;
            let airwallex_gateway = Box::new(AirwallexAgnosticGateway::new(
                client_id,
                api_key,
                webhook_secret,
                config.payment.airwallex.demo,
            ));
            payment_service.register_gateway("airwallex".to_string(), airwallex_gateway);
            info!(
                "Airwallex gateway registered (demo: {})",
                config.payment.airwallex.demo
            );
        } else {
            warn!("Airwallex gateway enabled but configuration incomplete");
        }
    }

    if payment_service
        .get_gateway(Some(&config.payment.default_gateway))
        .is_none()
    {
        return Err(rcommerce_core::Error::Config(format!(
            "Default gateway '{}' is not registered; check its enabled flag and credentials",
            config.payment.default_gateway
        )));
    }

    // Initialize Redis (optional)
    let redis = init_redis(config).await;

    // Initialize file upload service
    let file_upload_service = rcommerce_core::FileUploadService::from_config(config)?;

    // Initialize order service
    let inventory_config = InventoryConfig {
        low_stock_threshold: 20,
        enable_restock_alerts: true,
        enable_reservations: true,
        reservation_timeout_minutes: 30,
    };
    let inventory_service = InventoryService::new(db.clone(), inventory_config);
    let event_dispatcher = OrderEventDispatcher::new();

    let order_payment_gateway = build_legacy_gateway(&legacy_gateway_selection)?;
    let refund_config = config.clone();
    let refund_credentials = payment_credentials.clone();
    let order_service = Arc::new(
        OrderService::new(
            db.clone(),
            order_payment_gateway,
            inventory_service.clone(),
            event_dispatcher,
        )
        .with_payment_gateway_resolver(Arc::new(move |gateway: &str| {
            refund_gateway(gateway, &refund_config, &refund_credentials)
        }))
        .with_store_code(config.accounting.store_code.clone()),
    );

    // Initialize tax service
    let tax_service = Arc::new(DefaultTaxService::new(db.pool().clone()));

    // Initialize shipping provider factory
    let shipping_factory = Arc::new(ShippingProviderFactory::from_config(config));
    info!("Shipping provider factory initialized");

    // Wrap cart_service in Arc for checkout service
    let cart_service = Arc::new(cart_service);

    // Initialize checkout service
    let checkout_config = CheckoutConfig {
        stripe_publishable_key: config.payment.stripe.publishable_key.clone(),
        airwallex_client_id: config.payment.airwallex.client_id.clone(),
        airwallex_env: Some(if config.payment.airwallex.demo {
            "demo".to_string()
        } else {
            "prod".to_string()
        }),
        site_url: config
            .accounting
            .site_url
            .clone()
            .or_else(|| env_fallback(config, "STOREFRONT_URL")),
        subscription_discount_percent: config.subscriptions.discount_percent,
        ..CheckoutConfig::default()
    };
    let checkout_payment_gateway: Arc<dyn rcommerce_core::payment::PaymentGateway> =
        Arc::from(build_legacy_gateway(&legacy_gateway_selection)?);
    let checkout_service = Arc::new(CheckoutService::with_coupon_service(
        cart_service.clone(),
        tax_service.clone(),
        order_service.clone(),
        checkout_payment_gateway.clone(),
        shipping_factory.clone(),
        checkout_config,
        Some(Arc::new(coupon_service.clone())),
    ));
    info!("Checkout service initialized");
    // Subscription renewals are charged through the same legacy gateway
    // instance as checkout (stored-card consent charges).
    let subscription_gateway: Arc<dyn rcommerce_core::payment::PaymentGateway> =
        checkout_payment_gateway;

    // Build email config from notification settings if enabled
    let smtp_config = if config.notifications.enabled {
        // Check for Postmark configuration first
        if let Some(postmark_token) = config.notifications.email.postmark_token.as_ref() {
            let from_email = config
                .notifications
                .email
                .from_email
                .clone()
                .unwrap_or_else(|| "no-reply@example.com".to_string());
            let from_name = config
                .notifications
                .email
                .from_name
                .clone()
                .unwrap_or_else(|| "rCommerce".to_string());
            info!("Postmark configuration found, using Postmark for email delivery");
            Some(SmtpConfig {
                host: "postmark".to_string(),
                port: 0,
                username: postmark_token.clone(),
                password: String::new(),
                from_address: from_email,
                from_name: from_name,
                use_tls: false,
                use_starttls: false,
            })
        } else if let (Some(host), Some(user), Some(pass), Some(from_email)) = (
            config.notifications.email.smtp_host.as_ref(),
            config.notifications.email.smtp_user.as_ref(),
            config.notifications.email.smtp_pass.as_ref(),
            config.notifications.email.from_email.as_ref(),
        ) {
            let smtp = SmtpConfig {
                host: host.clone(),
                port: config.notifications.email.smtp_port.unwrap_or(465),
                username: user.clone(),
                password: pass.clone(),
                from_address: from_email.clone(),
                from_name: config
                    .notifications
                    .email
                    .from_name
                    .clone()
                    .unwrap_or_else(|| "rCommerce".to_string()),
                use_tls: config.notifications.email.smtp_port == Some(465),
                use_starttls: config.notifications.email.smtp_port != Some(465)
                    && config.notifications.email.smtp_tls,
            };
            info!("SMTP configuration found for {}", smtp.host);
            Some(smtp)
        } else {
            info!("Notification emails enabled but no email provider configured");
            None
        }
    } else {
        info!("Notifications disabled in config");
        None
    };

    // Create app state
    let params = AppStateParams::new(
        product_service,
        customer_service,
        auth_service,
        db,
        redis,
        api_key_repo,
        subscription_repo,
        coupon_service,
        payment_service,
        file_upload_service,
        cart_service,
        order_service,
        tax_service,
        shipping_factory,
        checkout_service,
        Some(subscription_gateway),
        Arc::new(inventory_service),
        smtp_config,
        if config.accounting.xero.enabled {
            Some(config.accounting.xero.clone())
        } else {
            None
        },
        config.notifications.admin_email.clone(),
        config.branding.clone(),
        config.accounting.clone(),
        config.default_currency.clone(),
        Some(config.payment.airwallex.clone()),
    )
    .with_rate_limiting(config.rate_limiting.clone());
    let mut app_state = AppState::new(params).await;
    if let Some(store) = &config.store {
        app_state.store_slug = store.slug.clone();
    }
    if let Some(url) = config
        .accounting
        .site_url
        .clone()
        .or_else(|| env_fallback(config, "STOREFRONT_URL"))
    {
        app_state.storefront_url = url.trim_end_matches('/').to_string();
    }
    Ok(app_state)
}

/// A process environment variable, for a single store only: a store of a
/// multi-store process must state its secrets and URLs in its own
/// configuration, so it can never use another store's credentials
fn env_fallback(config: &Config, name: &str) -> Option<String> {
    if config.store.is_some() {
        None
    } else {
        std::env::var(name).ok()
    }
}

/// Build CORS layer from configuration
fn build_cors_layer(config: &CorsConfig) -> CorsLayer {
    let cors = CorsLayer::new();

    // Origins - check if wildcard is used
    let allow_any_origin = config.allowed_origins.contains(&"*".to_string());

    // Methods
    let methods: Vec<axum::http::Method> = config
        .allowed_methods
        .iter()
        .filter_map(|m| m.parse().ok())
        .collect();
    let cors = cors.allow_methods(methods);

    // Headers
    let headers: Vec<axum::http::HeaderName> = config
        .allowed_headers
        .iter()
        .filter_map(|h| h.parse().ok())
        .collect();
    let cors = cors.allow_headers(headers);

    // Security: Cannot combine Any origin with credentials
    // See: https://developer.mozilla.org/en-US/docs/Web/HTTP/CORS/Errors/CORSNotSupportingCredentials
    if allow_any_origin {
        // When allowing any origin, we must NOT allow credentials
        warn!(
            "SECURITY WARNING: CORS allows any origin ('*'). This is unsafe for production \
             and disables credential support. Set [server.cors].allowed_origins to your exact \
             frontend domains (e.g. [\"https://store.example.com\"])."
        );
        cors.allow_origin(Any)
            .allow_credentials(false)
            .max_age(Duration::from_secs(config.max_age.unwrap_or(3600)))
    } else {
        if config.allowed_origins.is_empty() {
            warn!("CORS: no allowed origins configured - cross-origin requests will be rejected");
        } else {
            info!("CORS allowed origins: {:?}", config.allowed_origins);
        }
        let origins: Vec<axum::http::HeaderValue> = config
            .allowed_origins
            .iter()
            .filter_map(|o| o.parse().ok())
            .collect();
        cors.allow_origin(origins)
            .allow_credentials(config.allow_credentials)
            .max_age(Duration::from_secs(config.max_age.unwrap_or(3600)))
    }
}

/// Spawn the abandoned-order sweeper when configured
/// (`[orders] auto_cancel_pending_minutes`). First sweep ~60s after startup,
/// then every 300s. Silent when disabled. A sweep is skipped while another
/// instance on the same database runs one, so stock is never released twice.
fn spawn_abandoned_order_sweeper(config: &Config, app_state: &AppState) {
    let Some(minutes) = config.orders.auto_cancel_pending_minutes else {
        return;
    };
    info!("abandoned-order sweeper enabled ({} min)", minutes);
    let order_service = app_state.order_service.clone();
    let db = app_state.db.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        loop {
            let sweep = order_service.cancel_abandoned_orders(minutes);
            match run_exclusive(db.pool(), job_names::ABANDONED_ORDER_SWEEP, sweep).await {
                Ok(Some(ids)) if !ids.is_empty() => {
                    info!("abandoned-order sweeper cancelled {} order(s)", ids.len())
                }
                Ok(Some(_)) => {}
                Ok(None) => info!("abandoned-order sweep skipped: another instance is running it"),
                Err(e) => warn!("abandoned-order sweeper run failed: {}", e),
            }
            tokio::time::sleep(std::time::Duration::from_secs(300)).await;
        }
    });
}

/// Spawn the subscription billing loop when enabled
/// (`[subscriptions] enabled`). First run ~60s after startup, then every
/// `billing_interval_minutes`. For each due subscription a renewal order is
/// created and the stored-card consent charged; per-subscription errors are
/// logged and swallowed so one bad subscription never stops the loop. A run is
/// skipped while another one (another instance, or the admin trigger) is in
/// progress, so a subscription is never charged twice for a cycle.
fn spawn_subscription_billing_loop(config: &Config, app_state: &AppState) {
    if !config.subscriptions.enabled {
        return;
    }
    let interval_minutes = config.subscriptions.billing_interval_minutes.max(1);
    info!(
        "subscription billing loop enabled (every {} min)",
        interval_minutes
    );
    let Some(gateway) = app_state.subscription_gateway.clone() else {
        warn!("subscription billing loop enabled but no payment gateway available");
        return;
    };
    let subscription_service = app_state.subscription_service.clone();
    let order_service = app_state.order_service.clone();
    let notification_service = app_state.notification_service.clone();
    let customer_service = std::sync::Arc::new(app_state.customer_service.clone());
    let db = app_state.db.clone();
    let branding = app_state.branding.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        loop {
            let run = subscription_service
                .process_due_subscriptions_with_charging(&gateway, &order_service);
            match run_exclusive(db.pool(), job_names::SUBSCRIPTION_BILLING, run).await {
                Ok(None) => info!("subscription billing skipped: another run is in progress"),
                Ok(Some(report)) => {
                    if report.processed > 0 {
                        info!(
                            "subscription billing: {} processed, {} charged, {} failed",
                            report.processed, report.charged, report.failed
                        );
                    }
                    // Order-confirmation emails for the renewals that paid
                    // (fire-and-forget; failures only log).
                    if !report.charged_order_ids.is_empty() {
                        send_renewal_confirmation_emails(
                            &report.charged_order_ids,
                            &notification_service,
                            &order_service,
                            &customer_service,
                            &db,
                            &branding,
                        );
                    }
                }
                Err(e) => warn!("subscription billing run failed: {}", e),
            }
            tokio::time::sleep(std::time::Duration::from_secs(interval_minutes * 60)).await;
        }
    });
}

/// Best-effort order-confirmation emails for renewal orders that were just
/// charged by the billing loop. Fire-and-forget; failures only log.
fn send_renewal_confirmation_emails(
    order_ids: &[uuid::Uuid],
    notification_service: &Option<Arc<rcommerce_core::notification::service::NotificationService>>,
    order_service: &Arc<OrderService>,
    customer_service: &Arc<CustomerService>,
    db: &Database,
    branding: &rcommerce_core::config::BrandingConfig,
) {
    let Some(svc) = notification_service.clone() else {
        return;
    };
    for order_id in order_ids {
        let order_service = order_service.clone();
        let customer_service = customer_service.clone();
        let db = db.clone();
        let branding = branding.clone();
        let svc = svc.clone();
        let order_id = *order_id;
        tokio::spawn(async move {
            // The renewal order carries the customer's email; the checkout
            // email helper loads the order and sends the confirmation.
            let customer_email: Option<String> =
                sqlx::query_scalar("SELECT customer_email FROM orders WHERE id = $1")
                    .bind(order_id)
                    .fetch_optional(db.pool())
                    .await
                    .unwrap_or(None);
            let Some(customer_email) = customer_email else {
                return;
            };
            if let Err(e) = crate::routes::checkout::send_order_confirmation_email(
                &svc,
                &order_service,
                &customer_service,
                &db,
                &branding,
                order_id,
                &customer_email,
            )
            .await
            {
                tracing::error!(
                    "Failed to send renewal confirmation email for order {}: {}",
                    order_id,
                    e
                );
            }
        });
    }
}

/// Build the main API router
///
/// `pub` for integration tests that need the real layer order; not part of
/// the supported API surface.
#[doc(hidden)]
pub fn build_router(
    app_state: AppState,
    tls_config: Option<TlsConfig>,
    cors_config: &CorsConfig,
    rate_limit_config: &RateLimitConfig,
) -> Router {
    // Configure CORS from config
    let cors = build_cors_layer(cors_config);

    // Build main router with API v1 routes
    let mut app = Router::new()
        .route("/health", get(health_check))
        .route("/", get(root))
        .nest("/api/v1", api_routes(app_state.clone()))
        .layer(TraceLayer::new_for_http());

    // Mount WooCommerce compatibility layer
    app = crate::routes::woocommerce::mount_wc_compat(app, app_state.api_key_repository.clone());

    // Apply general per-IP rate limiting ([rate_limiting] config section)
    if rate_limit_config.enabled {
        let limiter = RateLimiter::new(rate_limit_config);
        info!(
            "Rate limiting enabled: {} requests/minute per IP ({} allowlisted, {} blocklisted, {} trusted proxy CIDRs)",
            limiter.max_requests(),
            rate_limit_config.allowlist.len(),
            rate_limit_config.blocklist.len(),
            rate_limit_config.trusted_proxies.len(),
        );
        schedule_limiter_cleanup(limiter.clone());
        app = app.layer(middleware::from_fn_with_state(
            limiter,
            rate_limit_middleware,
        ));
    } else {
        info!("Rate limiting disabled in configuration");
    }

    // Add security headers middleware (always, not just with TLS)
    // HSTS header will only be added when TLS is enabled
    app = app.layer(middleware::from_fn_with_state(
        tls_config,
        security_headers_middleware,
    ));

    // Resolve the client IP (trusted-proxy aware) once per request, outermost
    // so the rate limiter and API-key audit trail can rely on the extension.
    app = app.layer(middleware::from_fn_with_state(
        app_state.clone(),
        crate::middleware::client_ip_middleware,
    ));

    // CORS wraps everything, including the limiter: a 429 from the rate
    // limiter (or any other early refusal) must still carry the CORS
    // headers, or a cross-origin storefront sees a CORS failure instead of
    // the real status.
    app = app.layer(cors);

    app.with_state(app_state)
}

/// Periodically drop expired entries from an in-memory limiter. Best effort:
/// skipped when there is no runtime (e.g. a synchronous test building a
/// router); the limiters also evict on access, so cleanup is an optimization.
fn schedule_limiter_cleanup(limiter: RateLimiter) {
    use std::time::Duration;
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(300));
            loop {
                interval.tick().await;
                limiter.cleanup().await;
            }
        });
    }
}

/// Periodically clean the AppState-owned login throttle and endpoint limiters.
fn spawn_state_cleanup(app_state: &AppState) {
    let login_throttle = app_state.login_throttle.clone();
    let auth_limiter = app_state.auth_rate_limiter.clone();
    let contact_limiter = app_state.contact_rate_limiter.clone();
    let cart_limiter = app_state.cart_rate_limiter.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(300));
        loop {
            interval.tick().await;
            login_throttle.cleanup();
            auth_limiter.cleanup().await;
            contact_limiter.cleanup().await;
            cart_limiter.cleanup().await;
        }
    });
}

/// Log available routes
fn log_routes(config: &Config) {
    let protocol = if config.tls.enabled { "https" } else { "http" };
    let port = if config.tls.enabled {
        config.tls.https_port
    } else {
        config.server.port
    };

    info!("Available routes ({}://localhost:{}):", protocol, port);
    info!("  GET  /health                      - Health check");
    info!("  GET  /                            - API info");
    info!(
        "  GET  /api/v1/products             - List products (supports ?category= and ?q= search)"
    );
    info!("  GET  /api/v1/products/{{id}}         - Get product");
    info!("  GET  /api/v1/products/{{id}}/pack-options - Pack purchase options for a product");
    info!("  GET  /api/v1/products/{{id}}/reviews - List product reviews");
    info!("  GET  /api/v1/customers            - List customers");
    info!("  GET  /api/v1/customers/{{id}}        - Get customer");
    info!("  GET  /api/v1/orders               - List orders");
    info!("  GET  /api/v1/orders/{{id}}           - Get order");
    info!("  POST /api/v1/checkout/initiate    - Initiate checkout (with tax/shipping calc)");
    info!("  POST /api/v1/checkout/shipping    - Select shipping method");
    info!("  POST /api/v1/checkout/complete    - Complete checkout");
    info!("  POST /api/v1/auth/login           - Login");
    info!("  POST /api/v1/auth/register        - Register");
    info!("  POST /api/v1/carts/guest          - Create guest cart");
    info!("  GET  /api/v1/carts/me             - Get customer cart");
    info!("  POST /api/v1/carts/merge          - Merge carts");
    info!("  POST /api/v1/products/{{id}}/reviews - Submit a product review (auth)");
    info!("  POST /api/v1/newsletter/subscribe - Subscribe to newsletter");
    info!("  GET  /api/v1/coupons              - List coupons");
    info!("  POST /api/v1/coupons              - Create coupon");
    info!("  GET  /api/v1/payments/{{id}}      - Get payment status");
    info!("  POST /api/v1/payments/{{id}}/refund  - Refund payment");
    info!("  GET  /api/v1/admin/statistics/dashboard - Dashboard stats (admin)");
    info!("  GET  /api/v1/admin/statistics/sales     - Sales statistics (admin)");
    info!("  GET  /api/v1/admin/statistics/orders    - Order statistics (admin)");
    info!("  GET  /api/v1/admin/statistics/products  - Product performance (admin)");
    info!("  GET  /api/v1/admin/statistics/customers - Customer statistics (admin)");
    info!("  GET  /api/v1/admin/statistics/revenue   - Revenue trends (admin)");
    info!("  GET  /api/v1/admin/statistics/compare   - Period comparison (admin)");
    info!("  GET  /api/v1/admin/stats           - Dashboard stats (admin)");
    info!("  GET  /api/v1/admin/api-keys        - List API keys (admin)");

    if config.tls.enabled {
        info!("  (HTTP port {} redirects to HTTPS)", config.tls.http_port);
        info!("  /.well-known/acme-challenge/*     - ACME challenge endpoint");
    }
}

/// Initialize Redis connection pool (optional)
async fn init_redis(config: &Config) -> Option<RedisPool> {
    // Check if Redis URL is configured
    let redis_url = config
        .cache
        .redis_url
        .clone()
        .or_else(|| env_fallback(config, "REDIS_URL"));

    if let Some(url) = redis_url {
        info!("Connecting to Redis at {}...", url);
        match RedisPool::new(rcommerce_core::cache::RedisConfig {
            url,
            pool_size: config.cache.redis_pool_size as usize,
            ..Default::default()
        })
        .await
        {
            Ok(pool) => {
                info!("Redis connected successfully");
                Some(pool)
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to connect to Redis: {}. Continuing without cache.",
                    e
                );
                None
            }
        }
    } else {
        info!("Redis not configured. Running without cache.");
        None
    }
}

/// All `/api/v1` routes with their auth middleware (public, customer, API key
/// and admin groups). Public so integration tests serve the real routing.
pub fn api_routes(app_state: AppState) -> Router<AppState> {
    // Public storefront routes (no auth required)
    let public_routes = Router::new()
        // Product catalog
        .merge(crate::routes::product_router())
        // Customer authentication (register/login)
        .merge(crate::routes::auth_public_router())
        // Public cart operations: guest cart creation and cart access/modification
        // by cart ID (the cart ID acts as the bearer token for guests)
        .merge(crate::routes::cart_public_router())
        // Guest checkout with optional customer authentication
        .merge(crate::routes::checkout_router())
        // Webhooks are public (signature verification handles security)
        .route(
            "/webhooks/{gateway_id}",
            post(crate::routes::payment::handle_webhook),
        )
        // Contact form is public; input is validated before sending email
        .route("/contact", post(crate::routes::contact::submit_contact))
        // Newsletter signup is public and idempotent
        .merge(crate::routes::newsletter_router())
        // Product reviews are publicly readable
        .merge(crate::routes::review_public_router())
        .route_layer(middleware::from_fn_with_state(
            app_state.clone(),
            optional_auth_middleware,
        ));

    // Protected routes (JWT auth required)
    let protected_routes = Router::new()
        .merge(crate::routes::customer_router())
        .merge(crate::routes::order_router())
        // Auth routes requiring authentication (password reset request)
        .merge(crate::routes::auth_protected_router())
        // Payment routes except webhooks
        .merge(crate::routes::payment::payment_routes())
        // Subscription routes (customer-facing; admin routes live in the
        // admin group below)
        .merge(crate::routes::subscription_router())
        // Dunning routes (customer-facing; admin routes live in the admin
        // group below)
        .merge(crate::routes::dunning_router())
        // Customer cart lookup and cart deletion require authentication
        .merge(crate::routes::cart_protected_router())
        // Submitting a product review requires authentication
        .merge(crate::routes::review_protected_router())
        .route_layer(middleware::from_fn_with_state(
            app_state.clone(),
            auth_middleware,
        ));

    // Accounting export routes (API key auth, exports scope required)
    let accounting_routes = Router::new()
        .merge(crate::routes::accounting_router())
        .route_layer(middleware::from_fn_with_state(
            app_state.clone(),
            crate::routes::accounting::accounting_auth_middleware,
        ));

    // Admin routes (admin auth required).
    // Note: admin_router() and the other admin routers already carry the
    // "/admin" prefix in their route paths, so they are merged (not nested).
    let admin_routes = Router::new()
        .merge(crate::routes::admin_router())
        .merge(crate::routes::product_admin_router())
        .merge(crate::routes::review_admin_router())
        .merge(crate::routes::statistics_router())
        .merge(crate::routes::coupon_router())
        .merge(crate::routes::subscription_admin_router())
        .merge(crate::routes::dunning_admin_router())
        .route_layer(middleware::from_fn_with_state(
            app_state.clone(),
            admin_middleware,
        ));

    // Resolve the client IP once per request (trusted-proxy aware) so
    // handlers — e.g. login throttling — and middleware can rely on the
    // ClientIp extension even when this router is served directly (tests).
    Router::new()
        .merge(public_routes)
        .merge(protected_routes)
        .merge(accounting_routes)
        .merge(admin_routes)
        .route_layer(middleware::from_fn_with_state(
            app_state,
            crate::middleware::client_ip_middleware,
        ))
}

async fn health_check() -> &'static str {
    "OK"
}

async fn root() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
        "name": "R Commerce API",
        "version": "0.1.0",
        "status": "operational",
        "phase": "Phase 1 MVP"
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn real_credentials() -> PaymentCredentials {
        PaymentCredentials {
            stripe_secret_key: Some("sk_test_selected".to_string()),
            stripe_webhook_secret: Some("whsec_test_selected".to_string()),
            airwallex_client_id: Some("client_selected".to_string()),
            airwallex_api_key: Some("key_selected".to_string()),
            airwallex_webhook_secret: Some("airwallex_whsec_test_selected".to_string()),
        }
    }

    fn request(host: Option<&str>, forwarded: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().uri("/");
        if let Some(host) = host {
            builder = builder.header(header::HOST, host);
        }
        if let Some(forwarded) = forwarded {
            builder = builder.header("x-forwarded-host", forwarded);
        }
        builder.body(Body::empty()).unwrap()
    }

    #[test]
    fn store_host_comes_from_host_unless_a_proxy_is_trusted() {
        let r = request(Some("Shop.Example.com:8080"), Some("other.example.com"));
        assert_eq!(request_host(&r, false).as_deref(), Some("shop.example.com"));
        assert_eq!(request_host(&r, true).as_deref(), Some("other.example.com"));
        let chained = request(Some("proxy.internal"), Some("a.example.com, b.example.com"));
        assert_eq!(
            request_host(&chained, true).as_deref(),
            Some("a.example.com")
        );
        assert_eq!(request_host(&request(None, None), false), None);
    }

    #[tokio::test]
    async fn requests_reach_the_store_of_their_host() {
        let store = |name: &'static str| Router::new().route("/", get(move || async move { name }));
        let mut routers = HashMap::new();
        routers.insert("a.example.com".to_string(), store("store a"));
        routers.insert("b.example.com".to_string(), store("store b"));
        let dispatcher = StoreDispatcher {
            routers: Arc::new(routers),
            trust_forwarded_host: false,
        };
        let body = |response: Response| async move {
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            String::from_utf8(bytes.to_vec()).unwrap()
        };

        let a = dispatcher
            .dispatch(request(Some("A.example.com:443"), None))
            .await;
        assert_eq!(body(a).await, "store a");
        let b = dispatcher
            .dispatch(request(Some("b.example.com"), None))
            .await;
        assert_eq!(body(b).await, "store b");

        // An unknown host, or a forged forwarded host without a trusted proxy
        let unknown = dispatcher
            .dispatch(request(Some("c.example.com"), None))
            .await;
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        let forged = dispatcher
            .dispatch(request(Some("c.example.com"), Some("a.example.com")))
            .await;
        assert_eq!(forged.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_health_check() {
        let response = health_check().await;
        assert_eq!(response, "OK");
    }

    #[test]
    fn mock_gateway_requires_explicit_test_mode() {
        let mut config = Config::default();
        let credentials = PaymentCredentials::default();
        assert!(resolve_legacy_gateway_with(&config, &credentials, true).is_err());

        config.payment.test_mode = true;
        assert!(validate_test_mode(&config, true).is_ok());
        assert!(validate_enabled_gateway_webhook_secrets(&config, &credentials).is_ok());
        assert!(matches!(
            resolve_legacy_gateway_with(&config, &credentials, true),
            Ok(LegacyGatewaySelection::Mock)
        ));
    }

    #[test]
    fn builds_without_the_mock_gateway_refuse_test_mode_and_mock_selection() {
        let mut config = Config::default();
        let credentials = PaymentCredentials::default();
        assert!(validate_test_mode(&config, false).is_ok());

        // Selecting mock is refused even before test_mode is considered.
        let error = resolve_legacy_gateway_with(&config, &credentials, false).unwrap_err();
        assert!(error.to_string().contains("mock-gateway"));

        config.payment.test_mode = true;
        let error = validate_test_mode(&config, false).unwrap_err();
        assert!(error.to_string().contains("payment.test_mode"));
        assert!(error.to_string().contains("mock-gateway"));
        let error = resolve_legacy_gateway_with(&config, &credentials, false).unwrap_err();
        assert!(error.to_string().contains("mock-gateway"));

        // A real gateway is unaffected by the flag.
        config.payment.test_mode = false;
        config.payment.stripe.enabled = true;
        config.payment.default_gateway = "stripe".to_string();
        assert!(matches!(
            resolve_legacy_gateway_with(&config, &real_credentials(), false),
            Ok(LegacyGatewaySelection::Stripe { .. })
        ));
    }

    #[test]
    fn unsupported_or_disabled_gateway_is_rejected() {
        let mut config = Config::default();
        let credentials = PaymentCredentials::default();
        config.payment.default_gateway = "wechatpay".to_string();
        assert!(resolve_legacy_gateway(&config, &credentials).is_err());

        config.payment.default_gateway = "airwallex".to_string();
        assert!(resolve_legacy_gateway(&config, &credentials).is_err());

        config.payment.airwallex.enabled = true;
        assert!(resolve_legacy_gateway(&config, &credentials).is_err());
    }

    #[test]
    fn selected_real_gateway_does_not_fall_back_to_another_provider() {
        let mut config = Config::default();
        config.payment.stripe.enabled = true;
        config.payment.airwallex.enabled = true;
        let credentials = real_credentials();

        config.payment.default_gateway = "airwallex".to_string();
        assert!(matches!(
            resolve_legacy_gateway(&config, &credentials),
            Ok(LegacyGatewaySelection::Airwallex { .. })
        ));

        config.payment.default_gateway = "stripe".to_string();
        assert!(matches!(
            resolve_legacy_gateway(&config, &credentials),
            Ok(LegacyGatewaySelection::Stripe { .. })
        ));

        let without_stripe = PaymentCredentials {
            stripe_secret_key: None,
            ..credentials
        };
        assert!(resolve_legacy_gateway(&config, &without_stripe).is_err());
    }

    #[test]
    fn enabled_nonselected_gateways_require_nonempty_webhook_secrets() {
        let mut config = Config::default();
        config.payment.test_mode = true;
        config.payment.stripe.enabled = true;
        config.payment.airwallex.enabled = true;
        let mut credentials = real_credentials();
        credentials.stripe_webhook_secret = Some("   ".to_string());

        let error = validate_enabled_gateway_webhook_secrets(&config, &credentials).unwrap_err();
        assert!(error.to_string().contains("payment.stripe.webhook_secret"));
        assert!(error.to_string().contains("STRIPE_WEBHOOK_SECRET"));

        credentials.stripe_webhook_secret = Some("whsec_test_selected".to_string());
        credentials.airwallex_webhook_secret = Some(String::new());
        let error = validate_enabled_gateway_webhook_secrets(&config, &credentials).unwrap_err();
        assert!(error
            .to_string()
            .contains("payment.airwallex.webhook_secret"));
        assert!(error.to_string().contains("AIRWALLEX_WEBHOOK_SECRET"));

        credentials.airwallex_webhook_secret = Some("airwallex_whsec_test_selected".to_string());
        assert!(validate_enabled_gateway_webhook_secrets(&config, &credentials).is_ok());
    }

    #[test]
    fn selected_legacy_gateways_require_webhook_secrets() {
        let mut config = Config::default();
        config.payment.stripe.enabled = true;
        config.payment.default_gateway = "stripe".to_string();
        let mut credentials = real_credentials();
        credentials.stripe_webhook_secret = None;
        let error = resolve_legacy_gateway(&config, &credentials).err().unwrap();
        assert!(error.to_string().contains("payment.stripe.webhook_secret"));

        config.payment.airwallex.enabled = true;
        config.payment.default_gateway = "airwallex".to_string();
        credentials.stripe_webhook_secret = Some("whsec_test_selected".to_string());
        credentials.airwallex_webhook_secret = Some("  ".to_string());
        let error = resolve_legacy_gateway(&config, &credentials).err().unwrap();
        assert!(error
            .to_string()
            .contains("payment.airwallex.webhook_secret"));
    }

    #[test]
    fn payment_defaults_match_toml_defaults() {
        let config = Config::default();
        assert_eq!(config.payment.default_gateway, "mock");
        assert!(!config.payment.test_mode);
    }
}
