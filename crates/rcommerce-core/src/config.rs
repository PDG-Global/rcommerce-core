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

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Main configuration structure for R commerce
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,

    #[serde(default)]
    pub database: DatabaseConfig,

    #[serde(default)]
    pub logging: LoggingConfig,

    #[serde(default)]
    pub cache: CacheConfig,

    #[serde(default)]
    pub security: SecurityConfig,

    #[serde(default)]
    pub media: MediaConfig,

    #[serde(default)]
    pub notifications: NotificationConfig,

    #[serde(default)]
    pub rate_limiting: RateLimitConfig,

    #[serde(default)]
    pub features: FeatureFlags,

    #[serde(default)]
    pub import: ImportConfig,

    #[serde(default)]
    pub tls: TlsConfig,

    #[serde(default)]
    pub dunning: DunningConfig,

    #[serde(default)]
    pub payment: PaymentConfig,

    #[serde(default)]
    pub shipping: ShippingConfig,

    #[serde(default)]
    pub tax: TaxConfig,

    #[serde(default)]
    pub accounting: AccountingConfig,

    /// Store branding (email shell, invoice header/footer, notification vars)
    #[serde(default)]
    pub branding: BrandingConfig,

    #[serde(default)]
    pub orders: OrdersConfig,

    #[serde(default)]
    pub subscriptions: SubscriptionsConfig,

    /// Refusal of customer e-mail addresses on disposable / temporary-inbox
    /// domains (registration, guest checkout, newsletter, contact form).
    #[serde(default)]
    pub disposable_email: DisposableEmailConfig,

    /// Cloudflare Turnstile bot check on the public sign-up and contact
    /// forms. Off by default; when on, both fail closed.
    #[serde(default)]
    pub turnstile: TurnstileConfig,

    /// Browser admin app: lifetimes of the cookie sessions opened by
    /// `POST /api/v1/admin/session`.
    #[serde(default)]
    pub admin: AdminConfig,

    /// Store base currency (ISO code, e.g. "USD", "AUD") used when creating
    /// carts and anywhere a money amount needs a default currency.
    #[serde(default = "default_currency_string")]
    pub default_currency: String,
}

fn default_currency_string() -> String {
    "USD".to_string()
}

/// Subscription billing settings
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubscriptionsConfig {
    /// Enable subscription billing (the background renewal charging loop).
    /// Disabled by default: turning this on starts charging stored-card
    /// consents when subscriptions come due.
    #[serde(default)]
    pub enabled: bool,

    /// Percentage discount applied to the merchandise subtotal when a
    /// checkout includes a subscription option (0 = no discount).
    #[serde(default)]
    pub discount_percent: i64,

    /// How often the background billing loop runs, in minutes.
    #[serde(default = "default_subscription_billing_interval_minutes")]
    pub billing_interval_minutes: u64,
}

impl Default for SubscriptionsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            discount_percent: 0,
            billing_interval_minutes: default_subscription_billing_interval_minutes(),
        }
    }
}

fn default_subscription_billing_interval_minutes() -> u64 {
    60
}

/// Disposable e-mail domain policy. The built-in list (see
/// `crate::disposable_email`) applies unless `enabled = false`; operators can
/// add domains and exempt domains. A domain also covers its subdomains, and
/// an allowlisted domain wins over every block entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisposableEmailConfig {
    /// Refuse new addresses on disposable domains (default: true)
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Extra domains to refuse on top of the built-in list
    #[serde(default)]
    pub blocked_domains: Vec<String>,

    /// Domains always accepted, even when the built-in list or
    /// `blocked_domains` names them (or a parent domain)
    #[serde(default)]
    pub allowed_domains: Vec<String>,
}

impl Default for DisposableEmailConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            blocked_domains: Vec::new(),
            allowed_domains: Vec::new(),
        }
    }
}

/// Cloudflare Turnstile bot check for the public sign-up and contact forms.
///
/// Off by default. When `enabled`, `POST /auth/register` and `POST /contact`
/// fail closed: an unset secret, a missing or empty token, a Cloudflare
/// refusal, or any siteverify error/timeout (5 s) refuses the request and
/// nothing is stored or sent. Generic by design — no store names or hosts are
/// built in; one widget can cover several storefront domains, listed in
/// `allowed_hostnames`. The secret lives only in server config and is never
/// logged (its `Debug` is redacted).
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnstileConfig {
    /// Run the bot check on sign-up and contact (default: false).
    #[serde(default)]
    pub enabled: bool,

    /// Cloudflare Turnstile secret key (server-side only). Required when
    /// enabled; an empty secret fails closed.
    #[serde(default)]
    pub secret: String,

    /// Hostnames a token may be minted for (the storefront domains sharing
    /// the widget). When non-empty, a siteverify success for any other
    /// hostname is refused; empty skips the hostname pin. Case-insensitive.
    #[serde(default)]
    pub allowed_hostnames: Vec<String>,
}

impl std::fmt::Debug for TurnstileConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnstileConfig")
            .field("enabled", &self.enabled)
            .field(
                "secret",
                &if self.secret.is_empty() {
                    ""
                } else {
                    "[redacted]"
                },
            )
            .field("allowed_hostnames", &self.allowed_hostnames)
            .finish()
    }
}

/// `[admin]`: the browser admin app's cookie sessions.
///
/// A session ends after `idle` minutes without an authenticated request, and
/// at `absolute` hours after sign-in whatever the activity. Sessions signed in
/// with a second factor get the longer pair (30 min / 8 h by default), the
/// others the shorter pair (15 min / 4 h).
///
/// Two-factor sign-in (TOTP authenticator apps, see
/// `services::admin_two_factor`) needs `totp_key`: a base64 32-byte key that
/// seals the authenticator secrets at rest (AES-256-GCM). The environment
/// variable `RCOMMERCE_ADMIN_TOTP_KEY` is used when the file does not set it.
/// Without a key, enrolment is refused (`two_factor_unavailable`); accounts
/// that already enrolled cannot finish signing in, so do not remove or change
/// the key while enrolments exist (an operator can `rcommerce admin
/// reset-2fa`). The key is never logged (`Debug` is redacted).
/// `require_2fa = true` confines every admin without a second factor to
/// enrolling one, and needs the key (startup fails otherwise).
///
/// There is deliberately no switch to drop the cookie's `Secure` attribute
/// for plain-http development: the `__Host-` cookie needs it, and current
/// browsers accept Secure cookies from `http://localhost` already.
///
/// `origin` is the one origin the admin app is served from (for example
/// `https://admin.example.com`). Cookie-authenticated requests are checked
/// against it (see `rcommerce_api::admin_session`). Unset, cookie sessions
/// are off: sign-in is refused and the cookie is not honoured. It is never
/// derived from the request's `Host` header.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdminConfig {
    /// The admin app's origin, `scheme://host[:port]` (http or https, no
    /// path). None: cookie admin sessions are disabled.
    #[serde(default)]
    pub origin: Option<String>,
    /// Idle limit of a session signed in without a second factor (minutes)
    #[serde(default = "default_admin_idle_minutes")]
    pub session_idle_minutes: u32,
    /// Absolute limit of a session signed in without a second factor (hours)
    #[serde(default = "default_admin_absolute_hours")]
    pub session_absolute_hours: u32,
    /// Idle limit of a session signed in with a second factor (minutes)
    #[serde(default = "default_admin_idle_minutes_second_factor")]
    pub session_idle_minutes_second_factor: u32,
    /// Absolute limit of a session signed in with a second factor (hours)
    #[serde(default = "default_admin_absolute_hours_second_factor")]
    pub session_absolute_hours_second_factor: u32,
    /// Base64 32-byte key sealing TOTP secrets at rest. None (and no
    /// `RCOMMERCE_ADMIN_TOTP_KEY`): two-factor enrolment is unavailable.
    #[serde(default)]
    pub totp_key: Option<String>,
    /// Require every admin to sign in with a second factor; those without one
    /// may only enrol. Needs `totp_key`.
    #[serde(default)]
    pub require_2fa: bool,
}

/// Environment variable consulted when `admin.totp_key` is not set
pub const ADMIN_TOTP_KEY_ENV: &str = "RCOMMERCE_ADMIN_TOTP_KEY";

impl std::fmt::Debug for AdminConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminConfig")
            .field("origin", &self.origin)
            .field("session_idle_minutes", &self.session_idle_minutes)
            .field("session_absolute_hours", &self.session_absolute_hours)
            .field(
                "session_idle_minutes_second_factor",
                &self.session_idle_minutes_second_factor,
            )
            .field(
                "session_absolute_hours_second_factor",
                &self.session_absolute_hours_second_factor,
            )
            .field("totp_key", &self.totp_key.as_ref().map(|_| "[redacted]"))
            .field("require_2fa", &self.require_2fa)
            .finish()
    }
}

fn default_admin_idle_minutes() -> u32 {
    15
}
fn default_admin_absolute_hours() -> u32 {
    4
}
fn default_admin_idle_minutes_second_factor() -> u32 {
    30
}
fn default_admin_absolute_hours_second_factor() -> u32 {
    8
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            origin: None,
            session_idle_minutes: default_admin_idle_minutes(),
            session_absolute_hours: default_admin_absolute_hours(),
            session_idle_minutes_second_factor: default_admin_idle_minutes_second_factor(),
            session_absolute_hours_second_factor: default_admin_absolute_hours_second_factor(),
            totp_key: None,
            require_2fa: false,
        }
    }
}

/// Normalise a web origin for comparison: `scheme://host[:port]` with the
/// scheme and host lowercased (IDNA hosts in their ASCII form) and the
/// scheme's default port left out, i.e. the form browsers send in `Origin`.
///
/// Refuses anything that is not exactly an origin: schemes other than http
/// and https, a missing host, user info, a path other than a lone `/`, a
/// query or a fragment. `null` (an opaque origin) is refused too.
pub fn normalize_origin(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    let url = url::Url::parse(trimmed).map_err(|e| format!("{trimmed:?} is not an origin: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("{trimmed:?} is not an http or https origin"));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(format!("{trimmed:?} has no host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("{trimmed:?} must not carry user info"));
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(format!(
            "{trimmed:?} must be scheme://host[:port] with no path, query or fragment"
        ));
    }
    Ok(url.origin().ascii_serialization())
}

impl AdminConfig {
    /// `origin` normalised for comparison, if set and valid. `validate` (run
    /// at startup) rejects an invalid one, so None means "disabled".
    pub fn normalized_origin(&self) -> Option<String> {
        self.origin
            .as_deref()
            .and_then(|origin| normalize_origin(origin).ok())
    }

    /// The configured TOTP key material: `totp_key`, else
    /// `RCOMMERCE_ADMIN_TOTP_KEY` (blank counts as unset)
    fn totp_key_material(&self) -> Option<String> {
        self.totp_key
            .clone()
            .filter(|key| !key.trim().is_empty())
            .or_else(|| {
                std::env::var(ADMIN_TOTP_KEY_ENV)
                    .ok()
                    .filter(|key| !key.trim().is_empty())
            })
    }

    /// The key sealing TOTP secrets, if configured. An invalid key is an
    /// error (the message never contains the key).
    pub fn totp_key(&self) -> Result<Option<crate::services::admin_two_factor::TotpKey>, String> {
        self.totp_key_material()
            .map(|material| {
                crate::services::admin_two_factor::TotpKey::from_base64(&material)
                    .map_err(|e| format!("admin.totp_key ({ADMIN_TOTP_KEY_ENV}) {e}"))
            })
            .transpose()
    }

    /// `origin`, if set, is a valid origin; every limit is positive and no
    /// idle limit outlasts its absolute one; `totp_key`, if set, is a base64
    /// 32-byte key, and set whenever `require_2fa` is on.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(origin) = &self.origin {
            normalize_origin(origin).map_err(|e| format!("admin.origin: {e}"))?;
        }
        let key = self.totp_key()?;
        if self.require_2fa && key.is_none() {
            return Err(format!(
                "admin.require_2fa = true needs admin.totp_key (or {ADMIN_TOTP_KEY_ENV}): \
                 a base64-encoded 32-byte key"
            ));
        }
        let pairs = [
            (
                "session_idle_minutes",
                self.session_idle_minutes,
                "session_absolute_hours",
                self.session_absolute_hours,
            ),
            (
                "session_idle_minutes_second_factor",
                self.session_idle_minutes_second_factor,
                "session_absolute_hours_second_factor",
                self.session_absolute_hours_second_factor,
            ),
        ];
        for (idle_name, idle, absolute_name, absolute) in pairs {
            if idle == 0 || absolute == 0 {
                return Err(format!(
                    "admin.{idle_name} and admin.{absolute_name} must be greater than 0"
                ));
            }
            if u64::from(idle) > u64::from(absolute) * 60 {
                return Err(format!(
                    "admin.{idle_name} ({idle} min) must not exceed admin.{absolute_name} \
                     ({absolute} h)"
                ));
            }
        }
        Ok(())
    }
}

/// Order lifecycle settings
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OrdersConfig {
    /// Automatically cancel orders that stay in `pending` status with an
    /// unfinished payment after this many minutes. Releases the held
    /// inventory. None (the default) disables the sweeper.
    pub auto_cancel_pending_minutes: Option<u64>,
}

fn default_brand_name() -> String {
    "Store".to_string()
}
fn default_brand_support_email() -> String {
    "support@example.com".to_string()
}
fn default_brand_site_url() -> String {
    "http://localhost:3000".to_string()
}
fn default_brand_logo_url() -> String {
    String::new()
}
fn default_brand_accent_color() -> String {
    "#ff4d00".to_string()
}

/// Store branding used across customer-facing emails and invoices.
/// All fields default to neutral placeholder values so unconfigured
/// installs render generic branding; set `[branding]` in the config file
/// to customize.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrandingConfig {
    #[serde(default = "default_brand_name")]
    pub name: String,
    #[serde(default = "default_brand_support_email")]
    pub support_email: String,
    #[serde(default = "default_brand_site_url")]
    pub site_url: String,
    #[serde(default = "default_brand_logo_url")]
    pub logo_url: String,
    #[serde(default = "default_brand_accent_color")]
    pub accent_color: String,
}

impl Default for BrandingConfig {
    fn default() -> Self {
        Self {
            name: default_brand_name(),
            support_email: default_brand_support_email(),
            site_url: default_brand_site_url(),
            logo_url: default_brand_logo_url(),
            accent_color: default_brand_accent_color(),
        }
    }
}

impl Config {
    /// Load configuration from a TOML file
    pub fn load(path: &str) -> Result<Self, crate::Error> {
        use crate::Error;

        let contents = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("Failed to read config file: {}", e)))?;

        let config: Config = toml::from_str(&contents)
            .map_err(|e| Error::Config(format!("Failed to parse config: {}", e)))?;

        config.validate()?;

        Ok(config)
    }

    /// Load configuration from environment variables
    pub fn from_env() -> Result<Self, crate::Error> {
        // Try to load from RCOMMERCE_CONFIG env var first
        if let Ok(config_path) = std::env::var("RCOMMERCE_CONFIG") {
            return Self::load(&config_path);
        }

        // Try default locations
        let default_paths = [
            "./config/default.toml",
            "./config/production.toml",
            "/etc/rcommerce/config.toml",
        ];

        for path in &default_paths {
            if Path::new(path).exists() {
                return Self::load(path);
            }
        }

        // Return default config if no file found
        Ok(Self::default())
    }

    /// Validate configuration
    pub fn validate(&self) -> Result<(), crate::Error> {
        use crate::Error;

        // Validate server config
        if self.server.port == 0 {
            return Err(Error::Config("Invalid server port".to_string()));
        }

        // Validate database config
        if self.database.pool_size == 0 {
            return Err(Error::Config("Database pool size must be > 0".to_string()));
        }

        // Validate cache config
        if self.cache.max_size_mb > Some(10000) {
            return Err(Error::Config("Cache size too large (max 10GB)".to_string()));
        }

        // Validate JWT secret
        if self.security.jwt.secret.is_empty() {
            return Err(Error::Config(
                "JWT secret is not configured. Please set security.jwt.secret in your config file."
                    .to_string(),
            ));
        }
        if self.security.jwt.secret.len() < 32 {
            return Err(Error::Config(
                "JWT secret must be at least 32 bytes long".to_string(),
            ));
        }

        // A configured expiry_hours overrides the 30-minute access-token
        // default. Long lifetimes widen the window in which an access token
        // issued before logout or a password change stays usable (access
        // tokens are stateless and cannot be revoked individually).
        if let Some(hours) = self.security.jwt.expiry_hours {
            if hours > 1 {
                tracing::warn!(
                    expiry_hours = hours,
                    "security.jwt.expiry_hours overrides the 30-minute access-token default; \
                     prefer expiry_minutes — logout and password change cannot revoke \
                     already-issued access tokens"
                );
            }
        }

        // Turnstile: enabled with no secret would start fine and then refuse
        // every sign-up and contact while telling the user to "complete the bot
        // check" — a misconfiguration, so refuse to start instead.
        if self.turnstile.enabled && self.turnstile.secret.trim().is_empty() {
            return Err(Error::Config(
                "turnstile.enabled is true but turnstile.secret is empty. Set the \
                 Cloudflare Turnstile secret, or set turnstile.enabled = false."
                    .to_string(),
            ));
        }
        self.admin.validate().map_err(Error::Config)?;

        // Cloudflare's hostname carries no port, so an allowed_hostnames entry
        // with a ':' can never match; warn so the operator notices.
        for host in &self.turnstile.allowed_hostnames {
            if host.contains(':') {
                tracing::warn!(
                    hostname = %host,
                    "turnstile.allowed_hostnames entry contains ':' — Cloudflare's \
                     hostname has no port, so this entry never matches; use the bare \
                     hostname"
                );
            }
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,

    #[serde(default = "default_port")]
    pub port: u16,

    #[serde(default = "default_workers")]
    pub worker_threads: usize,

    #[serde(default = "default_graceful_shutdown")]
    pub graceful_shutdown_timeout_secs: u64,

    #[serde(default)]
    pub cors: CorsConfig,

    #[serde(default)]
    pub limits: LimitsConfig,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            worker_threads: default_workers(),
            graceful_shutdown_timeout_secs: default_graceful_shutdown(),
            cors: CorsConfig::default(),
            limits: LimitsConfig::default(),
        }
    }
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}

fn default_port() -> u16 {
    8080
}

fn default_workers() -> usize {
    0 // 0 means use number of CPU cores
}

fn default_graceful_shutdown() -> u64 {
    30
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorsConfig {
    /// When false, no cross-origin request is allowed (no CORS headers are
    /// sent); same-origin and non-browser clients are unaffected
    #[serde(default = "default_true")]
    pub enabled: bool,

    #[serde(default = "default_allowed_origins")]
    pub allowed_origins: Vec<String>,

    #[serde(default = "default_allowed_methods")]
    pub allowed_methods: Vec<String>,

    #[serde(default = "default_allowed_headers")]
    pub allowed_headers: Vec<String>,

    #[serde(default = "default_true")]
    pub allow_credentials: bool,

    #[serde(default)]
    pub max_age: Option<u64>,
}

impl Default for CorsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allowed_origins: default_allowed_origins(),
            allowed_methods: default_allowed_methods(),
            allowed_headers: default_allowed_headers(),
            allow_credentials: true,
            max_age: Some(3600),
        }
    }
}

/// Default CORS origins: restrictive single-origin local development default.
/// The wildcard "*" must be opted into explicitly in configuration; the server
/// logs a security warning at startup when "*" is used.
fn default_allowed_origins() -> Vec<String> {
    vec!["http://localhost:3000".to_string()]
}

/// Default CORS methods, also used when a `[server.cors]` section leaves them
/// out (an empty list would make every preflight fail)
fn default_allowed_methods() -> Vec<String> {
    ["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"]
        .into_iter()
        .map(String::from)
        .collect()
}

/// Default CORS request headers, also used when a `[server.cors]` section
/// leaves them out (without `Authorization` no API call could carry a token)
fn default_allowed_headers() -> Vec<String> {
    ["Content-Type", "Authorization", "X-Requested-With"]
        .into_iter()
        .map(String::from)
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitsConfig {
    #[serde(default = "default_max_request_size")]
    pub max_request_size_mb: u64,

    #[serde(default = "default_rate_limit")]
    pub rate_limit_per_minute: u64,

    #[serde(default = "default_burst")]
    pub rate_limit_burst: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_request_size_mb: default_max_request_size(),
            rate_limit_per_minute: default_rate_limit(),
            rate_limit_burst: default_burst(),
        }
    }
}

fn default_max_request_size() -> u64 {
    10 // 10MB
}

fn default_rate_limit() -> u64 {
    1000 // requests per minute
}

fn default_burst() -> u64 {
    200
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    #[serde(default = "default_db_type")]
    pub db_type: DatabaseType,

    pub host: String,

    #[serde(default = "default_db_port")]
    pub port: u16,

    pub database: String,
    pub username: String,
    pub password: String,

    #[serde(default = "default_pool_size")]
    pub pool_size: u32,

    #[serde(default)]
    pub ssl_mode: SslMode,
}

impl DatabaseConfig {
    /// Build database connection URL
    pub fn url(&self) -> String {
        format!(
            "postgres://{}:{}@{}:{}/{}",
            self.username, self.password, self.host, self.port, self.database
        )
    }
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            db_type: default_db_type(),
            host: "localhost".to_string(),
            port: default_db_port(),
            database: "rcommerce".to_string(),
            username: "rcommerce".to_string(),
            password: "password".to_string(),
            pool_size: default_pool_size(),
            ssl_mode: SslMode::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum DatabaseType {
    Postgres,
}

fn default_db_type() -> DatabaseType {
    DatabaseType::Postgres
}

fn default_db_port() -> u16 {
    5432 // PostgreSQL default
}

fn default_pool_size() -> u32 {
    20
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
pub enum SslMode {
    Disable,
    #[default]
    Prefer,
    Require,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggingConfig {
    #[serde(default = "default_log_level")]
    pub level: String,

    #[serde(default = "default_log_format")]
    pub format: LogFormat,

    #[serde(default)]
    pub file: Option<FileLogConfig>,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            format: default_log_format(),
            file: None,
        }
    }
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_log_format() -> LogFormat {
    LogFormat::Json
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum LogFormat {
    Json,
    Text,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileLogConfig {
    pub path: String,
    pub rotation: LogRotation,
    #[serde(default)]
    pub max_size_mb: Option<u64>,
    #[serde(default)]
    pub max_files: Option<u32>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum LogRotation {
    Daily,
    Hourly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    #[serde(default = "default_cache_type")]
    pub cache_type: CacheType,

    #[serde(default = "default_cache_max_size")]
    pub max_size_mb: Option<u64>,

    pub redis_url: Option<String>,

    #[serde(default = "default_redis_pool_size")]
    pub redis_pool_size: u32,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            cache_type: default_cache_type(),
            max_size_mb: default_cache_max_size(),
            redis_url: None,
            redis_pool_size: default_redis_pool_size(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum CacheType {
    Memory,
    Redis,
}

fn default_cache_type() -> CacheType {
    CacheType::Memory
}

fn default_cache_max_size() -> Option<u64> {
    Some(100) // 100MB
}

fn default_redis_pool_size() -> u32 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityConfig {
    #[serde(default = "default_api_key_prefix_length")]
    pub api_key_prefix_length: usize,

    #[serde(default = "default_api_secret_length")]
    pub api_key_secret_length: usize,

    #[serde(default)]
    pub jwt: JwtConfig,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            api_key_prefix_length: default_api_key_prefix_length(),
            api_key_secret_length: default_api_secret_length(),
            jwt: JwtConfig::default(),
        }
    }
}

fn default_api_key_prefix_length() -> usize {
    8
}

fn default_api_secret_length() -> usize {
    32
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtConfig {
    #[serde(default = "default_jwt_secret")]
    pub secret: String,

    /// Access-token lifetime in minutes (default 30). Short enough that a
    /// stolen access token dies quickly after logout or a password change;
    /// clients refresh quietly in the background.
    #[serde(default = "default_jwt_expiry_minutes")]
    pub expiry_minutes: u64,

    /// Legacy explicit override in whole hours. When set it wins over
    /// `expiry_minutes`, so existing configs keep their configured lifetime.
    #[serde(default)]
    pub expiry_hours: Option<u64>,

    #[serde(default = "default_jwt_refresh_expiry")]
    pub refresh_expiry_hours: u64,
}

impl JwtConfig {
    /// Effective access-token lifetime in minutes
    pub fn access_lifetime_minutes(&self) -> u64 {
        match self.expiry_hours {
            Some(hours) => hours.saturating_mul(60),
            None => self.expiry_minutes,
        }
    }
}

impl Default for JwtConfig {
    fn default() -> Self {
        Self {
            secret: default_jwt_secret(),
            expiry_minutes: default_jwt_expiry_minutes(),
            expiry_hours: None,
            refresh_expiry_hours: default_jwt_refresh_expiry(),
        }
    }
}

fn default_jwt_secret() -> String {
    // JWT secret must be explicitly configured
    // Return empty string to force validation failure if not set
    String::new()
}

fn default_jwt_expiry_minutes() -> u64 {
    30
}

fn default_jwt_refresh_expiry() -> u64 {
    24 * 7 // 7 days
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaConfig {
    #[serde(default = "default_storage_type")]
    pub storage_type: StorageType,

    pub local_path: Option<String>,
    pub local_base_url: Option<String>,

    pub s3_region: Option<String>,
    pub s3_bucket: Option<String>,
    pub s3_access_key: Option<String>,
    pub s3_secret_key: Option<String>,
    pub s3_endpoint: Option<String>,

    #[serde(default)]
    pub image_processing: ImageProcessingConfig,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            storage_type: default_storage_type(),
            local_path: Some("./uploads".to_string()),
            local_base_url: Some("http://localhost:8080/uploads".to_string()),
            s3_region: None,
            s3_bucket: None,
            s3_access_key: None,
            s3_secret_key: None,
            s3_endpoint: None,
            image_processing: ImageProcessingConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum StorageType {
    Local,
    S3,
    Gcs,
    Azure,
}

fn default_storage_type() -> StorageType {
    StorageType::Local
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageProcessingConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,

    #[serde(default = "default_image_quality")]
    pub default_quality: u8,

    #[serde(default = "default_image_sizes")]
    pub sizes: Vec<ImageSize>,
}

impl Default for ImageProcessingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            default_quality: default_image_quality(),
            sizes: default_image_sizes(),
        }
    }
}

fn default_image_quality() -> u8 {
    85
}

fn default_image_sizes() -> Vec<ImageSize> {
    vec![
        ImageSize {
            name: "thumbnail".to_string(),
            width: 150,
            height: 150,
            crop: true,
        },
        ImageSize {
            name: "small".to_string(),
            width: 300,
            height: 300,
            crop: false,
        },
        ImageSize {
            name: "medium".to_string(),
            width: 600,
            height: 600,
            crop: false,
        },
        ImageSize {
            name: "large".to_string(),
            width: 1200,
            height: 1200,
            crop: false,
        },
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageSize {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub crop: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Recipient for shop-operator notifications (e.g. new-order alerts).
    /// Falls back to the configured sender address when unset.
    #[serde(default)]
    pub admin_email: Option<String>,

    #[serde(default)]
    pub email: EmailConfig,

    #[serde(default)]
    pub sms: SmsConfig,
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            admin_email: None,
            email: EmailConfig::default(),
            sms: SmsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailConfig {
    #[serde(default)]
    pub smtp_host: Option<String>,
    pub smtp_port: Option<u16>,
    pub smtp_user: Option<String>,
    pub smtp_pass: Option<String>,
    pub from_name: Option<String>,
    pub from_email: Option<String>,
    #[serde(default = "default_true")]
    pub smtp_tls: bool,
    /// Postmark server API token (if using Postmark instead of SMTP)
    pub postmark_token: Option<String>,
    /// Postmark message stream (default: "outbound")
    pub postmark_stream: Option<String>,
}

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            smtp_host: None,
            smtp_port: None,
            smtp_user: None,
            smtp_pass: None,
            from_name: None,
            from_email: None,
            smtp_tls: true,
            postmark_token: None,
            postmark_stream: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SmsConfig {
    #[serde(default)]
    pub provider: Option<String>,
    pub twilio_account_sid: Option<String>,
    pub twilio_auth_token: Option<String>,
    pub twilio_from_number: Option<String>,
}

/// Rate limiting configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitConfig {
    /// Enable rate limiting
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Maximum requests per minute from a single IP
    #[serde(default = "default_rate_limit_minute")]
    pub requests_per_minute: u32,

    /// Maximum requests per hour from a single IP
    #[serde(default = "default_rate_limit_hour")]
    pub requests_per_hour: u32,

    /// Maximum requests per day from a single IP
    #[serde(default = "default_rate_limit_day")]
    pub requests_per_day: u32,

    /// Maximum concurrent connections per IP
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent_per_ip: u32,

    /// Enable API key rate limiting (more permissive)
    #[serde(default = "default_true")]
    pub api_key_limiting: bool,

    /// Maximum requests per minute with valid API key
    #[serde(default = "default_rate_limit_api_key")]
    pub api_key_requests_per_minute: u32,

    /// Blocklist of IP addresses
    #[serde(default)]
    pub blocklist: Vec<String>,

    /// Allowlist of trusted IP addresses
    #[serde(default)]
    pub allowlist: Vec<String>,

    /// CIDR ranges of trusted reverse proxies (e.g. "127.0.0.0/8", "10.0.0.0/8").
    /// When the TCP peer is one of these, X-Forwarded-For is walked
    /// right-to-left past the trusted proxies to find the client IP.
    /// Forwarding headers from any other peer are ignored. Invalid CIDRs are
    /// a startup error.
    #[serde(default)]
    pub trusted_proxies: Vec<String>,

    /// Maximum number of X-Forwarded-For entries accepted from a trusted
    /// proxy; longer chains are rejected (fail closed).
    #[serde(default = "default_max_forwarded_hops")]
    pub max_forwarded_hops: usize,

    /// Hard cap on the number of client IPs tracked by the in-memory
    /// limiters; oldest expired/idle entries are evicted beyond this.
    #[serde(default = "default_max_tracked_ips")]
    pub max_tracked_ips: usize,

    /// Login throttling: maximum login attempts per source IP per window
    /// (counts every attempt, successful or not).
    #[serde(default = "default_login_ip_max_attempts")]
    pub login_ip_max_attempts: u32,

    /// Login throttling: maximum failed passwords per (IP, e-mail) pair per
    /// window. There is deliberately no account-only lock: an attacker can
    /// only lock their own IP out of a given account.
    #[serde(default = "default_login_pair_max_failures")]
    pub login_pair_max_failures: u32,

    /// Login throttling window in seconds (applies to both budgets).
    #[serde(default = "default_login_window_secs")]
    pub login_window_secs: u64,

    /// Enable DDoS protection mode (stricter limits under attack)
    #[serde(default = "default_true")]
    pub ddos_protection: bool,

    /// Response headers to include rate limit info
    #[serde(default = "default_true")]
    pub expose_headers: bool,

    /// Store rate limit data in Redis (true) or memory (false)
    #[serde(default = "default_false")]
    pub use_redis: bool,

    /// Redis connection string
    #[serde(default)]
    pub redis_url: Option<String>,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            requests_per_minute: 60,
            requests_per_hour: 1000,
            requests_per_day: 10000,
            max_concurrent_per_ip: 10,
            api_key_limiting: true,
            api_key_requests_per_minute: 1000,
            blocklist: vec![],
            allowlist: vec![],
            trusted_proxies: vec![],
            max_forwarded_hops: default_max_forwarded_hops(),
            max_tracked_ips: default_max_tracked_ips(),
            login_ip_max_attempts: default_login_ip_max_attempts(),
            login_pair_max_failures: default_login_pair_max_failures(),
            login_window_secs: default_login_window_secs(),
            ddos_protection: true,
            expose_headers: true,
            use_redis: false,
            redis_url: None,
        }
    }
}

// Default value helper functions
fn default_true() -> bool {
    true
}
fn default_false() -> bool {
    false
}
fn default_rate_limit_minute() -> u32 {
    60
}
fn default_rate_limit_hour() -> u32 {
    1000
}
fn default_rate_limit_day() -> u32 {
    10000
}
fn default_max_concurrent() -> u32 {
    10
}
fn default_rate_limit_api_key() -> u32 {
    1000
}
fn default_max_forwarded_hops() -> usize {
    8
}
fn default_max_tracked_ips() -> usize {
    50_000
}
fn default_login_ip_max_attempts() -> u32 {
    30
}
fn default_login_pair_max_failures() -> u32 {
    10
}
fn default_login_window_secs() -> u64 {
    15 * 60
}

impl RateLimitConfig {
    /// Parse and validate the configured trusted-proxy CIDRs. Returns an
    /// error describing every invalid entry (startup aborts on error).
    pub fn trusted_proxy_nets(&self) -> std::result::Result<Vec<ipnet::IpNet>, String> {
        let mut nets = Vec::with_capacity(self.trusted_proxies.len());
        let mut errors = Vec::new();
        for cidr in &self.trusted_proxies {
            match cidr.parse::<ipnet::IpNet>() {
                Ok(net) => nets.push(net),
                Err(_) => errors.push(format!("'{}' is not a valid CIDR", cidr)),
            }
        }
        if errors.is_empty() {
            Ok(nets)
        } else {
            Err(format!(
                "Invalid [rate_limiting].trusted_proxies entries: {}",
                errors.join(", ")
            ))
        }
    }
}

/// Feature flags
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeatureFlags {
    #[serde(default = "default_true")]
    pub debug_api: bool,

    #[serde(default = "default_true")]
    pub metrics: bool,

    #[serde(default = "default_true")]
    pub health_check: bool,

    #[serde(default)]
    pub experimental: bool,
}

impl Default for FeatureFlags {
    fn default() -> Self {
        Self {
            debug_api: true,
            metrics: true,
            health_check: true,
            experimental: false,
        }
    }
}

/// Import configuration for platform API keys and settings
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ImportConfig {
    /// Shopify API configuration
    #[serde(default)]
    pub shopify: Option<PlatformImportConfig>,

    /// WooCommerce API configuration
    #[serde(default)]
    pub woocommerce: Option<PlatformImportConfig>,

    /// Magento API configuration
    #[serde(default)]
    pub magento: Option<PlatformImportConfig>,

    /// Medusa API configuration
    #[serde(default)]
    pub medusa: Option<PlatformImportConfig>,

    /// Default import options
    #[serde(default)]
    pub default_options: DefaultImportOptions,
}

/// Platform-specific import configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformImportConfig {
    /// API base URL
    pub api_url: String,

    /// API key or access token
    pub api_key: String,

    /// API secret (for WooCommerce)
    #[serde(default)]
    pub api_secret: Option<String>,

    /// Additional headers
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,

    /// Default entity types to import
    #[serde(default = "default_import_entities")]
    pub entities: Vec<String>,
}

/// Default import options
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefaultImportOptions {
    /// Default batch size
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,

    /// Skip existing records by default
    #[serde(default = "default_true")]
    pub skip_existing: bool,

    /// Continue on error by default
    #[serde(default = "default_true")]
    pub continue_on_error: bool,
}

impl Default for DefaultImportOptions {
    fn default() -> Self {
        Self {
            batch_size: 100,
            skip_existing: true,
            continue_on_error: true,
        }
    }
}

fn default_import_entities() -> Vec<String> {
    vec!["all".to_string()]
}

fn default_batch_size() -> usize {
    100
}

/// TLS configuration for secure HTTPS
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TlsConfig {
    /// Enable TLS/HTTPS
    #[serde(default = "default_false")]
    pub enabled: bool,

    /// Minimum TLS version (1.3 strongly recommended)
    #[serde(default = "default_min_tls_version")]
    pub min_tls_version: TlsVersion,

    /// Maximum TLS version
    #[serde(default = "default_max_tls_version")]
    pub max_tls_version: TlsVersion,

    /// Certificate file path (for manual certs)
    pub cert_file: Option<PathBuf>,

    /// Private key file path (for manual certs)
    pub key_file: Option<PathBuf>,

    /// Let's Encrypt configuration
    #[serde(default)]
    pub lets_encrypt: Option<LetsEncryptConfig>,

    /// HSTS (HTTP Strict Transport Security) configuration
    #[serde(default)]
    pub hsts: Option<HstsConfig>,

    /// Cipher suites (defaults to modern, secure ciphers)
    #[serde(default)]
    pub cipher_suites: Vec<String>,

    /// Enable OCSP stapling
    #[serde(default = "default_true")]
    pub ocsp_stapling: bool,

    /// HTTP port for ACME challenges and redirects (default: 80)
    #[serde(default = "default_http_port")]
    pub http_port: u16,

    /// HTTPS port (default: 443)
    #[serde(default = "default_https_port")]
    pub https_port: u16,
}

impl Default for TlsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_tls_version: default_min_tls_version(),
            max_tls_version: default_max_tls_version(),
            cert_file: None,
            key_file: None,
            lets_encrypt: None,
            hsts: None,
            cipher_suites: vec![],
            ocsp_stapling: true,
            http_port: 80,
            https_port: 443,
        }
    }
}

impl TlsConfig {
    /// Validate TLS configuration
    pub fn validate(&self) -> Result<(), String> {
        if self.enabled {
            // Check if either manual certs or Let's Encrypt is configured
            let has_manual_certs = self.cert_file.is_some() && self.key_file.is_some();
            let has_lets_encrypt = self
                .lets_encrypt
                .as_ref()
                .map(|le| le.enabled)
                .unwrap_or(false);

            if !has_manual_certs && !has_lets_encrypt {
                return Err(
                    "Either certificate files or Let's Encrypt must be configured when TLS is enabled".to_string(),
                );
            }

            // Verify TLS version is at least 1.2 (1.3 recommended)
            if self.min_tls_version < TlsVersion::Tls1_2 {
                return Err("Minimum TLS version must be 1.2 or higher".to_string());
            }
        }

        Ok(())
    }

    /// Check if this is using Let's Encrypt
    pub fn uses_lets_encrypt(&self) -> bool {
        self.enabled
            && self
                .lets_encrypt
                .as_ref()
                .map(|le| le.enabled)
                .unwrap_or(false)
    }

    /// Check if this is using manual certificates
    pub fn uses_manual_certs(&self) -> bool {
        self.enabled && self.cert_file.is_some() && self.key_file.is_some()
    }
}

/// TLS version enum
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
pub enum TlsVersion {
    #[serde(rename = "1.2")]
    Tls1_2,
    #[serde(rename = "1.3")]
    #[default]
    Tls1_3,
}

fn default_min_tls_version() -> TlsVersion {
    TlsVersion::Tls1_3
}

fn default_max_tls_version() -> TlsVersion {
    TlsVersion::Tls1_3
}

fn default_http_port() -> u16 {
    80
}

fn default_https_port() -> u16 {
    443
}

/// Let's Encrypt configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LetsEncryptConfig {
    /// Enable automatic certificate provisioning
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Contact email for Let's Encrypt account
    pub email: String,

    /// Domain(s) to get certificates for
    pub domains: Vec<String>,

    /// ACME directory URL (production or staging)
    #[serde(default = "default_acme_directory")]
    pub acme_directory: String,

    /// Use staging server for testing (default: false)
    #[serde(default)]
    pub use_staging: bool,

    /// Certificate renewal threshold (days before expiry)
    #[serde(default = "default_renewal_days")]
    pub renewal_threshold_days: i32,

    /// Auto-renew certificates
    #[serde(default = "default_true")]
    pub auto_renew: bool,

    /// Certificate cache directory
    #[serde(default = "default_cert_cache_dir")]
    pub cache_dir: PathBuf,
}

impl Default for LetsEncryptConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            email: String::new(),
            domains: vec![],
            acme_directory: default_acme_directory(),
            use_staging: false,
            renewal_threshold_days: 30,
            auto_renew: true,
            cache_dir: default_cert_cache_dir(),
        }
    }
}

impl LetsEncryptConfig {
    /// Validate Let's Encrypt configuration
    pub fn validate(&self) -> Result<(), String> {
        if self.enabled {
            if self.email.is_empty() {
                return Err("Let's Encrypt email is required".to_string());
            }

            if self.domains.is_empty() {
                return Err("At least one domain is required for Let's Encrypt".to_string());
            }

            // Validate domains
            for domain in &self.domains {
                if !domain.contains('.') {
                    return Err(format!("Invalid domain: {}", domain));
                }
            }
        }

        Ok(())
    }
}

/// HSTS (HTTP Strict Transport Security) configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HstsConfig {
    /// Enable HSTS
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Max age in seconds (default: 1 year)
    #[serde(default = "default_hsts_max_age")]
    pub max_age: u64,

    /// Include subdomains
    #[serde(default = "default_true")]
    pub include_subdomains: bool,

    /// Preload in browsers
    #[serde(default)]
    pub preload: bool,
}

impl Default for HstsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_age: 31_536_000, // 1 year in seconds
            include_subdomains: true,
            preload: false,
        }
    }
}

impl HstsConfig {
    /// Generate HSTS header value
    pub fn header_value(&self) -> String {
        let mut parts = vec![format!("max-age={}", self.max_age)];

        if self.include_subdomains {
            parts.push("includeSubDomains".to_string());
        }

        if self.preload {
            parts.push("preload".to_string());
        }

        parts.join("; ")
    }
}

fn default_acme_directory() -> String {
    "https://acme-v02.api.letsencrypt.org/directory".to_string()
}

fn default_renewal_days() -> i32 {
    30
}

fn default_cert_cache_dir() -> PathBuf {
    PathBuf::from("/var/lib/rcommerce/certs")
}

fn default_hsts_max_age() -> u64 {
    31_536_000 // 1 year
}

/// Dunning (payment retry) configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DunningConfig {
    /// Enable dunning process
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Number of retry attempts before cancellation
    #[serde(default = "default_max_retries")]
    pub max_retries: i32,

    /// Retry intervals in days (e.g., [1, 3, 7] = retry after 1 day, 3 days, 7 days)
    #[serde(default = "default_retry_intervals")]
    pub retry_intervals_days: Vec<i32>,

    /// Grace period in days (subscription remains active during retries)
    #[serde(default = "default_grace_period_days")]
    pub grace_period_days: i32,

    /// Send email on first failure
    #[serde(default = "default_true")]
    pub email_on_first_failure: bool,

    /// Send email on final failure (before cancellation)
    #[serde(default = "default_true")]
    pub email_on_final_failure: bool,

    /// Apply late fees after N retries (None = no late fees)
    #[serde(default)]
    pub late_fee_after_retry: Option<i32>,

    /// Late fee amount
    #[serde(default)]
    pub late_fee_amount: Option<rust_decimal::Decimal>,

    /// Per-gateway dunning configurations
    #[serde(default)]
    pub gateway_configs: std::collections::HashMap<String, GatewayDunningConfig>,

    /// Email template configuration
    #[serde(default)]
    pub email_templates: DunningEmailTemplates,

    /// Background job interval in minutes
    #[serde(default = "default_dunning_job_interval")]
    pub job_interval_minutes: i32,
}

impl Default for DunningConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 3,
            retry_intervals_days: vec![1, 3, 7],
            grace_period_days: 14,
            email_on_first_failure: true,
            email_on_final_failure: true,
            late_fee_after_retry: None,
            late_fee_amount: None,
            gateway_configs: std::collections::HashMap::new(),
            email_templates: DunningEmailTemplates::default(),
            job_interval_minutes: 60,
        }
    }
}

/// Per-gateway dunning configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayDunningConfig {
    /// Override max retries for this gateway
    #[serde(default)]
    pub max_retries: Option<i32>,

    /// Override retry intervals for this gateway
    #[serde(default)]
    pub retry_intervals_days: Option<Vec<i32>>,

    /// Gateway-specific grace period
    #[serde(default)]
    pub grace_period_days: Option<i32>,

    /// Enable/disable dunning for this gateway
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// Dunning email template configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DunningEmailTemplates {
    /// Template for first failure notification
    #[serde(default = "default_first_failure_template")]
    pub first_failure: String,

    /// Template for retry failure notification
    #[serde(default = "default_retry_failure_template")]
    pub retry_failure: String,

    /// Template for final notice before cancellation
    #[serde(default = "default_final_notice_template")]
    pub final_notice: String,

    /// Template for cancellation notification
    #[serde(default = "default_cancellation_template")]
    pub cancellation: String,

    /// Template for payment recovered confirmation
    #[serde(default = "default_recovered_template")]
    pub recovered: String,

    /// Email sender name
    #[serde(default)]
    pub from_name: Option<String>,

    /// Email sender address
    #[serde(default)]
    pub from_email: Option<String>,

    /// Reply-to address
    #[serde(default)]
    pub reply_to: Option<String>,
}

impl Default for DunningEmailTemplates {
    fn default() -> Self {
        Self {
            first_failure: default_first_failure_template(),
            retry_failure: default_retry_failure_template(),
            final_notice: default_final_notice_template(),
            cancellation: default_cancellation_template(),
            recovered: default_recovered_template(),
            from_name: None,
            from_email: None,
            reply_to: None,
        }
    }
}

fn default_max_retries() -> i32 {
    3
}

fn default_retry_intervals() -> Vec<i32> {
    vec![1, 3, 7]
}

fn default_grace_period_days() -> i32 {
    14
}

fn default_dunning_job_interval() -> i32 {
    60 // Run every hour
}

fn default_first_failure_template() -> String {
    "dunning/first_failure".to_string()
}

fn default_retry_failure_template() -> String {
    "dunning/retry_failure".to_string()
}

fn default_final_notice_template() -> String {
    "dunning/final_notice".to_string()
}

fn default_cancellation_template() -> String {
    "dunning/cancellation".to_string()
}

fn default_recovered_template() -> String {
    "dunning/recovered".to_string()
}

/// Payment gateway configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentConfig {
    /// Default payment gateway ID
    #[serde(default = "default_payment_gateway")]
    pub default_gateway: String,

    /// Enable test mode for payments
    #[serde(default)]
    pub test_mode: bool,

    /// Stripe configuration
    #[serde(default)]
    pub stripe: StripeConfig,

    /// WeChat Pay configuration
    #[serde(default)]
    pub wechatpay: WeChatPayConfig,

    /// AliPay configuration
    #[serde(default)]
    pub alipay: AliPayConfig,

    /// Airwallex configuration
    #[serde(default)]
    pub airwallex: AirwallexConfig,
}

fn default_payment_gateway() -> String {
    "mock".to_string()
}

impl Default for PaymentConfig {
    fn default() -> Self {
        Self {
            default_gateway: default_payment_gateway(),
            test_mode: false,
            stripe: StripeConfig::default(),
            wechatpay: WeChatPayConfig::default(),
            alipay: AliPayConfig::default(),
            airwallex: AirwallexConfig::default(),
        }
    }
}

/// Stripe payment gateway configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StripeConfig {
    /// Enable Stripe gateway
    #[serde(default)]
    pub enabled: bool,

    /// Stripe API secret key
    pub secret_key: Option<String>,

    /// Stripe webhook secret
    pub webhook_secret: Option<String>,

    /// Stripe publishable key (for frontend)
    pub publishable_key: Option<String>,
}

/// WeChat Pay configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WeChatPayConfig {
    /// Enable WeChat Pay gateway
    #[serde(default)]
    pub enabled: bool,

    /// Merchant ID (mchid)
    pub mch_id: Option<String>,

    /// App ID
    pub app_id: Option<String>,

    /// API v3 Key
    pub api_key: Option<String>,

    /// API Client Serial Number
    pub serial_no: Option<String>,

    /// Private key for signing (PEM format)
    pub private_key: Option<String>,

    /// Use sandbox environment
    #[serde(default = "default_true")]
    pub sandbox: bool,
}

/// AliPay configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AliPayConfig {
    /// Enable AliPay gateway
    #[serde(default)]
    pub enabled: bool,

    /// App ID
    pub app_id: Option<String>,

    /// Merchant Private Key (RSA2)
    pub private_key: Option<String>,

    /// AliPay Public Key (for verification)
    pub alipay_public_key: Option<String>,

    /// Use sandbox environment
    #[serde(default = "default_true")]
    pub sandbox: bool,
}

/// Airwallex configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AirwallexConfig {
    /// Enable Airwallex gateway
    #[serde(default)]
    pub enabled: bool,

    /// Client ID
    pub client_id: Option<String>,

    /// API Key
    pub api_key: Option<String>,

    /// Webhook secret
    pub webhook_secret: Option<String>,

    /// Use demo environment
    #[serde(default)]
    pub demo: bool,
}

/// Shipping configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ShippingConfig {
    /// Default shipping provider
    #[serde(default = "default_shipping_provider")]
    pub default_provider: String,

    /// Enable test mode for shipping (use sandbox APIs)
    #[serde(default)]
    pub test_mode: bool,

    /// Default shipping origin address
    #[serde(default)]
    pub origin: Option<ShippingOriginConfig>,

    /// DHL Express configuration
    #[serde(default)]
    pub dhl: DhlConfig,

    /// FedEx configuration
    #[serde(default)]
    pub fedex: FedExConfig,

    /// Weight-based (zone table) provider configuration
    #[serde(default)]
    pub weight_based: WeightBasedConfig,

    /// UPS configuration
    #[serde(default)]
    pub ups: UpsConfig,

    /// USPS configuration
    #[serde(default)]
    pub usps: UspsConfig,
}

fn default_shipping_provider() -> String {
    "manual".to_string()
}

/// Accounting configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AccountingConfig {
    /// Xero integration
    #[serde(default)]
    pub xero: XeroConfig,

    /// Short store code used in invoice/order references and provider
    /// metadata, e.g. "88" produces invoice numbers like "88-1024".
    /// One rcommerce deployment (database) serves one store.
    #[serde(default)]
    pub store_code: Option<String>,

    /// Store name as it should appear in accounting exports.
    #[serde(default)]
    pub store_name: Option<String>,

    /// Public site URL embedded in payment-provider metadata (spec 2.1).
    #[serde(default)]
    pub site_url: Option<String>,
}

/// Xero integration configuration (custom connection / client credentials)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct XeroConfig {
    /// Enable Xero invoice creation on paid orders
    #[serde(default)]
    pub enabled: bool,

    /// Xero app client ID (from Xero developer portal custom connection)
    pub client_id: Option<String>,

    /// Xero app client secret
    pub client_secret: Option<String>,

    /// Xero tenant (organisation) ID
    pub tenant_id: Option<String>,

    /// Revenue account code for product sales (default "200")
    #[serde(default = "default_xero_sales_account")]
    pub sales_account_code: String,

    /// Account code for shipping income (default "200")
    #[serde(default = "default_xero_sales_account")]
    pub shipping_account_code: String,

    /// Bank account code used to record payments (reconciliation)
    pub bank_account_code: Option<String>,

    /// Invoice status: "AUTHORISED" (awaiting payment) or "DRAFT"
    #[serde(default = "default_xero_invoice_status")]
    pub invoice_status: String,
}

fn default_xero_sales_account() -> String {
    "200".to_string()
}

fn default_xero_invoice_status() -> String {
    "AUTHORISED".to_string()
}

/// Shipping origin address configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShippingOriginConfig {
    pub name: String,
    pub address1: String,
    pub address2: Option<String>,
    pub city: String,
    #[serde(alias = "province")]
    pub state: String,
    pub country: String,
    pub zip: String,
    pub phone: Option<String>,
}

impl Default for ShippingOriginConfig {
    fn default() -> Self {
        Self {
            name: "Your Store".to_string(),
            address1: "123 Commerce St".to_string(),
            address2: None,
            city: "San Francisco".to_string(),
            state: "CA".to_string(),
            country: "US".to_string(),
            zip: "94102".to_string(),
            phone: None,
        }
    }
}

/// DHL Express configuration
/// Weight-based shipping provider configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WeightBasedConfig {
    /// Carrier name shown on shipping rates and order records. Falls back to
    /// the store's branding name when unset.
    pub carrier_name: Option<String>,

    /// Custom shipping zones for the weight-based provider. When non-empty,
    /// this REPLACES the built-in default zones entirely; when empty (the
    /// default), the provider uses its hardcoded zone table.
    #[serde(default)]
    pub zones: Vec<crate::shipping::carriers::ShippingZone>,
}

/// DHL Express configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DhlConfig {
    /// Enable DHL Express
    #[serde(default)]
    pub enabled: bool,

    /// DHL API Key
    pub api_key: Option<String>,

    /// DHL API Secret
    pub api_secret: Option<String>,

    /// DHL Account Number
    pub account_number: Option<String>,

    /// Use sandbox environment
    #[serde(default)]
    pub sandbox: bool,
}

/// FedEx configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FedExConfig {
    /// Enable FedEx
    #[serde(default)]
    pub enabled: bool,

    /// FedEx API Key (Client ID)
    pub api_key: Option<String>,

    /// FedEx API Secret (Client Secret)
    pub api_secret: Option<String>,

    /// FedEx Account Number
    pub account_number: Option<String>,

    /// Use sandbox environment
    #[serde(default)]
    pub sandbox: bool,
}

/// UPS configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UpsConfig {
    /// Enable UPS
    #[serde(default)]
    pub enabled: bool,

    /// UPS API Key (Client ID)
    pub api_key: Option<String>,

    /// UPS Username
    pub username: Option<String>,

    /// UPS Password
    pub password: Option<String>,

    /// UPS Account Number
    pub account_number: Option<String>,

    /// Use sandbox environment (Customer Integration Environment)
    #[serde(default)]
    pub sandbox: bool,
}

/// USPS configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UspsConfig {
    /// Enable USPS
    #[serde(default)]
    pub enabled: bool,

    /// USPS API Key (Consumer Key)
    pub api_key: Option<String>,

    /// Use sandbox environment
    #[serde(default)]
    pub sandbox: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jwt_access_lifetime_defaults_to_30_minutes_and_hours_override_wins() {
        let jwt = JwtConfig::default();
        assert_eq!(jwt.access_lifetime_minutes(), 30);

        // Legacy configs that set whole hours keep their configured lifetime.
        let toml_str = r#"
secret = "x"
expiry_hours = 24
"#;
        let jwt: JwtConfig = toml::from_str(toml_str).expect("jwt config parses");
        assert_eq!(jwt.access_lifetime_minutes(), 24 * 60);

        let toml_str = r#"
secret = "x"
expiry_minutes = 15
"#;
        let jwt: JwtConfig = toml::from_str(toml_str).expect("jwt config parses");
        assert_eq!(jwt.access_lifetime_minutes(), 15);
    }

    #[test]
    fn cors_section_without_methods_or_headers_keeps_the_defaults() {
        let toml_str = r#"
[server.cors]
allowed_origins = ["https://shop.example.com"]
"#;
        let config: Config = toml::from_str(toml_str).expect("config parses");
        let cors = &config.server.cors;
        assert_eq!(cors.allowed_origins, ["https://shop.example.com"]);
        assert_eq!(cors.allowed_methods, default_allowed_methods());
        assert_eq!(cors.allowed_headers, default_allowed_headers());
        assert!(cors.enabled);
    }

    #[test]
    fn admin_session_limits_default_and_validate() {
        let config: Config = toml::from_str("[server]\nport = 8080\n").expect("config parses");
        assert_eq!(config.admin, AdminConfig::default());
        assert_eq!(config.admin.session_idle_minutes, 15);
        assert_eq!(config.admin.session_absolute_hours, 4);
        assert_eq!(config.admin.session_idle_minutes_second_factor, 30);
        assert_eq!(config.admin.session_absolute_hours_second_factor, 8);
        assert!(config.admin.validate().is_ok());

        let config: Config =
            toml::from_str("[admin]\nsession_idle_minutes = 5\n").expect("config parses");
        assert_eq!(config.admin.session_idle_minutes, 5);
        assert_eq!(config.admin.session_absolute_hours, 4);

        let zero = AdminConfig {
            session_idle_minutes: 0,
            ..AdminConfig::default()
        };
        assert!(zero.validate().is_err());
        let idle_past_absolute = AdminConfig {
            session_idle_minutes_second_factor: 9 * 60,
            ..AdminConfig::default()
        };
        assert!(idle_past_absolute.validate().is_err());
    }

    #[test]
    fn admin_totp_key_is_optional_validated_and_never_printed() {
        // Tests run without RCOMMERCE_ADMIN_TOTP_KEY in the environment.
        if std::env::var(ADMIN_TOTP_KEY_ENV).is_ok() {
            return;
        }
        let config: Config = toml::from_str("[server]\nport = 8080\n").expect("config parses");
        assert_eq!(config.admin.totp_key, None);
        assert!(!config.admin.require_2fa);
        assert!(config.admin.totp_key().unwrap().is_none());

        // require_2fa without a key: refused at startup
        let config: Config = toml::from_str("[admin]\nrequire_2fa = true\n").expect("parses");
        let err = config.admin.validate().unwrap_err();
        assert!(err.contains("totp_key"), "{err}");
        assert!(config.validate().is_err() || config.security.jwt.secret.is_empty());

        // A valid key (32 bytes of 0x2a), never shown by Debug
        let key = "KioqKioqKioqKioqKioqKioqKioqKioqKioqKioqKio=";
        let config: Config = toml::from_str(&format!(
            "[admin]\nrequire_2fa = true\ntotp_key = \"{key}\"\n"
        ))
        .expect("parses");
        assert!(config.admin.validate().is_ok());
        assert!(config.admin.totp_key().unwrap().is_some());
        let printed = format!("{:?} {:#?}", config.admin, config);
        assert!(!printed.contains(key), "key leaked into Debug");
        assert!(printed.contains("[redacted]"));

        // Wrong length or not base64: refused, without echoing the value
        for bad in ["c2hvcnQ=", "not base64 at all!"] {
            let admin = AdminConfig {
                totp_key: Some(bad.to_string()),
                ..AdminConfig::default()
            };
            let err = admin.validate().unwrap_err();
            assert!(!err.contains(bad), "{err}");
        }
    }

    #[test]
    fn admin_origin_is_unset_by_default_and_must_be_an_exact_origin() {
        let config: Config = toml::from_str("[server]\nport = 8080\n").expect("config parses");
        assert_eq!(config.admin.origin, None);
        assert_eq!(config.admin.normalized_origin(), None);

        let config: Config =
            toml::from_str("[admin]\norigin = \"https://admin.example.com\"\n").expect("parses");
        assert!(config.admin.validate().is_ok());
        assert_eq!(
            config.admin.normalized_origin().as_deref(),
            Some("https://admin.example.com")
        );

        // Normalised the way browsers serialise Origin
        for (input, expected) in [
            ("https://admin.example.com", "https://admin.example.com"),
            ("HTTPS://Admin.Example.COM", "https://admin.example.com"),
            ("https://admin.example.com:443", "https://admin.example.com"),
            ("http://admin.example.com:80", "http://admin.example.com"),
            (
                "https://admin.example.com:8443",
                "https://admin.example.com:8443",
            ),
            ("http://localhost:5173", "http://localhost:5173"),
            ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
            ("https://admin.example.com/", "https://admin.example.com"),
        ] {
            assert_eq!(normalize_origin(input).as_deref(), Ok(expected), "{input}");
            let admin = AdminConfig {
                origin: Some(input.to_string()),
                ..AdminConfig::default()
            };
            assert!(admin.validate().is_ok(), "{input}");
        }

        for bad in [
            "",
            "null",
            "admin.example.com",
            "//admin.example.com",
            "ftp://admin.example.com",
            "file:///etc/passwd",
            "https://admin.example.com/admin",
            "https://admin.example.com/admin/",
            "https://admin.example.com?x=1",
            "https://admin.example.com/?",
            "https://admin.example.com#top",
            "https://user:pw@admin.example.com",
            "https://",
        ] {
            assert!(normalize_origin(bad).is_err(), "{bad:?}");
            let admin = AdminConfig {
                origin: Some(bad.to_string()),
                ..AdminConfig::default()
            };
            let err = admin.validate().unwrap_err();
            assert!(err.starts_with("admin.origin"), "{bad:?}: {err}");
            assert_eq!(admin.normalized_origin(), None);
        }
    }

    #[test]
    fn disposable_email_is_on_by_default_and_reads_its_lists() {
        let config: Config = toml::from_str("[server]\nport = 8080\n").expect("config parses");
        assert!(config.disposable_email.enabled);
        assert!(config.disposable_email.blocked_domains.is_empty());
        assert!(config.disposable_email.allowed_domains.is_empty());
        assert_eq!(config.disposable_email, DisposableEmailConfig::default());

        let toml_str = r#"
[disposable_email]
enabled = false
blocked_domains = ["spam.example"]
allowed_domains = ["partner.example"]
"#;
        let config: Config = toml::from_str(toml_str).expect("config parses");
        assert!(!config.disposable_email.enabled);
        assert_eq!(config.disposable_email.blocked_domains, ["spam.example"]);
        assert_eq!(config.disposable_email.allowed_domains, ["partner.example"]);

        // Only the lists set: the switch keeps its default (on).
        let config: Config =
            toml::from_str("[disposable_email]\nallowed_domains = [\"a.example\"]\n")
                .expect("config parses");
        assert!(config.disposable_email.enabled);
    }

    #[test]
    fn test_branding_defaults_when_section_absent() {
        // Code defaults are deliberately neutral; stores set their identity
        // via [branding] (see the production configs).
        let toml_str = r#"
[server]
port = 8080
"#;
        let config: Config = toml::from_str(toml_str).expect("config parses");
        assert_eq!(config.branding.name, "Store");
        assert_eq!(config.branding.support_email, "support@example.com");
        assert_eq!(config.branding.site_url, "http://localhost:3000");
        assert_eq!(config.branding.logo_url, "");
        assert_eq!(config.branding.accent_color, "#ff4d00");
    }

    #[test]
    fn test_branding_custom_values() {
        let toml_str = r##"
[branding]
name = "Custom Brand"
support_email = "help@example.org"
site_url = "https://example.org"
logo_url = "https://example.org/images/logo.png"
accent_color = "#0b6e4f"
"##;
        let config: Config = toml::from_str(toml_str).expect("config parses");
        assert_eq!(config.branding.name, "Custom Brand");
        assert_eq!(config.branding.support_email, "help@example.org");
        assert_eq!(config.branding.site_url, "https://example.org");
        assert_eq!(
            config.branding.logo_url,
            "https://example.org/images/logo.png"
        );
        assert_eq!(config.branding.accent_color, "#0b6e4f");
    }

    #[test]
    fn test_weight_based_carrier_name_config() {
        let config: Config = toml::from_str(
            "[server]
port = 8080
",
        )
        .unwrap();
        assert_eq!(config.shipping.weight_based.carrier_name, None);

        let config: Config = toml::from_str(
            r##"[shipping.weight_based]
carrier_name = "Example Carrier"
"##,
        )
        .unwrap();
        assert_eq!(
            config.shipping.weight_based.carrier_name.as_deref(),
            Some("Example Carrier")
        );
    }

    #[test]
    fn test_weight_based_zones_config() {
        // Absent -> no custom zones (provider falls back to built-in zones)
        let config: Config = toml::from_str("[server]\nport = 8080\n").unwrap();
        assert!(config.shipping.weight_based.zones.is_empty());

        let config: Config = toml::from_str(
            r##"[shipping.weight_based]
carrier_name = "Example Carrier"

[[shipping.weight_based.zones]]
name = "Australia"
countries = ["AU"]
rate_per_half_kg = "0.00"
base_rate = "0.00"
delivery_days = 5
free_shipping = true

[[shipping.weight_based.zones]]
name = "New Zealand"
countries = ["NZ"]
rate_per_half_kg = "0.00"
base_rate = "0.00"
delivery_days = 7
free_shipping = true
"##,
        )
        .unwrap();

        let zones = &config.shipping.weight_based.zones;
        assert_eq!(zones.len(), 2);
        assert_eq!(zones[0].name, "Australia");
        assert_eq!(zones[0].countries, vec!["AU".to_string()]);
        assert_eq!(zones[0].rate_per_half_kg, rust_decimal::Decimal::new(0, 0));
        assert_eq!(zones[0].base_rate, rust_decimal::Decimal::new(0, 0));
        assert_eq!(zones[0].delivery_days, 5);
        assert!(zones[0].free_shipping);
        assert_eq!(zones[1].name, "New Zealand");
        assert_eq!(zones[1].countries, vec!["NZ".to_string()]);
        assert_eq!(zones[1].delivery_days, 7);
        assert!(zones[1].free_shipping);
    }

    #[test]
    fn test_orders_auto_cancel_config() {
        // Absent section -> disabled
        let config: Config = toml::from_str("[server]\nport = 8080\n").unwrap();
        assert_eq!(config.orders.auto_cancel_pending_minutes, None);

        // Explicit value
        let config: Config =
            toml::from_str("[orders]\nauto_cancel_pending_minutes = 120\n").unwrap();
        assert_eq!(config.orders.auto_cancel_pending_minutes, Some(120));
    }

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.server.port, 8080);
        assert_eq!(config.database.pool_size, 20);
        // Default JWT secret should be empty (forcing explicit configuration)
        assert!(config.security.jwt.secret.is_empty());
    }

    #[test]
    fn test_config_validation() {
        let mut config = Config::default();
        config.server.port = 0; // 0 is an invalid port for binding
        config.security.jwt.secret =
            "this_is_a_test_secret_that_is_at_least_32_bytes_long".to_string();
        assert!(config.validate().is_err());

        config.server.port = 8080;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_turnstile_validation() {
        let mut config = Config::default();
        config.security.jwt.secret =
            "this_is_a_test_secret_that_is_at_least_32_bytes_long".to_string();

        // Off by default: no secret needed.
        assert!(!config.turnstile.enabled);
        assert!(config.validate().is_ok());

        // Enabled with a blank (or whitespace-only) secret refuses to start,
        // rather than refusing every sign-up/contact at runtime.
        config.turnstile.enabled = true;
        config.turnstile.secret = String::new();
        assert!(config.validate().is_err());
        config.turnstile.secret = "   ".to_string();
        assert!(config.validate().is_err());

        // Enabled with a secret starts.
        config.turnstile.secret = "turnstile-secret".to_string();
        assert!(config.validate().is_ok());

        // Disabled again with no secret is fine.
        config.turnstile.enabled = false;
        config.turnstile.secret = String::new();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_jwt_secret_validation() {
        let mut config = Config::default();

        // Empty secret should fail
        config.security.jwt.secret = String::new();
        assert!(config.validate().is_err());

        // Short secret should fail
        config.security.jwt.secret = "short_secret".to_string();
        assert!(config.validate().is_err());

        // Secret with exactly 31 bytes should fail
        config.security.jwt.secret = "a".repeat(31);
        assert!(config.validate().is_err());

        // Secret with 32 bytes should pass
        config.security.jwt.secret = "a".repeat(32);
        assert!(config.validate().is_ok());

        // Long secret should pass
        config.security.jwt.secret = "this_is_a_very_secure_random_key_for_testing".to_string();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_tls_config_defaults() {
        let tls_config = TlsConfig::default();
        assert!(!tls_config.enabled); // TLS disabled by default
        assert_eq!(tls_config.min_tls_version, TlsVersion::Tls1_3);
        assert_eq!(tls_config.max_tls_version, TlsVersion::Tls1_3);
        assert!(tls_config.ocsp_stapling);
        assert!(tls_config.hsts.is_none()); // No HSTS by default when disabled
        assert_eq!(tls_config.http_port, 80);
        assert_eq!(tls_config.https_port, 443);
    }

    #[test]
    fn test_tls_config_validation() {
        // When TLS is disabled, validation should pass regardless of cert config
        let tls_config = TlsConfig::default();
        assert!(!tls_config.enabled);
        assert!(tls_config.validate().is_ok());

        // When TLS is enabled, need certificate source
        let mut tls_config = TlsConfig {
            enabled: true,
            ..Default::default()
        };

        // Invalid: no cert source
        assert!(tls_config.validate().is_err());

        // Valid: Let's Encrypt
        tls_config.lets_encrypt = Some(LetsEncryptConfig::default());
        assert!(tls_config.validate().is_ok());

        // Valid: manual certificates
        tls_config = TlsConfig {
            enabled: true,
            cert_file: Some(PathBuf::from("/path/to/cert.pem")),
            key_file: Some(PathBuf::from("/path/to/key.pem")),
            ..Default::default()
        };
        assert!(tls_config.validate().is_ok());
    }

    #[test]
    fn test_lets_encrypt_config_validation() {
        let mut le_config = LetsEncryptConfig {
            email: "admin@example.com".to_string(),
            domains: vec!["example.com".to_string()],
            ..Default::default()
        };

        assert!(le_config.validate().is_ok());

        // Invalid: empty email
        le_config.email = String::new();
        assert!(le_config.validate().is_err());

        // Invalid: no domains
        le_config.email = "admin@example.com".to_string();
        le_config.domains = vec![];
        assert!(le_config.validate().is_err());
    }

    #[test]
    fn test_tls_version_ordering() {
        assert!(TlsVersion::Tls1_3 > TlsVersion::Tls1_2);
        assert_eq!(TlsVersion::Tls1_3, TlsVersion::Tls1_3);
    }

    #[test]
    fn test_hsts_header_generation() {
        let hsts = HstsConfig::default();
        let header = hsts.header_value();

        assert!(header.contains("max-age=31536000"));
        assert!(header.contains("includeSubDomains"));
        assert!(!header.contains("preload"));

        let hsts_preload = HstsConfig {
            preload: true,
            ..Default::default()
        };
        let header_preload = hsts_preload.header_value();
        assert!(header_preload.contains("preload"));
    }

    #[test]
    fn test_trusted_proxy_nets_validation() {
        let mut config = RateLimitConfig::default();
        assert!(config.trusted_proxy_nets().unwrap().is_empty());

        config.trusted_proxies = vec![
            "127.0.0.0/8".to_string(),
            "::1/128".to_string(),
            "not-a-cidr".to_string(),
        ];
        let err = config.trusted_proxy_nets().unwrap_err();
        assert!(err.contains("not-a-cidr"));

        config.trusted_proxies = vec!["10.0.0.0/8".to_string()];
        let nets = config.trusted_proxy_nets().unwrap();
        assert_eq!(nets.len(), 1);
        assert!(nets[0].contains(&"10.1.2.3".parse::<std::net::IpAddr>().unwrap()));
    }

    #[test]
    fn test_rate_limiting_new_fields_default_from_toml() {
        let toml_str = r#"
[server]
port = 8080

[rate_limiting]
enabled = true
trusted_proxies = ["127.0.0.0/8"]
"#;
        let config: Config = toml::from_str(toml_str).expect("config parses");
        assert_eq!(config.rate_limiting.trusted_proxies, vec!["127.0.0.0/8"]);
        assert_eq!(config.rate_limiting.max_forwarded_hops, 8);
        assert_eq!(config.rate_limiting.max_tracked_ips, 50_000);
        assert_eq!(config.rate_limiting.login_ip_max_attempts, 30);
        assert_eq!(config.rate_limiting.login_pair_max_failures, 10);
        assert_eq!(config.rate_limiting.login_window_secs, 900);
    }
}

// Tax configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaxConfig {
    /// Tax provider: 'builtin', 'avalara', 'taxjar'
    #[serde(default = "default_tax_provider")]
    pub provider: String,

    /// Enable OSS (One Stop Shop) reporting
    #[serde(default)]
    pub enable_oss: bool,

    /// EU member state for OSS registration (e.g., 'DE', 'FR')
    #[serde(default)]
    pub oss_member_state: Option<String>,

    /// Default tax behavior
    #[serde(default)]
    pub default_tax_included: bool,

    /// Default tax zone code
    #[serde(default)]
    pub default_tax_zone: Option<String>,

    /// Validate VAT IDs using VIES
    #[serde(default = "default_validate_vat")]
    pub validate_vat_ids: bool,

    /// VAT validation cache duration in days
    #[serde(default = "default_vat_cache_days")]
    pub vat_cache_days: i64,

    /// Avalara configuration
    #[serde(default)]
    pub avalara: Option<AvalaraConfig>,

    /// TaxJar configuration
    #[serde(default)]
    pub taxjar: Option<TaxJarConfig>,
}

impl Default for TaxConfig {
    fn default() -> Self {
        Self {
            provider: default_tax_provider(),
            enable_oss: false,
            oss_member_state: None,
            default_tax_included: false,
            default_tax_zone: None,
            validate_vat_ids: default_validate_vat(),
            vat_cache_days: default_vat_cache_days(),
            avalara: None,
            taxjar: None,
        }
    }
}

fn default_tax_provider() -> String {
    "builtin".to_string()
}

fn default_validate_vat() -> bool {
    true
}

fn default_vat_cache_days() -> i64 {
    30
}

/// Avalara AvaTax configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvalaraConfig {
    pub api_key: Option<String>,
    pub account_id: Option<String>,
    #[serde(default = "default_avalara_env")]
    pub environment: String, // 'sandbox' or 'production'
}

fn default_avalara_env() -> String {
    "sandbox".to_string()
}

/// TaxJar configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaxJarConfig {
    pub api_token: Option<String>,
    #[serde(default)]
    pub sandbox: bool,
}
