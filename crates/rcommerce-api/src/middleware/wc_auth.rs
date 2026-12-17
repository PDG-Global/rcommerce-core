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

//! WooCommerce-compatible Basic Auth middleware.
//!
//! WooCommerce uses HTTP Basic Auth with consumer_key as username and
//! consumer_secret as password. The key format is ck_xxx / cs_xxx.
//!
//! This middleware extracts those credentials, strips the ck_/cs_ prefixes,
//! and validates using the existing rCommerce API key system.

use axum::{
    body::Body,
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::Engine;
use std::sync::Arc;

use rcommerce_core::repository::{ApiKeyRepository, PostgresApiKeyRepository};

use super::api_key_auth::ApiKeyAuth;

/// WooCommerce error response format
#[derive(serde::Serialize)]
struct WcError {
    code: String,
    message: String,
    data: WcErrorData,
}

#[derive(serde::Serialize)]
struct WcErrorData {
    status: u16,
}

fn wc_error_response(status: u16, code: &str, message: &str) -> Response {
    let body = serde_json::to_string(&WcError {
        code: code.to_string(),
        message: message.to_string(),
        data: WcErrorData { status },
    })
    .unwrap_or_default();

    axum::http::Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=UTF-8")
        .body(Body::from(body))
        .unwrap()
}

/// WooCommerce Basic Auth middleware.
///
/// Tries (in order):
/// 1. `Authorization: Basic <base64(ck_xxx:cs_xxx)>`
/// 2. `?consumer_key=ck_xxx&consumer_secret=cs_xxx` query params
///
/// On success, injects `ApiKeyAuth` into request extensions.
pub async fn wc_auth_middleware(
    State(repo): State<Arc<PostgresApiKeyRepository>>,
    mut request: Request<Body>,
    next: Next,
) -> Result<Response, impl IntoResponse> {
    let path = request.uri().path().to_string();

    tracing::info!(
        "{}",
        request_log_line(request.method(), request.uri(), request.headers())
    );

    let credentials = extract_credentials(request.headers(), request.uri());

    let (ck, cs) = match credentials {
        Some(creds) => creds,
        None => {
            tracing::warn!("[WC] No credentials found in request to {}", path);
            return Err(wc_error_response(
                401,
                "woocommerce_rest_cannot_view",
                "Sorry, you cannot view this resource.",
            ));
        }
    };

    tracing::info!("[WC] Extracted consumer_key: {}", redacted_key(&ck));

    // Strip ck_ and cs_ prefixes to get the rCommerce key format
    let prefix = ck.strip_prefix("ck_").unwrap_or(&ck);
    let secret = cs.strip_prefix("cs_").unwrap_or(&cs);
    let full_key = format!("{}.{}", prefix, secret);

    tracing::info!("[WC] Verifying key prefix: {}", redacted_key(prefix));

    let key_record = match repo.verify_key(&full_key).await {
        Ok(Some(record)) => {
            tracing::info!("[WC] Key '{}' authenticated OK", record.name);
            record
        }
        Ok(None) => {
            tracing::warn!(
                "[WC] Key verification failed — key not found or revoked (prefix: {})",
                redacted_key(prefix)
            );
            return Err(wc_error_response(
                401,
                "woocommerce_rest_cannot_view",
                "Consumer key is invalid.",
            ));
        }
        Err(e) => {
            tracing::error!("[WC] Database error during key verification: {}", e);
            return Err(wc_error_response(
                500,
                "internal_server_error",
                "Internal server error.",
            ));
        }
    };

    // Update last used (fire and forget)
    let repo_clone = repo.clone();
    let key_id = key_record.id;
    tokio::spawn(async move {
        let _ = repo_clone.update_last_used(key_id, None).await;
    });

    let auth = ApiKeyAuth {
        key_id: key_record.id,
        customer_id: key_record.customer_id,
        scopes: key_record.scopes,
        name: key_record.name,
    };

    request.extensions_mut().insert(auth);

    let response = next.run(request).await;
    tracing::info!(
        "[WC] Response: {} ({}ms latency)",
        response.status(),
        0 // We don't have timing here, but status is the key info
    );
    Ok(response)
}

/// The request log line: method, path, User-Agent and whether an
/// Authorization header was present. Credentials arrive in the query string
/// (`consumer_key`/`consumer_secret`) and in the Authorization header, so the
/// query string and the header value are deliberately left out.
fn request_log_line(
    method: &axum::http::Method,
    uri: &axum::http::Uri,
    headers: &axum::http::HeaderMap,
) -> String {
    format!(
        "[WC] {} {} | User-Agent: {} | Authorization: {}",
        method,
        uri.path(),
        headers
            .get("user-agent")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("(none)"),
        if headers.contains_key("authorization") {
            "(present)"
        } else {
            "(none)"
        },
    )
}

/// A consumer key reduced to a short prefix for logs; never the whole key and
/// never the secret.
fn redacted_key(key: &str) -> String {
    let prefix: String = key.chars().take(8).collect();
    format!("{prefix}…")
}

/// Credential extraction the middleware uses: a well-formed Authorization
/// header wins over URL query credentials, so a stale query key cannot
/// override a fresh header credential.
fn extract_credentials(
    headers: &axum::http::HeaderMap,
    uri: &axum::http::Uri,
) -> Option<(String, String)> {
    extract_basic_auth(headers).or_else(|| extract_query_credentials(uri))
}

/// Extract ck_xxx:cs_xxx from Basic Auth header
fn extract_basic_auth(headers: &axum::http::HeaderMap) -> Option<(String, String)> {
    let header = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;

    let encoded = header.strip_prefix("Basic ")?.trim();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let credentials = String::from_utf8(decoded).ok()?;

    let (key, secret) = credentials.split_once(':')?;

    // Same rule as the query path: empty credentials are malformed, so they
    // fall through to the URL fallback instead of winning the precedence.
    if key.is_empty() || secret.is_empty() {
        return None;
    }

    Some((key.to_string(), secret.to_string()))
}

/// Extract consumer_key/consumer_secret from query string
fn extract_query_credentials(uri: &axum::http::Uri) -> Option<(String, String)> {
    let query = uri.query()?;
    let params: std::collections::HashMap<String, String> =
        url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();

    let key = params.get("consumer_key")?;
    let secret = params.get("consumer_secret")?;

    if key.is_empty() || secret.is_empty() {
        return None;
    }

    Some((key.to_string(), secret.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue, Method, Uri};

    #[test]
    fn request_log_line_contains_no_credentials() {
        let uri: Uri = "/wp-json/wc/v3/orders?consumer_key=ck_public_part_123\
                        &consumer_secret=cs_the_secret_value&page=2"
            .parse()
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Basic Y2tfcHVibGljX3BhcnRfMTIzOmNzX3RoZV9zZWNyZXRfdmFsdWU="),
        );
        headers.insert("user-agent", HeaderValue::from_static("WooCommerce/8.0"));

        let line = request_log_line(&Method::GET, &uri, &headers);

        assert!(line.contains("GET /wp-json/wc/v3/orders"), "{line}");
        assert!(line.contains("User-Agent: WooCommerce/8.0"), "{line}");
        assert!(line.contains("Authorization: (present)"), "{line}");
        for leaked in [
            "cs_the_secret_value",
            "consumer_secret",
            "ck_public_part_123",
            "consumer_key",
            "Y2tfcHVibGlj",
            "Basic ",
            "page=2",
            "?",
        ] {
            assert!(!line.contains(leaked), "{leaked:?} leaked into {line:?}");
        }

        let anonymous = request_log_line(&Method::GET, &uri, &HeaderMap::new());
        assert!(anonymous.contains("Authorization: (none)"), "{anonymous}");
        assert!(!anonymous.contains("cs_the_secret_value"));
    }

    #[test]
    fn redacted_key_keeps_only_a_short_prefix() {
        assert_eq!(redacted_key("ck_1234567890abcdef"), "ck_12345…");
        assert_eq!(redacted_key("ck_1"), "ck_1…");
        assert!(!redacted_key("ck_1234567890abcdef").contains("90abcdef"));
    }

    #[test]
    fn query_credentials_are_extracted_but_not_logged() {
        let uri: Uri = "/wp-json/wc/v3/orders?consumer_key=ck_a&consumer_secret=cs_b"
            .parse()
            .unwrap();
        assert_eq!(
            extract_query_credentials(&uri),
            Some(("ck_a".to_string(), "cs_b".to_string()))
        );
        assert!(!request_log_line(&Method::GET, &uri, &HeaderMap::new()).contains("cs_b"));
    }

    fn headers_with(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_str(value).unwrap(),
        );
        h
    }

    fn basic(user: &str, pass: &str) -> String {
        use base64::Engine;
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
        )
    }

    #[test]
    fn basic_header_round_trips_ck_cs() {
        let h = headers_with(&basic("ck_live_abc", "cs_live_xyz"));
        assert_eq!(
            extract_basic_auth(&h),
            Some(("ck_live_abc".to_string(), "cs_live_xyz".to_string()))
        );
    }

    #[test]
    fn malformed_headers_are_ignored() {
        assert_eq!(extract_basic_auth(&headers_with("Bearer xyz")), None);
        assert_eq!(
            extract_basic_auth(&headers_with("Basic !!!not-base64!!!")),
            None
        );
        use base64::Engine;
        let no_colon = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("no-colon-here")
        );
        assert_eq!(extract_basic_auth(&headers_with(&no_colon)), None);
        let non_utf8 = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode([0xFF, 0xFE, 0x3A, 0x01])
        );
        assert_eq!(extract_basic_auth(&headers_with(&non_utf8)), None);
        assert_eq!(extract_basic_auth(&HeaderMap::new()), None);
    }

    #[test]
    fn query_credentials_extracted_and_empty_rejected() {
        let uri: Uri = "https://shop.example/wc/v3/orders?consumer_key=ck_q&consumer_secret=cs_q"
            .parse()
            .unwrap();
        assert_eq!(
            extract_query_credentials(&uri),
            Some(("ck_q".to_string(), "cs_q".to_string()))
        );
        let empty: Uri = "https://shop.example/wc/v3/orders?consumer_key=&consumer_secret=cs_q"
            .parse()
            .unwrap();
        assert_eq!(extract_query_credentials(&empty), None);
        let missing: Uri = "https://shop.example/wc/v3/orders".parse().unwrap();
        assert_eq!(extract_query_credentials(&missing), None);
    }

    #[test]
    fn empty_header_credentials_fall_through_to_the_url() {
        // `Basic Og==` is ":" — an empty key and secret. It must NOT win
        // over valid URL credentials; the query rule applies to the header
        // path too.
        let headers = headers_with("Basic Og==");
        let uri: Uri = "https://shop.example/wc/v3/orders?consumer_key=ck_q&consumer_secret=cs_q"
            .parse()
            .unwrap();
        assert_eq!(
            extract_credentials(&headers, &uri),
            Some(("ck_q".to_string(), "cs_q".to_string()))
        );
    }

    #[test]
    fn header_wins_over_a_stale_url_key() {
        // Some clients cannot send Authorization and rely on URL query
        // credentials; when BOTH are present the header is authoritative.
        // Tests the same extract_credentials the middleware calls, so the
        // precedence cannot drift.
        let headers = headers_with(&basic("ck_header", "cs_header"));
        let uri: Uri =
            "https://shop.example/wc/v3/orders?consumer_key=ck_stale&consumer_secret=cs_stale"
                .parse()
                .unwrap();
        assert_eq!(
            extract_credentials(&headers, &uri),
            Some(("ck_header".to_string(), "cs_header".to_string()))
        );
        // With no header, the URL credentials are used (the client that
        // cannot send Basic auth keeps working).
        assert_eq!(
            extract_credentials(&HeaderMap::new(), &uri),
            Some(("ck_stale".to_string(), "cs_stale".to_string()))
        );
    }
}
