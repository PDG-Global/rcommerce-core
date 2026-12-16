//! Browser admin sign-in: cookie sessions for the admin app.
//!
//! - `POST   /admin/session`           e-mail + password → session cookie
//! - `GET    /admin/session`           the current session, or 401
//! - `POST   /admin/session/keepalive` record activity (moves idle expiry)
//! - `DELETE /admin/session`           sign out: revoke and clear the cookie
//!
//! Sign-in runs the same checks as `POST /auth/login` (login budgets, dummy
//! password verification, verified e-mail; see `auth::check_credentials`) and
//! then refuses accounts whose role does not grant admin. Every refusal — bad
//! input, unknown e-mail, wrong password, unverified e-mail, not an admin —
//! gets the same 401 body, so the endpoint reveals neither which e-mails exist
//! nor which accounts are admins. Throttling answers the generic 429.
//!
//! Second factors are not built yet: every session is opened without one, so
//! sign-in always answers `state: "signed_in"`; `"code_required"` is reserved
//! for the second step once they exist.

use axum::{
    extract::State,
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::admin_audit::{record_best_effort, AuditContext};
use crate::admin_session::{
    check_origin, csrf_refused, grants_admin, has_csrf_header, session_cookie, AdminSessionAuth,
};
use crate::middleware::ClientIp;
use crate::routes::auth::{check_credentials, login_throttled, request_ip, CredentialFailure};
use crate::state::AppState;
use rcommerce_core::models::Customer;
use rcommerce_core::services::admin_audit::{AuditAction, AuditActor};
use rcommerce_core::services::admin_session::{self, AdminSession, RevokeReason, SessionOrigin};

/// Sign-in request
#[derive(Debug, Deserialize)]
pub struct AdminSignInRequest {
    pub email: String,
    pub password: String,
}

/// The signed-in admin
#[derive(Debug, Serialize)]
pub struct AdminIdentity {
    pub id: Uuid,
    pub email: String,
    pub name: String,
}

/// A session as the admin app sees it
#[derive(Debug, Serialize)]
pub struct AdminSessionInfo {
    pub admin: AdminIdentity,
    /// Whether the account has a second factor enrolled (always false until
    /// second factors exist)
    pub has_second_factor: bool,
    /// Whether this session's sign-in passed the second factor
    pub second_factor_verified: bool,
    pub idle_expires_at: chrono::DateTime<chrono::Utc>,
    pub absolute_expires_at: chrono::DateTime<chrono::Utc>,
}

impl AdminSessionInfo {
    fn new(customer: &Customer, session: &AdminSession) -> Self {
        Self {
            admin: AdminIdentity {
                id: customer.id,
                email: customer.email.clone(),
                name: format!("{} {}", customer.first_name, customer.last_name)
                    .trim()
                    .to_string(),
            },
            has_second_factor: false,
            second_factor_verified: session.second_factor_verified,
            idle_expires_at: session.idle_expires_at,
            absolute_expires_at: session.absolute_expires_at,
        }
    }
}

/// Sign-in answer
#[derive(Debug, Serialize)]
pub struct AdminSignInResponse {
    /// `"signed_in"`; `"code_required"` once second factors exist
    pub state: &'static str,
    pub session: AdminSessionInfo,
}

/// The one answer every refused sign-in gets
fn sign_in_refused() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": {
                "code": "invalid_credentials",
                "message": "email, password or code is wrong",
            }
        })),
    )
        .into_response()
}

/// POST /admin/session
///
/// Refused with 403 `admin_sessions_disabled` while `admin.origin` is unset.
/// Like every other cookie request, sign-in must come from the admin origin
/// (403 `origin_not_allowed`; see `crate::admin_session`), and like every
/// other non-GET admin request it requires `X-Requested-With:
/// rcommerce-admin` (403 otherwise), so another site cannot sign a browser
/// into an account of its choosing.
pub async fn sign_in(
    State(state): State<AppState>,
    client_ip: Option<Extension<ClientIp>>,
    audit: AuditContext,
    method: Method,
    headers: HeaderMap,
    Json(payload): Json<AdminSignInRequest>,
) -> Response {
    if let Err(refused) = check_origin(&state, &method, &headers) {
        return refused;
    }
    if !has_csrf_header(&headers) {
        return csrf_refused();
    }
    let ip = request_ip(client_ip);
    let customer =
        match check_credentials(&state, ip, &audit, &payload.email, &payload.password).await {
            Ok(customer) => customer,
            Err(CredentialFailure::Throttled(retry_after)) => return login_throttled(retry_after),
            Err(CredentialFailure::Invalid | CredentialFailure::EmailUnverified) => {
                return sign_in_refused()
            }
            Err(CredentialFailure::Internal(response)) => return response,
        };
    // Not an admin: the same answer as a wrong password. No audit row — the
    // log only covers admin accounts.
    if !grants_admin(&customer.role) {
        return sign_in_refused();
    }

    let pool = state.db.pool();
    // Housekeeping is log-and-continue: it must never fail a sign-in.
    if let Err(e) = admin_session::sweep_ended(pool, admin_session::SWEEP_LIMIT).await {
        tracing::warn!("admin session sweep failed: {e}");
    }

    // Second factors do not exist yet: every session starts without one.
    let second_factor_verified = false;
    let (token, session) = match admin_session::start(
        pool,
        customer.id,
        second_factor_verified,
        &state.admin_session_policy,
        SessionOrigin {
            ip_address: audit.ip.map(|ip| ip.to_string()),
            user_agent: audit.user_agent.as_deref(),
        },
    )
    .await
    {
        Ok(started) => started,
        Err(e) => return e.into_response(),
    };

    let event = audit
        .event(
            AuditActor::Admin {
                customer_id: customer.id,
            },
            AuditAction::AdminSignIn,
        )
        .entity("customer", customer.id)
        .used_second_factor(Some(second_factor_verified));
    record_best_effort(pool, &event).await;

    let mut response = Json(AdminSignInResponse {
        state: "signed_in",
        session: AdminSessionInfo::new(&customer, &session),
    })
    .into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, session_cookie(&token, &session));
    no_store(response)
}

/// GET /admin/session
pub async fn current(auth: AdminSessionAuth) -> Response {
    no_store(Json(AdminSessionInfo::new(&auth.customer, &auth.session)).into_response())
}

/// POST /admin/session/keepalive. Authenticating the request already
/// recorded the activity; this answers the new expiries.
pub async fn keepalive(auth: AdminSessionAuth) -> Response {
    no_store(Json(AdminSessionInfo::new(&auth.customer, &auth.session)).into_response())
}

/// DELETE /admin/session
pub async fn sign_out(
    State(state): State<AppState>,
    auth: AdminSessionAuth,
    audit: AuditContext,
) -> Response {
    let pool = state.db.pool();
    if let Err(e) = admin_session::revoke(pool, auth.session.id, RevokeReason::SignOut).await {
        return e.into_response();
    }
    let event = audit
        .event(
            AuditActor::Admin {
                customer_id: auth.customer.id,
            },
            AuditAction::AdminSignOut,
        )
        .entity("customer", auth.customer.id);
    record_best_effort(pool, &event).await;

    let mut response = StatusCode::NO_CONTENT.into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, crate::admin_session::clear_cookie());
    response
}

/// Session answers describe the signed-in admin: never cache them.
fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

/// The session routes. No auth middleware: sign-in is public and the other
/// routes authenticate the cookie themselves (`AdminSessionAuth`).
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/admin/session",
            post(sign_in).get(current).delete(sign_out),
        )
        .route("/admin/session/keepalive", post(keepalive))
}
