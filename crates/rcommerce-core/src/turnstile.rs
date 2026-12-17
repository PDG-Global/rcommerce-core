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

//! Cloudflare Turnstile bot check for the public sign-up and contact forms.
//!
//! Off by default (`[turnstile] enabled = false`). When enabled, the route
//! calls [`TurnstileService::verify`] BEFORE any DB write or e-mail: a missing
//! secret, a missing or empty token, a Cloudflare refusal, or any siteverify
//! error/timeout (5 s) refuses the request — nothing is stored or sent.
//!
//! Generic by design (this is a public crate): no store names or hosts are
//! built in. One widget can cover several storefront domains; the operator
//! lists them in `allowed_hostnames`, and a token minted for any other host is
//! refused. The secret lives only in server config; it is never committed and
//! never reaches a log line (the form body is not logged, `Debug` is redacted,
//! and reqwest error strings carry only the public siteverify URL).

use std::time::Duration;

use crate::config::TurnstileConfig;

/// The one public answer a refused bot check gets. Deliberately says nothing
/// about the secret, the token, or Cloudflare's error codes.
pub const BOT_CHECK_REQUIRED: &str = "Please complete the bot check and try again";

/// Cloudflare's Turnstile siteverify endpoint (the only URL this service
/// talks to in production).
const SITEVERIFY_URL: &str = "https://challenges.cloudflare.com/turnstile/v0/siteverify";

/// The whole siteverify exchange (connect + response body) gets 5 seconds;
/// anything slower fails closed.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a verification failed. Every variant is fail-closed at the route.
#[derive(Debug)]
pub enum TurnstileError {
    /// Enabled but no secret configured — the check cannot run, so it refuses.
    NotConfigured,
    /// Cloudflare answered `success: false`, or the hostname pin failed;
    /// carries the `error-codes` (safe to log — they never contain the secret
    /// or the token).
    Rejected(Vec<String>),
    /// Transport, HTTP-status or JSON-parse failure. The string is the
    /// reqwest/parse error text, which carries only the public URL.
    Verify(String),
}

/// Server-side Turnstile verifier. Cheap to clone (shared `reqwest` client).
#[derive(Clone)]
pub struct TurnstileService {
    enabled: bool,
    secret: String,
    /// Normalized (trimmed, lowercased) hostnames a token may be minted for.
    /// Empty skips the hostname pin.
    allowed_hostnames: Vec<String>,
    siteverify_url: String,
    client: reqwest::Client,
}

impl TurnstileService {
    /// Build from `[turnstile]` config against Cloudflare's real endpoint.
    pub fn from_config(config: &TurnstileConfig) -> Self {
        Self::with_siteverify_url(config, SITEVERIFY_URL.to_string())
    }

    /// Build against a specific siteverify endpoint. The production path uses
    /// [`Self::from_config`]; this override exists so tests can point the same
    /// service at an in-process fake siteverify instead of Cloudflare.
    pub fn with_siteverify_url(config: &TurnstileConfig, siteverify_url: String) -> Self {
        let client = reqwest::Client::builder()
            .timeout(VERIFY_TIMEOUT)
            // Never follow a redirect: a 3xx must not re-post the secret to
            // another location.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("Failed to create HTTP client");
        let allowed_hostnames = config
            .allowed_hostnames
            .iter()
            .map(|h| h.trim().to_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        Self {
            enabled: config.enabled,
            secret: config.secret.clone(),
            allowed_hostnames,
            siteverify_url,
            client,
        }
    }

    /// Whether the bot check is switched on. When false, [`Self::verify`] is a
    /// no-op and the forms behave exactly as they did before this option.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Verify a Turnstile token with Cloudflare siteverify, passing the secret
    /// and (when known) the client IP. `Ok(())` when the check is disabled, or
    /// on an explicit `success: true` whose hostname is allowed; every other
    /// outcome is an error and the route refuses the request.
    pub async fn verify(
        &self,
        token: Option<&str>,
        remote_ip: Option<&str>,
    ) -> Result<(), TurnstileError> {
        if !self.enabled {
            return Ok(());
        }
        if self.secret.trim().is_empty() {
            return Err(TurnstileError::NotConfigured);
        }
        let token = token.unwrap_or("");
        if token.trim().is_empty() {
            return Err(TurnstileError::Rejected(vec![
                "missing-input-response".to_string()
            ]));
        }

        let mut form: Vec<(&str, &str)> =
            vec![("secret", self.secret.as_str()), ("response", token)];
        if let Some(ip) = remote_ip {
            form.push(("remoteip", ip));
        }

        let resp = self
            .client
            .post(&self.siteverify_url)
            .form(&form)
            .send()
            .await
            .map_err(|e| TurnstileError::Verify(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(TurnstileError::Verify(format!(
                "siteverify HTTP {}",
                resp.status()
            )));
        }

        let body: SiteverifyResponse = resp
            .json()
            .await
            .map_err(|e| TurnstileError::Verify(e.to_string()))?;

        if body.success {
            // Hostname pin: when an allowlist is configured, a success for a
            // hostname not on it is refused — a token minted for another site
            // using the same key cannot pass. Hostnames are case-insensitive;
            // an empty allowlist skips the pin.
            if !self.allowed_hostnames.is_empty()
                && !self
                    .allowed_hostnames
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case(body.hostname.trim()))
            {
                return Err(TurnstileError::Rejected(vec![
                    "hostname-mismatch".to_string()
                ]));
            }
            Ok(())
        } else {
            Err(TurnstileError::Rejected(body.error_codes))
        }
    }
}

impl std::fmt::Debug for TurnstileService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnstileService")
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
            .field("siteverify_url", &self.siteverify_url)
            .finish()
    }
}

#[derive(serde::Deserialize)]
struct SiteverifyResponse {
    success: bool,
    #[serde(default, rename = "error-codes")]
    error_codes: Vec<String>,
    #[serde(default)]
    hostname: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Router};
    use std::sync::{Arc, Mutex};

    /// Recorded siteverify calls: one entry of form fields per request.
    type Calls = Arc<Mutex<Vec<Vec<(String, String)>>>>;

    /// A fake siteverify that records the form fields it received and answers
    /// with the given JSON body/status.
    async fn fake_siteverify(status: u16, body: &'static str) -> (String, Calls) {
        let calls: Calls = Arc::new(Mutex::new(Vec::new()));
        let sink = calls.clone();
        let app = Router::new().route(
            "/siteverify",
            post(
                move |axum::extract::Form(fields): axum::extract::Form<Vec<(String, String)>>| {
                    let sink = sink.clone();
                    async move {
                        sink.lock().unwrap().push(fields);
                        // Return the raw body with a JSON content-type so the
                        // CLIENT's resp.json() parses it: a valid body succeeds
                        // and a malformed one exercises the parse-error branch.
                        (
                            axum::http::StatusCode::from_u16(status).unwrap(),
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            body,
                        )
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/siteverify"), calls)
    }

    fn config(enabled: bool, secret: &str) -> TurnstileConfig {
        TurnstileConfig {
            enabled,
            secret: secret.to_string(),
            allowed_hostnames: Vec::new(),
        }
    }

    fn config_with_hosts(enabled: bool, secret: &str, hosts: &[&str]) -> TurnstileConfig {
        TurnstileConfig {
            enabled,
            secret: secret.to_string(),
            allowed_hostnames: hosts.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn service(config: &TurnstileConfig, url: String) -> TurnstileService {
        TurnstileService::with_siteverify_url(config, url)
    }

    #[test]
    fn debug_redacts_the_secret() {
        let c = config(true, "super-secret-value");
        let text = format!("{c:?}");
        assert!(text.contains("[redacted]"), "{text}");
        assert!(!text.contains("super-secret-value"), "{text}");
        assert!(format!("{:?}", config(true, "")).contains("\"\""));

        let s = service(&c, SITEVERIFY_URL.to_string());
        let text = format!("{s:?}");
        assert!(text.contains("[redacted]"), "{text}");
        assert!(!text.contains("super-secret-value"), "{text}");
    }

    #[tokio::test]
    async fn disabled_is_a_noop_even_without_a_token_or_secret() {
        // Off by default: no token, no secret, no network — the forms behave
        // exactly as before the option existed.
        let s = service(&config(false, ""), SITEVERIFY_URL.to_string());
        assert!(!s.is_enabled());
        assert!(s.verify(None, None).await.is_ok());
        assert!(s.verify(Some(""), None).await.is_ok());
    }

    #[tokio::test]
    async fn enabled_without_a_secret_fails_closed() {
        let s = service(&config(true, "  "), SITEVERIFY_URL.to_string());
        assert!(matches!(
            s.verify(Some("token"), None).await,
            Err(TurnstileError::NotConfigured)
        ));
    }

    #[tokio::test]
    async fn missing_or_empty_token_fails_closed_without_a_call() {
        let (url, calls) = fake_siteverify(200, r#"{"success":true}"#).await;
        let s = service(&config(true, "secret"), url);
        for token in [None, Some(""), Some("   ")] {
            assert!(matches!(
                s.verify(token, None).await,
                Err(TurnstileError::Rejected(codes)) if codes == ["missing-input-response"]
            ));
        }
        assert!(
            calls.lock().unwrap().is_empty(),
            "no siteverify call for an empty token"
        );
    }

    #[tokio::test]
    async fn success_passes_and_sends_secret_response_and_remoteip() {
        let (url, calls) =
            fake_siteverify(200, r#"{"success":true,"hostname":"store.example.com"}"#).await;
        let s = service(&config(true, "the-secret"), url);
        assert!(s.verify(Some("tok"), Some("203.0.113.7")).await.is_ok());
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let fields = &calls[0];
        assert!(fields.contains(&("secret".to_string(), "the-secret".to_string())));
        assert!(fields.contains(&("response".to_string(), "tok".to_string())));
        assert!(fields.contains(&("remoteip".to_string(), "203.0.113.7".to_string())));
    }

    #[tokio::test]
    async fn success_without_remoteip_omits_the_field() {
        let (url, calls) = fake_siteverify(200, r#"{"success":true}"#).await;
        let s = service(&config(true, "secret"), url);
        assert!(s.verify(Some("tok"), None).await.is_ok());
        let calls = calls.lock().unwrap();
        assert!(!calls[0].iter().any(|(k, _)| k == "remoteip"));
    }

    #[tokio::test]
    async fn cloudflare_refusal_fails_closed_with_error_codes() {
        let (url, _) = fake_siteverify(
            200,
            r#"{"success":false,"error-codes":["invalid-input-response"]}"#,
        )
        .await;
        let s = service(&config(true, "secret"), url);
        assert!(matches!(
            s.verify(Some("tok"), None).await,
            Err(TurnstileError::Rejected(codes)) if codes == ["invalid-input-response"]
        ));
    }

    #[tokio::test]
    async fn hostname_on_the_allowlist_passes_case_insensitively() {
        let (url, _) =
            fake_siteverify(200, r#"{"success":true,"hostname":"Store.Example.com"}"#).await;
        let s = service(
            &config_with_hosts(true, "secret", &["store.example.com", "other.example.com"]),
            url,
        );
        assert!(s.verify(Some("tok"), None).await.is_ok());
    }

    #[tokio::test]
    async fn hostname_off_the_allowlist_fails_closed() {
        let (url, _) =
            fake_siteverify(200, r#"{"success":true,"hostname":"evil.example.com"}"#).await;
        let s = service(
            &config_with_hosts(true, "secret", &["store.example.com"]),
            url,
        );
        assert!(matches!(
            s.verify(Some("tok"), None).await,
            Err(TurnstileError::Rejected(codes)) if codes == ["hostname-mismatch"]
        ));
    }

    #[tokio::test]
    async fn empty_allowlist_skips_the_hostname_pin() {
        let (url, _) =
            fake_siteverify(200, r#"{"success":true,"hostname":"anything.example.com"}"#).await;
        let s = service(&config(true, "secret"), url);
        assert!(s.verify(Some("tok"), None).await.is_ok());
    }

    #[tokio::test]
    async fn configured_hostnames_are_trimmed_and_lowercased() {
        // A stray space/newline or odd case from env/config must not refuse
        // every legitimate sign-up.
        let (url, _) =
            fake_siteverify(200, r#"{"success":true,"hostname":"store.example.com"}"#).await;
        let s = service(
            &config_with_hosts(true, "secret", &["  Store.Example.com  "]),
            url,
        );
        assert!(s.verify(Some("tok"), None).await.is_ok());
    }

    #[tokio::test]
    async fn http_error_fails_closed() {
        let (url, _) = fake_siteverify(503, r#"{"success":true}"#).await;
        let s = service(&config(true, "secret"), url);
        assert!(matches!(
            s.verify(Some("tok"), None).await,
            Err(TurnstileError::Verify(_))
        ));
    }

    #[tokio::test]
    async fn malformed_json_fails_closed() {
        // The fake returns the raw body "not json" with a JSON content-type and
        // HTTP 200, so this exercises the client's resp.json() parse-error
        // branch (not a transport error).
        let (url, _) = fake_siteverify(200, r#"not json"#).await;
        let s = service(&config(true, "secret"), url);
        assert!(matches!(
            s.verify(Some("tok"), None).await,
            Err(TurnstileError::Verify(_))
        ));
    }

    #[tokio::test]
    async fn unreachable_endpoint_fails_closed() {
        // A refused connection (nothing listening) is a transport error.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let s = service(&config(true, "secret"), format!("http://{addr}/siteverify"));
        assert!(matches!(
            s.verify(Some("tok"), None).await,
            Err(TurnstileError::Verify(_))
        ));
    }

    #[tokio::test]
    async fn redirect_is_not_followed_and_fails_closed() {
        // A 3xx must never re-post the secret to another location. Use a 307
        // (which preserves the POST body, so a following client WOULD re-post
        // the secret). The client uses Policy::none(), so the redirect is
        // treated as a failure and the target (which answers success) is never
        // hit.
        let elsewhere_calls: Calls = Arc::new(Mutex::new(Vec::new()));
        let sink = elsewhere_calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let location = format!("http://{addr}/elsewhere");
        let app = Router::new()
            .route(
                "/siteverify",
                post(move || {
                    let location = location.clone();
                    async move {
                        (
                            axum::http::StatusCode::TEMPORARY_REDIRECT,
                            [(axum::http::header::LOCATION, location)],
                        )
                    }
                }),
            )
            .route(
                "/elsewhere",
                post(
                    move |axum::extract::Form(fields): axum::extract::Form<
                        Vec<(String, String)>,
                    >| {
                        let sink = sink.clone();
                        async move {
                            sink.lock().unwrap().push(fields);
                            (
                                axum::http::StatusCode::OK,
                                [(axum::http::header::CONTENT_TYPE, "application/json")],
                                r#"{"success":true}"#,
                            )
                        }
                    },
                ),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let s = service(&config(true, "secret"), format!("http://{addr}/siteverify"));
        // Fails closed on the 307 (not a success) ...
        assert!(matches!(
            s.verify(Some("tok"), None).await,
            Err(TurnstileError::Verify(_))
        ));
        // ... and the redirect target was never contacted (secret not re-posted).
        assert!(elsewhere_calls.lock().unwrap().is_empty());
    }
}
