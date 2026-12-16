//! Request side of the browser admin sessions
//! (`rcommerce_core::services::admin_session`).
//!
//! The admin app authenticates with the `__Host-rc_admin` cookie instead of an
//! `Authorization` header. [`authenticate`] turns that cookie into the signed-in
//! admin, failing closed at every step:
//!
//! 1. Requests that can change something (anything but GET/HEAD) must carry
//!    `X-Requested-With: rcommerce-admin`, else 403. A cross-site form or
//!    `fetch` cannot add that header without a CORS preflight, and together
//!    with `SameSite=Strict` this is the CSRF defence.
//! 2. The cookie's token must name a live session (hash lookup; not revoked,
//!    idle and absolute expiry not reached). The same statement records the
//!    request as activity: idle expiry moves forward, never past absolute.
//! 3. The account must still exist and its role must still grant `admin`,
//!    re-read from the database on every request. A session whose account no
//!    longer qualifies is revoked.
//!
//! Any failure in 2 or 3 answers 401 and clears the cookie.
//!
//! `auth_middleware` and `admin_middleware` call this only when the request
//! has NO `Authorization` header, so bearer-token and API-key callers behave
//! exactly as before. On success they see the same [`JwtAuth`] a bearer token
//! would give (permissions from the account's current role), so every handler
//! that checks `auth.is_admin()` accepts the cookie unchanged.

use axum::extract::FromRequestParts;
use axum::http::{header, request::Parts, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use serde_json::json;

use rcommerce_core::models::{Customer, CustomerRole};
use rcommerce_core::services::admin_session::{self, AdminSession, RevokeReason, COOKIE_NAME};

use crate::middleware::JwtAuth;
use crate::state::AppState;

/// Header the admin app sends on every non-GET request
pub const CSRF_HEADER: &str = "x-requested-with";
/// Its required value
pub const CSRF_HEADER_VALUE: &str = "rcommerce-admin";

/// Whether a role grants the `admin` permission (the same test as
/// `JwtAuth::is_admin` on a token minted for that role).
pub fn grants_admin(role: &CustomerRole) -> bool {
    role.permissions().iter().any(|p| p == "admin")
}

/// The signed-in admin behind a valid session cookie. Also inserted into the
/// request extensions, so later extractors (and [`crate::admin_audit::AuditContext`])
/// can see that the request came from a browser session.
#[derive(Debug, Clone)]
pub struct AdminSessionAuth {
    pub session: AdminSession,
    pub customer: Customer,
}

impl AdminSessionAuth {
    /// The same auth context a bearer token for this account would carry
    pub fn jwt_auth(&self) -> JwtAuth {
        JwtAuth {
            customer_id: self.customer.id,
            email: self.customer.email.clone(),
            permissions: self.customer.role.permissions(),
        }
    }
}

/// `Set-Cookie` value for a new session. `__Host-` requires Secure, `Path=/`
/// and no Domain; Max-Age ends the cookie with the session's absolute expiry
/// (never later).
pub fn session_cookie(token: &str, session: &AdminSession) -> HeaderValue {
    let max_age = (session.absolute_expires_at - Utc::now())
        .num_seconds()
        .max(0);
    let value = format!(
        "{COOKIE_NAME}={token}; Path=/; Max-Age={max_age}; HttpOnly; Secure; SameSite=Strict"
    );
    // The token is base64url and the rest is ASCII: always a valid header.
    HeaderValue::from_str(&value).expect("session cookie is a valid header value")
}

/// `Set-Cookie` value that removes the session cookie from the browser
pub fn clear_cookie() -> HeaderValue {
    HeaderValue::from_static(
        "__Host-rc_admin=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Strict",
    )
}

/// The session token from the request's `Cookie` header(s), if any
pub fn cookie_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == COOKIE_NAME)
        .map(|(_, value)| value.trim().to_string())
}

/// Whether the request carries the session cookie at all
pub fn has_session_cookie(headers: &HeaderMap) -> bool {
    cookie_token(headers).is_some()
}

/// Whether `method` needs the CSRF header
fn needs_csrf_header(method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD)
}

/// Whether the admin app's CSRF header is present with its exact value
pub fn has_csrf_header(headers: &HeaderMap) -> bool {
    headers
        .get(CSRF_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == CSRF_HEADER_VALUE)
}

/// 401 that also removes the cookie: the session is gone (or never was)
pub fn session_ended() -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": {
                "code": "admin_session_required",
                "message": "Not signed in, or the session has ended",
            }
        })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, clear_cookie());
    response
}

/// 403 for a state-changing request without the CSRF header
pub fn csrf_refused() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": {
                "code": "csrf_header_required",
                "message": "Missing X-Requested-With: rcommerce-admin header",
            }
        })),
    )
        .into_response()
}

/// Turn the session cookie of a request into the signed-in admin (see the
/// module docs for the checks). Counts the request as session activity.
pub async fn authenticate(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
) -> Result<AdminSessionAuth, Response> {
    if needs_csrf_header(method) && !has_csrf_header(headers) {
        return Err(csrf_refused());
    }
    let Some(token) = cookie_token(headers) else {
        return Err(session_ended());
    };
    let pool = state.db.pool();
    let session = match admin_session::touch(pool, &token, &state.admin_session_policy).await {
        Ok(Some(session)) => session,
        Ok(None) => return Err(session_ended()),
        Err(e) => {
            tracing::error!("Admin session lookup failed: {}", e);
            return Err(e.into_response());
        }
    };

    let customer = match state.customer_service.find_by_id(session.customer_id).await {
        Ok(customer) => customer,
        Err(e) => {
            tracing::error!("Admin session account lookup failed: {}", e);
            return Err(e.into_response());
        }
    };
    // Fail closed: the role is re-read on every request, and a password
    // changed after sign-in ends the session even if its revocation was
    // somehow missed.
    let still_valid = customer.as_ref().is_some_and(|c| {
        grants_admin(&c.role)
            && c.password_changed_at
                .is_none_or(|changed| changed <= session.created_at)
    });
    let Some(customer) = customer.filter(|_| still_valid) else {
        if let Err(e) = admin_session::revoke(pool, session.id, RevokeReason::NotAdmin).await {
            tracing::error!("Failed to revoke admin session {}: {}", session.id, e);
        }
        return Err(session_ended());
    };
    Ok(AdminSessionAuth { session, customer })
}

impl FromRequestParts<AppState> for AdminSessionAuth {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        // Already authenticated by auth_middleware / admin_middleware: do not
        // look the session up (and count the request) twice.
        if let Some(auth) = parts.extensions.get::<AdminSessionAuth>() {
            return Ok(auth.clone());
        }
        let auth = authenticate(state, &parts.method, &parts.headers).await?;
        parts.extensions.insert(auth.clone());
        Ok(auth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use uuid::Uuid;

    fn session(lifetime: Duration) -> AdminSession {
        let now = Utc::now();
        AdminSession {
            id: Uuid::new_v4(),
            customer_id: Uuid::new_v4(),
            created_at: now,
            last_seen_at: now,
            idle_expires_at: now + Duration::minutes(15),
            absolute_expires_at: now + lifetime,
            second_factor_verified: false,
        }
    }

    fn attributes(cookie: &str) -> Vec<String> {
        cookie
            .split(';')
            .map(|part| part.trim().to_ascii_lowercase())
            .collect()
    }

    #[test]
    fn session_cookie_has_every_required_attribute() {
        let token = admin_session::generate_token();
        let cookie = session_cookie(&token, &session(Duration::hours(4)));
        let cookie = cookie.to_str().unwrap();
        assert!(cookie.starts_with(&format!("__Host-rc_admin={token};")));
        let attrs = attributes(cookie);
        for required in ["path=/", "httponly", "secure", "samesite=strict"] {
            assert!(attrs.iter().any(|a| a == required), "{required}: {cookie}");
        }
        assert!(
            !attrs.iter().any(|a| a.starts_with("domain")),
            "__Host- cookies must not carry a Domain: {cookie}"
        );
        assert!(!attrs.iter().any(|a| a.starts_with("expires")));
        let max_age: i64 = attrs
            .iter()
            .find_map(|a| a.strip_prefix("max-age="))
            .unwrap()
            .parse()
            .unwrap();
        // Never beyond the absolute expiry (4 h)
        assert!((4 * 3600 - 5..=4 * 3600).contains(&max_age), "{max_age}");
    }

    #[test]
    fn cookie_of_an_ended_session_has_no_lifetime_left() {
        let cookie = session_cookie("t", &session(Duration::hours(-1)));
        assert!(attributes(cookie.to_str().unwrap()).contains(&"max-age=0".to_string()));
    }

    #[test]
    fn clearing_cookie_expires_the_same_cookie() {
        let cookie = clear_cookie();
        let attrs = attributes(cookie.to_str().unwrap());
        assert_eq!(attrs[0], "__host-rc_admin=");
        for required in [
            "path=/",
            "max-age=0",
            "httponly",
            "secure",
            "samesite=strict",
        ] {
            assert!(attrs.iter().any(|a| a == required), "{required}");
        }
    }

    #[test]
    fn token_is_read_from_among_other_cookies() {
        let mut headers = HeaderMap::new();
        assert_eq!(cookie_token(&headers), None);
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; __Host-rc_admin=abc_-123; cart=9"),
        );
        assert_eq!(cookie_token(&headers).as_deref(), Some("abc_-123"));

        // Similar names do not count
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("rc_admin=x; __Host-rc_admin_old=y"),
        );
        assert_eq!(cookie_token(&headers), None);

        // Several Cookie headers (HTTP/2) are all searched
        let mut headers = HeaderMap::new();
        headers.append(header::COOKIE, HeaderValue::from_static("a=1"));
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("__Host-rc_admin=z"),
        );
        assert_eq!(cookie_token(&headers).as_deref(), Some("z"));
    }

    #[test]
    fn csrf_header_is_required_for_everything_but_reads() {
        assert!(!needs_csrf_header(&Method::GET));
        assert!(!needs_csrf_header(&Method::HEAD));
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            assert!(needs_csrf_header(&method));
        }
        let mut headers = HeaderMap::new();
        assert!(!has_csrf_header(&headers));
        headers.insert(CSRF_HEADER, HeaderValue::from_static("XMLHttpRequest"));
        assert!(!has_csrf_header(&headers));
        headers.insert(CSRF_HEADER, HeaderValue::from_static("rcommerce-admin"));
        assert!(has_csrf_header(&headers));
    }

    #[test]
    fn only_the_admin_role_grants_admin() {
        assert!(grants_admin(&CustomerRole::Admin));
        assert!(!grants_admin(&CustomerRole::Manager));
        assert!(!grants_admin(&CustomerRole::Customer));
    }
}
