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

//! Request side of the browser admin sessions
//! (`rcommerce_core::services::admin_session`).
//!
//! The admin app authenticates with the `__Host-rc_admin` cookie instead of an
//! `Authorization` header. [`authenticate`] turns that cookie into the signed-in
//! admin, failing closed at every step:
//!
//! 1. Cookie sessions must be enabled: `admin.origin` must be set. Unset, the
//!    cookie is not honoured and sign-in is refused, both with 403
//!    `admin_sessions_disabled`.
//! 2. The request must come from the admin app's origin (`admin.origin`,
//!    never derived from the `Host` header), checked on every request, GET
//!    included, and on sign-in, else 403 `origin_not_allowed`:
//!    - with an `Origin` header, it must equal `admin.origin` (both
//!      normalised; `Origin: null` never matches);
//!    - else with `Sec-Fetch-Site`, it must be `same-origin` or `none`
//!      (`same-site` and `cross-site` are refused);
//!    - else (neither header, i.e. not a current browser) only GET/HEAD pass.
//! 3. Requests that can change something (anything but GET/HEAD) must carry
//!    `X-Requested-With: rcommerce-admin`, else 403. A cross-site form or
//!    `fetch` cannot add that header without a CORS preflight, and together
//!    with `SameSite=Strict` and step 2 this is the CSRF defence.
//! 4. The cookie's token must name a live session (hash lookup; not revoked,
//!    idle and absolute expiry not reached). The same statement records the
//!    request as activity: idle expiry moves forward, never past absolute.
//! 5. The account must still exist and its role must still grant `admin`,
//!    re-read from the database on every request. A session whose account no
//!    longer qualifies is revoked.
//!
//! Any failure in 4 or 5 answers 401 and clears the cookie.
//!
//! 6. The session's state must allow the route ([`SessionAccess`]). Every
//!    route behind `auth_middleware`/`admin_middleware` (and every handler
//!    taking [`AdminSessionAuth`]) needs a fully signed-in session:
//!    - a `code_required` session (password accepted, second factor still
//!      due) is refused with 401 `code_required`; it may only call
//!      `POST /admin/session/code` and `DELETE /admin/session`;
//!    - an `enrol_required` session (`admin.require_2fa` on, no second factor)
//!      is refused with 403 `two_factor_required`; it may only read
//!      `GET /admin/session`, enrol, and sign out. With `require_2fa` on, an
//!      active session that did not pass a second factor (e.g. one opened
//!      before the switch) is treated the same way.
//!
//! Money-moving actions (refunds, cancelling a paid order, confirming an
//! unpaid order) called through a cookie session also need a fresh
//! re-confirmation, consumed by the action ([`require_reconfirm`]).
//! Bearer-token and API-key callers are not affected.
//!
//! These header checks cannot help if hostile script runs on the admin origin
//! itself: never serve the admin API on the storefront's origin.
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

use rcommerce_core::config::normalize_origin;
use rcommerce_core::models::{Customer, CustomerRole};
use rcommerce_core::services::admin_session::{
    self, AdminSession, RevokeReason, SessionState, COOKIE_NAME,
};

use crate::middleware::JwtAuth;
use crate::state::AppState;

/// Header the admin app sends on every non-GET request
pub const CSRF_HEADER: &str = "x-requested-with";
/// Its required value
pub const CSRF_HEADER_VALUE: &str = "rcommerce-admin";
/// Fetch metadata header: how the request's initiator relates to its target
pub const SEC_FETCH_SITE: &str = "sec-fetch-site";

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
    /// What the session may do: its stored state, except that with
    /// `admin.require_2fa` on an active session without a second factor
    /// counts as `enrol_required`
    pub state: SessionState,
}

/// Which session states a route accepts (step 6 of the module docs)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAccess {
    /// Fully signed in only: every admin route
    Full,
    /// Fully signed in, or confined to enrolling: reading the session,
    /// enrolment
    FullOrEnrol,
    /// Waiting for the second factor only: submitting the code
    PendingCode,
    /// Any live session: sign-out
    Any,
}

impl SessionAccess {
    /// Whether a session in `state` may use a route with this access, and
    /// if not, the refusal
    fn check(self, state: SessionState) -> Result<(), Response> {
        match (self, state) {
            (SessionAccess::Any, _)
            | (SessionAccess::Full | SessionAccess::FullOrEnrol, SessionState::Active)
            | (SessionAccess::FullOrEnrol, SessionState::EnrolRequired)
            | (SessionAccess::PendingCode, SessionState::CodeRequired) => Ok(()),
            (_, SessionState::CodeRequired) => Err(code_required()),
            (_, SessionState::EnrolRequired) => Err(two_factor_required()),
            (SessionAccess::PendingCode, SessionState::Active) => Err(no_code_pending()),
        }
    }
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

/// Whether a request may use the admin session cookie given where it came
/// from (step 2 of the module docs). `admin_origin` is the normalised
/// `admin.origin`.
pub fn request_origin_allowed(admin_origin: &str, method: &Method, headers: &HeaderMap) -> bool {
    let origins: Vec<&HeaderValue> = headers.get_all(header::ORIGIN).iter().collect();
    if !origins.is_empty() {
        // Present: every value must be the admin origin. "null" and anything
        // that is not an origin fail to normalise and so never match.
        return origins.iter().all(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| normalize_origin(value).ok())
                .is_some_and(|origin| origin == admin_origin)
        });
    }
    let sites: Vec<&HeaderValue> = headers.get_all(SEC_FETCH_SITE).iter().collect();
    if !sites.is_empty() {
        return sites.iter().all(|value| {
            value.to_str().is_ok_and(|value| {
                let value = value.trim();
                value.eq_ignore_ascii_case("same-origin") || value.eq_ignore_ascii_case("none")
            })
        });
    }
    // Neither header: not a current browser. Reads only.
    matches!(*method, Method::GET | Method::HEAD)
}

/// Steps 1 and 2 of the module docs, shared by every cookie-authenticated
/// request and by sign-in: sessions enabled, and the request from the admin
/// origin.
pub fn check_origin(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let Some(admin_origin) = state.admin_origin.as_deref() else {
        return Err(sessions_disabled());
    };
    if !request_origin_allowed(admin_origin, method, headers) {
        return Err(origin_refused());
    }
    Ok(())
}

/// 403 while `admin.origin` is unset
pub fn sessions_disabled() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": {
                "code": "admin_sessions_disabled",
                "message": "Cookie admin sessions are disabled on this server (admin.origin is not set)",
            }
        })),
    )
        .into_response()
}

/// 403 for a cookie request (or sign-in) from outside the admin origin
pub fn origin_refused() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": {
                "code": "origin_not_allowed",
                "message": "Admin sessions are only accepted from the admin app's origin",
            }
        })),
    )
        .into_response()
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

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message,
            }
        })),
    )
        .into_response()
}

/// 401 for a session still waiting for its second factor. The cookie is kept:
/// the code can still be submitted.
pub fn code_required() -> Response {
    error_response(
        StatusCode::UNAUTHORIZED,
        "code_required",
        "Enter the code from your authenticator app to finish signing in",
    )
}

/// 403 for a session confined to enrolling a second factor
pub fn two_factor_required() -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        "two_factor_required",
        "Set up two-factor sign-in before using the admin",
    )
}

/// 409 for a code submitted on a session that is not waiting for one
pub fn no_code_pending() -> Response {
    error_response(
        StatusCode::CONFLICT,
        "no_code_pending",
        "This session is not waiting for a code",
    )
}

/// 403 for a money-moving action without a fresh re-confirmation
pub fn reconfirm_required() -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        "reconfirm_required",
        "Confirm it's you (POST /api/v1/admin/session/reconfirm) right before this action",
    )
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
/// Only fully signed-in sessions pass ([`SessionAccess::Full`]).
pub async fn authenticate(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
) -> Result<AdminSessionAuth, Response> {
    authenticate_with(state, method, headers, SessionAccess::Full).await
}

/// [`authenticate`] for a route that accepts the session states of `access`
pub async fn authenticate_with(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    access: SessionAccess,
) -> Result<AdminSessionAuth, Response> {
    check_origin(state, method, headers)?;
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
    let effective = effective_state(&session, state.admin_two_factor.require);
    access.check(effective)?;
    Ok(AdminSessionAuth {
        session,
        customer,
        state: effective,
    })
}

/// The state a session acts in: with `require_2fa` on, an active session that
/// did not pass a second factor is confined to enrolling one.
pub fn effective_state(session: &AdminSession, require_2fa: bool) -> SessionState {
    if require_2fa && session.state == SessionState::Active && !session.second_factor_verified {
        SessionState::EnrolRequired
    } else {
        session.state
    }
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
            SessionAccess::Full.check(auth.state)?;
            return Ok(auth.clone());
        }
        let auth = authenticate(state, &parts.method, &parts.headers).await?;
        parts.extensions.insert(auth.clone());
        Ok(auth)
    }
}

/// Extractors for the few routes that accept sessions which are not fully
/// signed in. Each looks the session up itself (these routes have no auth
/// middleware) and also exposes it to later extractors (`AuditContext`).
macro_rules! session_extractor {
    ($(#[$doc:meta])* $name:ident, $access:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone)]
        pub struct $name(pub AdminSessionAuth);

        impl FromRequestParts<AppState> for $name {
            type Rejection = Response;

            async fn from_request_parts(
                parts: &mut Parts,
                state: &AppState,
            ) -> Result<Self, Self::Rejection> {
                let auth =
                    authenticate_with(state, &parts.method, &parts.headers, $access).await?;
                parts.extensions.insert(auth.clone());
                Ok($name(auth))
            }
        }
    };
}

session_extractor!(
    /// A fully signed-in session, or one confined to enrolling
    SessionOrEnrolment,
    SessionAccess::FullOrEnrol
);
session_extractor!(
    /// A session waiting for its second-factor code
    PendingCodeSession,
    SessionAccess::PendingCode
);
session_extractor!(
    /// Any live session (sign-out)
    AnySession,
    SessionAccess::Any
);

/// Error of a money-moving handler: its usual error, or the refusal of
/// [`require_reconfirm`] (403 `reconfirm_required`)
#[derive(Debug)]
pub enum GuardedError {
    Core(rcommerce_core::Error),
    ReconfirmRequired,
}

impl GuardedError {
    /// HTTP status of the answer
    pub fn status_code(&self) -> u16 {
        match self {
            GuardedError::Core(error) => error.status_code(),
            GuardedError::ReconfirmRequired => 403,
        }
    }
}

impl std::fmt::Display for GuardedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GuardedError::Core(error) => error.fmt(f),
            GuardedError::ReconfirmRequired => f.write_str("re-confirmation required"),
        }
    }
}

impl std::error::Error for GuardedError {}

impl From<rcommerce_core::Error> for GuardedError {
    fn from(error: rcommerce_core::Error) -> Self {
        GuardedError::Core(error)
    }
}

impl From<sqlx::Error> for GuardedError {
    fn from(error: sqlx::Error) -> Self {
        GuardedError::Core(error.into())
    }
}

impl IntoResponse for GuardedError {
    fn into_response(self) -> Response {
        match self {
            GuardedError::Core(error) => error.into_response(),
            GuardedError::ReconfirmRequired => reconfirm_required(),
        }
    }
}

/// Gate for a money-moving action. Through a browser admin session (`session`
/// is the request's `AdminSessionAuth` extension) it needs a fresh
/// re-confirmation and uses it up: one atomic UPDATE, so it lets exactly one
/// action through, and only within its 2 minutes; else 403
/// `reconfirm_required`. Bearer-token and API-key callers (no session) pass
/// unchanged.
pub async fn require_reconfirm(
    state: &AppState,
    session: Option<&AdminSessionAuth>,
) -> Result<(), GuardedError> {
    let Some(auth) = session else {
        return Ok(());
    };
    if admin_session::consume_reconfirm(state.db.pool(), auth.session.id).await? {
        Ok(())
    } else {
        Err(GuardedError::ReconfirmRequired)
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
            state: SessionState::Active,
            failed_attempts: 0,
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
    fn origin_rule() {
        const ADMIN: &str = "https://admin.example.com";
        fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
            let mut headers = HeaderMap::new();
            for (name, value) in pairs {
                headers.append(*name, HeaderValue::from_static(value));
            }
            headers
        }
        let allowed = |method: Method, pairs: &[(&'static str, &'static str)]| {
            request_origin_allowed(ADMIN, &method, &headers(pairs))
        };

        // Origin present: must be the admin origin, whatever the method
        for method in [Method::GET, Method::POST] {
            assert!(allowed(method.clone(), &[("origin", ADMIN)]));
            assert!(allowed(
                method.clone(),
                &[("origin", "HTTPS://Admin.Example.com:443")]
            ));
            for other in [
                "https://shop.example.com",
                "http://admin.example.com",
                "https://admin.example.com:8443",
                "https://admin.example.com.evil.example",
                "null",
                "",
            ] {
                assert!(!allowed(method.clone(), &[("origin", other)]), "{other}");
                // Sec-Fetch-Site cannot rescue a wrong Origin
                assert!(!allowed(
                    method.clone(),
                    &[("origin", other), ("sec-fetch-site", "same-origin")]
                ));
            }
            assert!(!allowed(
                method.clone(),
                &[("origin", ADMIN), ("origin", "https://shop.example.com")]
            ));
        }

        // No Origin: Sec-Fetch-Site must be same-origin or none
        for method in [Method::GET, Method::POST] {
            assert!(allowed(
                method.clone(),
                &[("sec-fetch-site", "same-origin")]
            ));
            assert!(allowed(method.clone(), &[("sec-fetch-site", "none")]));
            for other in ["same-site", "cross-site", "bogus"] {
                assert!(
                    !allowed(method.clone(), &[("sec-fetch-site", other)]),
                    "{other}"
                );
            }
        }

        // Neither: reads only
        assert!(allowed(Method::GET, &[]));
        assert!(allowed(Method::HEAD, &[]));
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            assert!(!allowed(method, &[]));
        }
    }

    #[test]
    fn session_states_are_confined_to_their_routes() {
        use SessionAccess::*;
        use SessionState::*;
        let status = |access: SessionAccess, state: SessionState| {
            access.check(state).err().map(|r| r.status().as_u16())
        };
        // Fully signed in: everything but the code step
        assert_eq!(status(Full, Active), None);
        assert_eq!(status(FullOrEnrol, Active), None);
        assert_eq!(status(Any, Active), None);
        assert_eq!(status(PendingCode, Active), Some(409));
        // Waiting for a code: only the code step and sign-out
        assert_eq!(status(PendingCode, CodeRequired), None);
        assert_eq!(status(Any, CodeRequired), None);
        assert_eq!(status(Full, CodeRequired), Some(401));
        assert_eq!(status(FullOrEnrol, CodeRequired), Some(401));
        // Confined to enrolling: reading, enrolling, sign-out
        assert_eq!(status(FullOrEnrol, EnrolRequired), None);
        assert_eq!(status(Any, EnrolRequired), None);
        assert_eq!(status(Full, EnrolRequired), Some(403));
        assert_eq!(status(PendingCode, EnrolRequired), Some(403));
    }

    #[test]
    fn require_2fa_confines_sessions_without_a_second_factor() {
        let mut s = session(Duration::hours(4));
        assert_eq!(effective_state(&s, false), SessionState::Active);
        assert_eq!(effective_state(&s, true), SessionState::EnrolRequired);
        s.second_factor_verified = true;
        assert_eq!(effective_state(&s, true), SessionState::Active);
        s.second_factor_verified = false;
        s.state = SessionState::CodeRequired;
        assert_eq!(effective_state(&s, true), SessionState::CodeRequired);
    }

    #[test]
    fn only_the_admin_role_grants_admin() {
        assert!(grants_admin(&CustomerRole::Admin));
        assert!(!grants_admin(&CustomerRole::Manager));
        assert!(!grants_admin(&CustomerRole::Customer));
    }
}
