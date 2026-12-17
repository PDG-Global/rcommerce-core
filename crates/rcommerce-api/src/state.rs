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

use std::sync::Arc;

use rcommerce_core::cache::RedisPool;
use rcommerce_core::notification::channels::email::{
    EmailChannel, EmailMode, PostmarkConfig, SmtpConfig,
};
use rcommerce_core::notification::service::NotificationService;
use rcommerce_core::payment::agnostic::PaymentService;
use rcommerce_core::payment::PaymentGateway;
use rcommerce_core::repository::{
    Database, PostgresApiKeyRepository, PostgresSubscriptionRepository,
};
use rcommerce_core::services::{
    AuthService, CartService, CheckoutService, CouponService, CustomerService, OrderService,
    ProductService, SubscriptionService,
};
use rcommerce_core::shipping::ShippingProviderFactory;
use rcommerce_core::tax::DefaultTaxService;
use rcommerce_core::{BundleService, DigitalProductService, FileUploadService};

use crate::middleware::{AuthRateLimiter, ClientIpResolver, LoginThrottle};

/// Parameters for creating AppState
pub struct AppStateParams {
    pub product_service: ProductService,
    pub customer_service: CustomerService,
    pub auth_service: AuthService,
    pub db: Database,
    pub redis: Option<RedisPool>,
    pub api_key_repository: PostgresApiKeyRepository,
    pub subscription_repository: PostgresSubscriptionRepository,
    pub coupon_service: CouponService,
    pub payment_service: PaymentService,
    pub file_upload_service: FileUploadService,
    pub cart_service: Arc<CartService>,
    pub order_service: Arc<OrderService>,
    pub tax_service: Arc<DefaultTaxService>,
    pub shipping_factory: Arc<ShippingProviderFactory>,
    pub checkout_service: Arc<CheckoutService>,
    /// Legacy payment gateway used to charge subscription renewals against
    /// stored-card consents (same gateway instance the checkout uses).
    pub subscription_gateway: Option<Arc<dyn PaymentGateway>>,
    pub inventory_service: Arc<rcommerce_core::inventory::InventoryService>,
    pub smtp_config: Option<SmtpConfig>,
    pub xero_config: Option<rcommerce_core::config::XeroConfig>,
    pub notification_admin_email: Option<String>,
    pub branding: rcommerce_core::BrandingConfig,
    /// Accounting export configuration (store code/name, site URL)
    pub accounting: rcommerce_core::config::AccountingConfig,
    /// Store base currency for new carts (ISO code, e.g. "USD", "AUD")
    pub default_currency: String,
    /// Airwallex gateway config for settlement reconciliation
    pub airwallex_config: Option<rcommerce_core::config::AirwallexConfig>,
    /// Rate limiting / client-IP configuration used for the AppState-owned
    /// limiters. Defaults apply unless overridden via `with_rate_limiting`.
    pub rate_limiting: rcommerce_core::config::RateLimitConfig,
    /// `payment.test_mode`: true only on test/dev configurations. Outgoing
    /// webhook tests may use plain http only when this is true.
    pub payment_test_mode: bool,
    /// `[disposable_email]`: refusal of new customer addresses on disposable
    /// domains. On by default (also in tests built with `new`).
    pub disposable_email: rcommerce_core::config::DisposableEmailConfig,
    /// `[turnstile]`: the sign-up/contact bot-check verifier. Off by default
    /// (also in tests built with `new`); override with `with_turnstile` or
    /// `with_turnstile_service`.
    pub turnstile: Arc<rcommerce_core::turnstile::TurnstileService>,
    /// `[admin]`: browser admin session lifetimes and the admin app's origin
    /// (defaults in `new`: no origin, so cookie sessions are off).
    pub admin: rcommerce_core::config::AdminConfig,
}

impl AppStateParams {
    /// Set the browser admin session lifetimes and origin from `[admin]`
    /// (used by the real servers; tests get the defaults from `new`).
    pub fn with_admin(mut self, config: rcommerce_core::config::AdminConfig) -> Self {
        self.admin = config;
        self
    }

    /// Override the rate limiting configuration (used by the real servers;
    /// tests get the defaults from `new`).
    pub fn with_rate_limiting(mut self, config: rcommerce_core::config::RateLimitConfig) -> Self {
        self.rate_limiting = config;
        self
    }

    /// Set `payment.test_mode` (used by the real servers; tests get false,
    /// the production default, from `new`).
    pub fn with_payment_test_mode(mut self, test_mode: bool) -> Self {
        self.payment_test_mode = test_mode;
        self
    }

    /// Set the disposable e-mail domain policy (`[disposable_email]`).
    pub fn with_disposable_email(
        mut self,
        config: rcommerce_core::config::DisposableEmailConfig,
    ) -> Self {
        self.disposable_email = config;
        self
    }

    /// Set the Turnstile bot check from `[turnstile]` config (used by the real
    /// servers; tests get the disabled default from `new`).
    pub fn with_turnstile(mut self, config: rcommerce_core::config::TurnstileConfig) -> Self {
        self.turnstile = Arc::new(rcommerce_core::turnstile::TurnstileService::from_config(
            &config,
        ));
        self
    }

    /// Override the Turnstile verifier directly (tests point it at a local
    /// fake siteverify; production uses `with_turnstile`).
    pub fn with_turnstile_service(
        mut self,
        service: Arc<rcommerce_core::turnstile::TurnstileService>,
    ) -> Self {
        self.turnstile = service;
        self
    }
}

impl AppStateParams {
    /// Create a new AppStateParams with all required fields
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        product_service: ProductService,
        customer_service: CustomerService,
        auth_service: AuthService,
        db: Database,
        redis: Option<RedisPool>,
        api_key_repository: PostgresApiKeyRepository,
        subscription_repository: PostgresSubscriptionRepository,
        coupon_service: CouponService,
        payment_service: PaymentService,
        file_upload_service: FileUploadService,
        cart_service: Arc<CartService>,
        order_service: Arc<OrderService>,
        tax_service: Arc<DefaultTaxService>,
        shipping_factory: Arc<ShippingProviderFactory>,
        checkout_service: Arc<CheckoutService>,
        subscription_gateway: Option<Arc<dyn PaymentGateway>>,
        inventory_service: Arc<rcommerce_core::inventory::InventoryService>,
        smtp_config: Option<SmtpConfig>,
        xero_config: Option<rcommerce_core::config::XeroConfig>,
        notification_admin_email: Option<String>,
        branding: rcommerce_core::BrandingConfig,
        accounting: rcommerce_core::config::AccountingConfig,
        default_currency: String,
        airwallex_config: Option<rcommerce_core::config::AirwallexConfig>,
    ) -> Self {
        Self {
            product_service,
            customer_service,
            auth_service,
            db,
            redis,
            api_key_repository,
            subscription_repository,
            coupon_service,
            payment_service,
            file_upload_service,
            cart_service,
            order_service,
            tax_service,
            shipping_factory,
            checkout_service,
            subscription_gateway,
            inventory_service,
            smtp_config,
            xero_config,
            notification_admin_email,
            branding,
            accounting,
            default_currency,
            airwallex_config,
            rate_limiting: rcommerce_core::config::RateLimitConfig::default(),
            payment_test_mode: false,
            disposable_email: Default::default(),
            turnstile: Arc::new(rcommerce_core::turnstile::TurnstileService::from_config(
                &rcommerce_core::config::TurnstileConfig::default(),
            )),
            admin: Default::default(),
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub product_service: ProductService,
    pub customer_service: CustomerService,
    pub auth_service: AuthService,
    pub subscription_service: SubscriptionService<PostgresSubscriptionRepository>,
    pub subscription_repository: Arc<PostgresSubscriptionRepository>,
    pub coupon_service: CouponService,
    pub payment_service: Arc<PaymentService>,
    pub digital_product_service: Arc<DigitalProductService>,
    pub bundle_service: Arc<BundleService>,
    pub file_upload_service: Arc<FileUploadService>,
    pub cart_service: Arc<CartService>,
    pub order_service: Arc<OrderService>,
    pub tax_service: Arc<DefaultTaxService>,
    pub shipping_factory: Arc<ShippingProviderFactory>,
    pub checkout_service: Arc<CheckoutService>,
    /// Legacy payment gateway used to charge subscription renewals against
    /// stored-card consents. None only when constructed by tests.
    pub subscription_gateway: Option<Arc<dyn PaymentGateway>>,
    pub inventory_service: Arc<rcommerce_core::inventory::InventoryService>,
    pub db: Database,
    pub redis: Option<RedisPool>,
    pub auth_rate_limiter: AuthRateLimiter,
    /// Contact-form submissions per client IP, independent of auth limits.
    pub contact_rate_limiter: AuthRateLimiter,
    /// Cart add/update attempts per client IP (30/min), on top of the general
    /// limiter. Per IP, not per cart: fresh guest carts must not reset it.
    /// Bounds binary-search stock probing — every attempt costs budget.
    pub cart_rate_limiter: AuthRateLimiter,
    /// Trusted-proxy-aware client IP resolver (rate limiting, login
    /// throttling, API-key audit).
    pub client_ip_resolver: ClientIpResolver,
    /// Login throttling: source-IP attempt budget and (IP, e-mail) failure
    /// budgets.
    pub login_throttle: LoginThrottle,
    /// Eagerly computed Argon2 hash used to answer unknown e-mails with the
    /// same cost as real ones (defeats login enumeration by timing).
    pub dummy_password_hash: String,
    pub api_key_repository: Arc<PostgresApiKeyRepository>,
    pub email_channel: Option<Arc<EmailChannel>>,
    pub notification_service: Option<Arc<NotificationService>>,
    pub notification_from_email: Option<String>,
    pub notification_admin_email: Option<String>,
    pub xero_client: Option<Arc<rcommerce_core::accounting::XeroClient>>,
    /// Store branding for customer-facing emails and invoices
    pub branding: rcommerce_core::BrandingConfig,
    /// Accounting export configuration (store code/name, site URL)
    pub accounting: rcommerce_core::config::AccountingConfig,
    /// Store base currency for new carts (ISO code, e.g. "USD", "AUD")
    pub default_currency: String,
    /// `payment.test_mode`: outgoing webhook tests may use plain http only
    /// when this is true (production configurations set false).
    pub payment_test_mode: bool,
    /// Disposable e-mail domain policy, checked wherever a customer offers a
    /// new address (registration, checkout, newsletter, contact form).
    pub disposable_email: Arc<rcommerce_core::disposable_email::DisposableEmailPolicy>,
    /// Turnstile bot-check verifier for the public sign-up and contact forms
    /// (`[turnstile]`, off by default).
    pub turnstile: Arc<rcommerce_core::turnstile::TurnstileService>,
    /// Airwallex settlement reconciliation client (None when unconfigured)
    pub settlement_sync: Option<Arc<rcommerce_core::accounting::SettlementSync>>,
    /// Idle/absolute limits of browser admin sessions (`[admin]`)
    pub admin_session_policy: rcommerce_core::services::admin_session::SessionPolicy,
    /// `admin.origin`, normalised. None: cookie admin sessions are disabled
    /// (sign-in refused, cookie not honoured).
    pub admin_origin: Option<String>,
    /// Two-factor sign-in settings for browser admin sessions (`[admin]`)
    pub admin_two_factor: AdminTwoFactorSettings,
}

/// `[admin]` two-factor settings, resolved once at startup
#[derive(Clone, Debug)]
pub struct AdminTwoFactorSettings {
    /// Key sealing TOTP secrets (`admin.totp_key`). None: enrolment and code
    /// checks are refused with `two_factor_unavailable`.
    pub key: Option<rcommerce_core::services::admin_two_factor::TotpKey>,
    /// `admin.require_2fa`
    pub require: bool,
    /// `issuer` of the otpauth URI: the accounting store name, else
    /// "rCommerce"
    pub issuer: String,
}

impl AdminTwoFactorSettings {
    pub fn from_config(
        admin: &rcommerce_core::config::AdminConfig,
        accounting: &rcommerce_core::config::AccountingConfig,
    ) -> Self {
        // Server startup validates the key; a hand-built state with an
        // invalid one runs without (enrolment refused), never with a guess.
        let key = admin.totp_key().unwrap_or_else(|e| {
            tracing::error!("Ignoring invalid admin TOTP key: {}", e);
            None
        });
        let issuer = accounting
            .store_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(rcommerce_core::services::admin_two_factor::DEFAULT_ISSUER)
            .to_string();
        Self {
            key,
            require: admin.require_2fa,
            issuer,
        }
    }
}

impl AppState {
    pub async fn new(params: AppStateParams) -> Self {
        let rate_limiting = params.rate_limiting.clone();

        // Create auth rate limiter (5 attempts per minute per IP)
        let auth_rate_limiter = AuthRateLimiter::new(5, 60, rate_limiting.max_tracked_ips.max(1));
        let contact_rate_limiter =
            AuthRateLimiter::new(5, 60 * 60, rate_limiting.max_tracked_ips.max(1));
        // Cart add/update: 30 attempts per minute per IP. A halving probe
        // needs ~16 requests per product; this makes sustained probing
        // expensive without touching normal shopping.
        let cart_rate_limiter = AuthRateLimiter::new(30, 60, rate_limiting.max_tracked_ips.max(1));

        // Trusted-proxy-aware client IP resolution. Server startup validates
        // the configured CIDRs before AppState is built; this fallback only
        // fires for hand-constructed states with an invalid config.
        let client_ip_resolver =
            ClientIpResolver::from_config(&rate_limiting).unwrap_or_else(|e| {
                tracing::error!(
                    "Invalid rate limiting config in AppStateParams ({}); \
                     running without trusted proxies",
                    e
                );
                ClientIpResolver::new(Vec::new(), rate_limiting.max_forwarded_hops)
            });

        // Login throttling from the same configuration section.
        let login_throttle = LoginThrottle::new(&rate_limiting);

        // Eagerly compute the dummy hash so unknown e-mails cost the same
        // Argon2 work as real ones. Doing it once at startup keeps login
        // latency uniform; a failure here must not keep the server from
        // starting (verification errors are ignored by the login flow).
        let dummy_password_hash = match params
            .auth_service
            .hash_password("rcommerce-invalid-credentials-placeholder")
        {
            Ok(hash) => hash,
            Err(e) => {
                tracing::error!("Failed to pre-compute dummy password hash: {}", e);
                String::new()
            }
        };

        // Remember the configured sender address for shop-operator notifications
        let notification_from_email = params
            .smtp_config
            .as_ref()
            .map(|smtp| smtp.from_address.clone());

        // Store branding for customer-facing emails and invoices
        let branding = params.branding.clone();

        // Create subscription service
        let subscription_service = SubscriptionService::new(params.subscription_repository.clone());

        // Create digital product service
        let file_upload_service = Arc::new(params.file_upload_service);
        let digital_product_service = Arc::new(DigitalProductService::new(
            params.db.clone(),
            file_upload_service.clone(),
        ));

        // Create bundle service
        let bundle_service = Arc::new(BundleService::new(params.db.clone()));

        // Create notification service if email is configured
        let (email_channel, notification_service) = if let Some(smtp) = params.smtp_config {
            // Check if this is a Postmark configuration (host == "postmark")
            let channel_result = if smtp.host == "postmark" {
                let postmark_config = PostmarkConfig {
                    server_token: smtp.username.clone(),
                    from_address: smtp.from_address.clone(),
                    from_name: smtp.from_name.clone(),
                    message_stream: "outbound".to_string(),
                };
                Ok(EmailChannel::new_postmark(postmark_config))
            } else {
                EmailChannel::new_smtp(smtp).await
            };

            match channel_result {
                Ok(channel) => {
                    let channel = Arc::new(channel);
                    let svc = Arc::new(NotificationService::new(
                        channel.as_ref().clone(),
                        rcommerce_core::notification::channels::SmsChannel,
                        rcommerce_core::notification::channels::WebhookChannel,
                        params.db.pool().clone(),
                    ));
                    tracing::info!("Notification service initialized");
                    (Some(channel), Some(svc))
                }
                Err(e) => {
                    tracing::error!("Failed to initialize email notification service: {}", e);
                    (None, None)
                }
            }
        } else {
            tracing::info!("Email not configured; notification service disabled");
            (None, None)
        };

        // Create Xero client if configured
        let xero_client = params.xero_config.and_then(|cfg| {
            let client = rcommerce_core::accounting::XeroClient::new(cfg);
            if client.is_configured() {
                tracing::info!("Xero integration enabled");
                Some(Arc::new(client))
            } else {
                tracing::info!("Xero not fully configured; integration disabled");
                None
            }
        });

        // Create the Airwallex settlement sync client if configured
        let settlement_sync = params.airwallex_config.and_then(|cfg| {
            if cfg.enabled {
                tracing::info!("Airwallex settlement sync enabled");
                rcommerce_core::accounting::SettlementSync::new(&cfg).map(Arc::new)
            } else {
                None
            }
        });

        let admin_two_factor =
            AdminTwoFactorSettings::from_config(&params.admin, &params.accounting);

        Self {
            product_service: params.product_service,
            customer_service: params.customer_service,
            auth_service: params.auth_service,
            subscription_service,
            subscription_repository: Arc::new(params.subscription_repository),
            coupon_service: params.coupon_service,
            payment_service: Arc::new(params.payment_service),
            digital_product_service,
            bundle_service,
            file_upload_service,
            cart_service: params.cart_service,
            order_service: params.order_service,
            tax_service: params.tax_service,
            shipping_factory: params.shipping_factory,
            checkout_service: params.checkout_service,
            subscription_gateway: params.subscription_gateway,
            inventory_service: params.inventory_service,
            db: params.db,
            redis: params.redis,
            auth_rate_limiter,
            contact_rate_limiter,
            cart_rate_limiter,
            client_ip_resolver,
            login_throttle,
            dummy_password_hash,
            api_key_repository: Arc::new(params.api_key_repository),
            email_channel,
            notification_service,
            notification_from_email,
            notification_admin_email: params.notification_admin_email,
            xero_client,
            branding,
            accounting: params.accounting,
            default_currency: params.default_currency,
            payment_test_mode: params.payment_test_mode,
            disposable_email: Arc::new(
                rcommerce_core::disposable_email::DisposableEmailPolicy::from_config(
                    &params.disposable_email,
                ),
            ),
            turnstile: params.turnstile.clone(),
            settlement_sync,
            admin_session_policy:
                rcommerce_core::services::admin_session::SessionPolicy::from_config(&params.admin),
            admin_origin: params.admin.normalized_origin(),
            admin_two_factor,
        }
    }
}
