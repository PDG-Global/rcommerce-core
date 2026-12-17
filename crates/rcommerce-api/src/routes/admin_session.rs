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

//! Browser admin sign-in: cookie sessions for the admin app, with two-factor
//! sign-in (TOTP) and re-confirmation before money moves.
//!
//! - `POST   /admin/session`             e-mail + password → session cookie
//! - `POST   /admin/session/code`        second step: TOTP or recovery code
//! - `GET    /admin/session`             the current session, or 401
//! - `POST   /admin/session/keepalive`   record activity (moves idle expiry)
//! - `POST   /admin/session/reconfirm`   fresh code/password before money moves
//! - `DELETE /admin/session`             sign out: revoke and clear the cookie
//! - `POST   /admin/2fa/enrol/start`     new authenticator secret
//! - `POST   /admin/2fa/enrol/confirm`   prove it, get recovery codes once
//!
//! Sign-in runs the same checks as `POST /auth/login` (login budgets, dummy
//! password verification, verified e-mail; see `auth::check_credentials`) and
//! then refuses accounts whose role does not grant admin. Every refusal — bad
//! input, unknown e-mail, wrong password, unverified e-mail, not an admin —
//! gets the same 401 body, so the endpoint reveals neither which e-mails exist
//! nor which accounts are admins. Throttling and the per-account lockout
//! (`services::admin_lockout`, applied to every e-mail) answer the generic 429.
//!
//! After the password:
//! - an account with a confirmed authenticator gets a `code_required` session
//!   (5 minutes; it can only submit the code or sign out) and the answer
//!   `{"state": "code_required"}`. A right code replaces it with a fully
//!   signed-in session under a new cookie token (30 min idle / 8 h absolute
//!   by default); the 5th wrong code revokes it.
//! - with `admin.require_2fa` on, an account without one gets an
//!   `enrol_required` session: it can read the session, enrol and sign out,
//!   and everything else answers 403 `two_factor_required`.
//! - otherwise the account is signed in without a second factor (15 min /
//!   4 h), and `offer_enrol` says whether enrolment is available.
//!
//! The request and response shapes are listed in `docs/api/admin-sessions.md`.

use axum::{
    extract::State,
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::admin_audit::{record_best_effort, AuditContext};
use crate::admin_session::{
    check_origin, clear_cookie, csrf_refused, grants_admin, has_csrf_header, session_cookie,
    session_ended, AdminSessionAuth, AnySession, PendingCodeSession, SessionOrEnrolment,
};
use crate::middleware::ClientIp;
use crate::routes::auth::{check_credentials, login_throttled, request_ip, CredentialFailure};
use crate::state::AppState;
use rcommerce_core::models::Customer;
use rcommerce_core::services::admin_audit::{self, AuditAction, AuditActor};
use rcommerce_core::services::admin_lockout::{self, Attempt};
use rcommerce_core::services::admin_session::{
    self, AdminSession, NewSession, RevokeReason, SessionOrigin, SessionState,
};
use rcommerce_core::services::admin_two_factor::{self, ConfirmOutcome};

/// Longest password accepted for re-confirmation (as at sign-in)
const MAX_PASSWORD_BYTES: usize = 128;

/// Sign-in request
#[derive(Debug, Deserialize)]
pub struct AdminSignInRequest {
    pub email: String,
    pub password: String,
}

/// A second-factor code: 6 digits from the authenticator, or (sign-in
/// only) a recovery code such as `ABCDE-23456`
#[derive(Debug, Deserialize)]
pub struct CodeRequest {
    pub code: String,
}

/// Re-confirmation: `kind` is `"code"` (accounts with an authenticator;
/// TOTP only, recovery codes are for sign-in) or `"password"` (accounts
/// without one)
#[derive(Debug, Deserialize)]
pub struct ReconfirmRequest {
    pub kind: String,
    pub value: String,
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
    /// `"signed_in"` or `"enrol_required"`
    pub state: &'static str,
    /// Whether the account has a confirmed second factor
    pub has_second_factor: bool,
    /// Whether this session's sign-in passed the second factor
    pub second_factor_verified: bool,
    pub idle_expires_at: DateTime<Utc>,
    pub absolute_expires_at: DateTime<Utc>,
}

impl AdminSessionInfo {
    fn new(
        customer: &Customer,
        session: &AdminSession,
        state: SessionState,
        has_second_factor: bool,
    ) -> Self {
        Self {
            admin: AdminIdentity {
                id: customer.id,
                email: customer.email.clone(),
                name: format!("{} {}", customer.first_name, customer.last_name)
                    .trim()
                    .to_string(),
            },
            state: public_state(state),
            has_second_factor,
            second_factor_verified: session.second_factor_verified,
            idle_expires_at: session.idle_expires_at,
            absolute_expires_at: session.absolute_expires_at,
        }
    }
}

/// The `state` the API reports for a session state
fn public_state(state: SessionState) -> &'static str {
    match state {
        SessionState::Active => "signed_in",
        SessionState::CodeRequired => "code_required",
        SessionState::EnrolRequired => "enrol_required",
    }
}

/// Sign-in (and code step) answer
#[derive(Debug, Serialize)]
pub struct AdminSignInResponse {
    /// `"signed_in"`, `"enrol_required"` or `"code_required"`
    pub state: &'static str,
    /// Absent while a code is required
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<AdminSessionInfo>,
    /// `"signed_in"` only: true when two-factor sign-in is available on this
    /// server and the account has not set it up (offer it once)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offer_enrol: Option<bool>,
}

/// Enrolment start answer
#[derive(Debug, Serialize)]
pub struct EnrolStartResponse {
    /// Base32 secret, for typing into the authenticator
    pub secret: String,
    /// `otpauth://totp/...` for a QR code
    pub otpauth_uri: String,
}

/// Enrolment confirm answer. The recovery codes are shown this once.
#[derive(Debug, Serialize)]
pub struct EnrolConfirmResponse {
    pub state: &'static str,
    pub recovery_codes: Vec<String>,
    pub session: AdminSessionInfo,
}

/// Re-confirmation answer
#[derive(Debug, Serialize)]
pub struct ReconfirmResponse {
    /// One money-moving action may run until then
    pub reconfirmed_until: DateTime<Utc>,
}

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({ "error": { "code": code, "message": message } })),
    )
        .into_response()
}

/// The one answer every refused sign-in gets (and a wrong code)
fn sign_in_refused() -> Response {
    error_response(
        StatusCode::UNAUTHORIZED,
        "invalid_credentials",
        "email, password or code is wrong",
    )
}

/// 503 while `admin.totp_key` is unset
fn two_factor_unavailable() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "two_factor_unavailable",
        "Two-factor sign-in is not configured on this server (admin.totp_key is not set)",
    )
}

/// Attach a fresh session cookie
fn with_cookie(mut response: Response, token: &str, session: &AdminSession) -> Response {
    response
        .headers_mut()
        .insert(header::SET_COOKIE, session_cookie(token, session));
    response
}

/// Attach the cookie-clearing header
fn clearing_cookie(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::SET_COOKIE, clear_cookie());
    response
}

fn admin_actor(customer_id: Uuid) -> AuditActor {
    AuditActor::Admin { customer_id }
}

/// `{"before": {key: null}, "after": {key: value}}`: how details of a
/// two-factor event are put in `changes`. Never codes, passwords or secrets.
fn detail(key: &str, value: serde_json::Value) -> (serde_json::Value, serde_json::Value) {
    (json!({ key: null }), json!({ key: value }))
}

/// Audit a lockout of `email` — only when it belongs to an admin account (the
/// log covers admin accounts). Runs in the background: looking the e-mail up
/// on the request path would make locks of admin e-mails measurably slower
/// to answer than others.
fn audit_lockout_in_background(state: &AppState, audit: &AuditContext, email: &str) {
    let state = state.clone();
    let audit = audit.clone();
    let email = email.to_string();
    tokio::spawn(async move {
        let customer = match state.customer_service.find_by_email(&email).await {
            Ok(Some(customer)) if grants_admin(&customer.role) => customer,
            Ok(_) => return,
            Err(e) => {
                tracing::warn!("lockout audit: account lookup failed: {e}");
                return;
            }
        };
        audit_lockout(&state, &audit, &customer).await;
    });
}

async fn audit_lockout(state: &AppState, audit: &AuditContext, customer: &Customer) {
    let (before, after) = detail("locked_minutes", json!(admin_lockout::LOCK_SECONDS / 60));
    let event = audit
        .event(admin_actor(customer.id), AuditAction::AdminLockedOut)
        .entity("customer", customer.id)
        .changes(&before, &after);
    record_best_effort(state.db.pool(), &event).await;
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
    let pool = state.db.pool();
    // Per-account lockout, for every e-mail alike (known or not, admin or
    // not); checked before anything about the account is looked at.
    match admin_lockout::reserve(pool, &payload.email).await {
        Ok(Attempt::Allowed) => {}
        Ok(Attempt::Locked {
            retry_after,
            newly_locked,
        }) => {
            if newly_locked {
                audit_lockout_in_background(&state, &audit, &payload.email);
            }
            return login_throttled(retry_after);
        }
        Err(e) => return e.into_response(),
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
    // Not an admin: the same answer as a wrong password, and the attempt
    // stays counted like one. No audit row — the log only covers admin
    // accounts.
    if !grants_admin(&customer.role) {
        return sign_in_refused();
    }

    // Housekeeping is log-and-continue: it must never fail a sign-in.
    if let Err(e) = admin_session::sweep_ended(pool, admin_session::SWEEP_LIMIT).await {
        tracing::warn!("admin session sweep failed: {e}");
    }
    if let Err(e) = admin_lockout::sweep(pool, admin_lockout::SWEEP_LIMIT).await {
        tracing::warn!("admin lockout sweep failed: {e}");
    }

    let two_factor = match admin_two_factor::status(pool, customer.id).await {
        Ok(status) => status,
        Err(e) => return e.into_response(),
    };
    let has_second_factor = two_factor.is_confirmed();
    let kind = if has_second_factor {
        // The attempt stays counted until the code is accepted, so codes
        // cannot be tried without limit by signing in again and again.
        NewSession::CodeRequired
    } else {
        if let Err(e) = admin_lockout::clear(pool, &payload.email).await {
            return e.into_response();
        }
        if state.admin_two_factor.require {
            NewSession::EnrolRequired
        } else {
            NewSession::SignedIn {
                second_factor_verified: false,
            }
        }
    };
    let (token, session) = match admin_session::start(
        pool,
        customer.id,
        kind,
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

    let action = if has_second_factor {
        AuditAction::AdminSignInCodeRequired
    } else {
        AuditAction::AdminSignIn
    };
    let event = audit
        .event(admin_actor(customer.id), action)
        .entity("customer", customer.id)
        .used_second_factor(Some(false));
    record_best_effort(pool, &event).await;

    let body = if has_second_factor {
        AdminSignInResponse {
            state: public_state(SessionState::CodeRequired),
            session: None,
            offer_enrol: None,
        }
    } else {
        let offer_enrol = state.admin_two_factor.key.is_some();
        AdminSignInResponse {
            state: public_state(session.state),
            session: Some(AdminSessionInfo::new(
                &customer,
                &session,
                session.state,
                false,
            )),
            offer_enrol: (session.state == SessionState::Active).then_some(offer_enrol),
        }
    };
    no_store(with_cookie(Json(body).into_response(), &token, &session))
}

/// POST /admin/session/code — the second sign-in step. Only a
/// `code_required` session may call it (409 `no_code_pending` otherwise).
///
/// Takes a current TOTP code or an unused recovery code. Right: the session
/// becomes fully signed in under a NEW token (new cookie) with the longer
/// limits. Wrong: 401 `invalid_credentials`; the 5th wrong code revokes the
/// session (cookie cleared, sign in again). Codes count toward the account's
/// lockout; while it is locked the pending session is revoked and 429 is
/// answered.
pub async fn submit_code(
    State(state): State<AppState>,
    PendingCodeSession(auth): PendingCodeSession,
    audit: AuditContext,
    Json(payload): Json<CodeRequest>,
) -> Response {
    let pool = state.db.pool();
    let customer = &auth.customer;
    match admin_lockout::reserve(pool, &customer.email).await {
        Ok(Attempt::Allowed) => {}
        Ok(Attempt::Locked {
            retry_after,
            newly_locked,
        }) => {
            if newly_locked {
                audit_lockout(&state, &audit, customer).await;
            }
            if let Err(e) =
                admin_session::revoke(pool, auth.session.id, RevokeReason::AccountLocked).await
            {
                return e.into_response();
            }
            return clearing_cookie(login_throttled(retry_after));
        }
        Err(e) => return e.into_response(),
    }

    let code = payload.code.trim();
    let verified = if admin_two_factor::is_totp_shaped(code) {
        match &state.admin_two_factor.key {
            Some(key) => {
                admin_two_factor::verify_totp(pool, key, customer.id, code, Utc::now()).await
            }
            None => return two_factor_unavailable(),
        }
        .map(|ok| ok.then_some("totp"))
    } else {
        admin_two_factor::use_recovery_code(pool, customer.id, code)
            .await
            .map(|ok| ok.then_some("recovery_code"))
    };
    let method = match verified {
        Ok(method) => method,
        Err(e) => return e.into_response(),
    };

    let Some(method) = method else {
        let (failures, revoked) =
            match admin_session::record_failed_attempt(pool, auth.session.id).await {
                Ok(outcome) => outcome,
                Err(e) => return e.into_response(),
            };
        let event = audit
            .event(admin_actor(customer.id), AuditAction::AdminSignInCodeFailed)
            .entity("customer", customer.id)
            .used_second_factor(Some(false))
            .changes(
                &json!({"failed_attempts": failures - 1, "session_revoked": false}),
                &json!({"failed_attempts": failures, "session_revoked": revoked}),
            );
        record_best_effort(pool, &event).await;
        return if revoked {
            clearing_cookie(sign_in_refused())
        } else {
            sign_in_refused()
        };
    };

    if let Err(e) = admin_lockout::clear(pool, &customer.email).await {
        return e.into_response();
    }
    let upgraded = match admin_session::upgrade(
        pool,
        auth.session.id,
        SessionState::CodeRequired,
        &state.admin_session_policy,
    )
    .await
    {
        Ok(Some(upgraded)) => upgraded,
        Ok(None) => return session_ended(),
        Err(e) => return e.into_response(),
    };
    let (token, session) = upgraded;

    let (before, after) = detail("second_factor", json!(method));
    let event = audit
        .event(admin_actor(customer.id), AuditAction::AdminSignIn)
        .entity("customer", customer.id)
        .used_second_factor(Some(true))
        .changes(&before, &after);
    record_best_effort(pool, &event).await;
    if method == "recovery_code" {
        let unused = admin_two_factor::unused_recovery_codes(pool, customer.id)
            .await
            .unwrap_or_default();
        let event = audit
            .event(admin_actor(customer.id), AuditAction::AdminRecoveryCodeUsed)
            .entity("customer", customer.id)
            .used_second_factor(Some(true))
            .changes(
                &json!({"unused_recovery_codes": unused + 1}),
                &json!({"unused_recovery_codes": unused}),
            );
        record_best_effort(pool, &event).await;
    }

    let body = AdminSignInResponse {
        state: public_state(session.state),
        session: Some(AdminSessionInfo::new(
            customer,
            &session,
            session.state,
            true,
        )),
        offer_enrol: Some(false),
    };
    no_store(with_cookie(Json(body).into_response(), &token, &session))
}

/// GET /admin/session (also for `enrol_required` sessions)
pub async fn current(
    State(state): State<AppState>,
    SessionOrEnrolment(auth): SessionOrEnrolment,
) -> Response {
    session_answer(&state, &auth).await
}

/// POST /admin/session/keepalive. Authenticating the request already
/// recorded the activity; this answers the new expiries.
pub async fn keepalive(State(state): State<AppState>, auth: AdminSessionAuth) -> Response {
    session_answer(&state, &auth).await
}

async fn session_answer(state: &AppState, auth: &AdminSessionAuth) -> Response {
    let has_second_factor = match admin_two_factor::status(state.db.pool(), auth.customer.id).await
    {
        Ok(status) => status.is_confirmed(),
        Err(e) => return e.into_response(),
    };
    no_store(
        Json(AdminSessionInfo::new(
            &auth.customer,
            &auth.session,
            auth.state,
            has_second_factor,
        ))
        .into_response(),
    )
}

/// DELETE /admin/session (any live session, pending ones included)
pub async fn sign_out(
    State(state): State<AppState>,
    AnySession(auth): AnySession,
    audit: AuditContext,
) -> Response {
    let pool = state.db.pool();
    if let Err(e) = admin_session::revoke(pool, auth.session.id, RevokeReason::SignOut).await {
        return e.into_response();
    }
    let event = audit
        .event(admin_actor(auth.customer.id), AuditAction::AdminSignOut)
        .entity("customer", auth.customer.id);
    record_best_effort(pool, &event).await;

    clearing_cookie(StatusCode::NO_CONTENT.into_response())
}

/// POST /admin/session/reconfirm — prove presence right before a
/// money-moving action. `kind: "code"` (TOTP) for accounts with an
/// authenticator, `kind: "password"` for accounts without one; the other
/// kind is refused with 400 `reconfirm_kind_not_allowed`. Success: one
/// money-moving action may run within 2 minutes. Failure: 403
/// `reconfirm_failed`; failures count toward the account lockout (429 while
/// locked) and the 5th revokes the session (401, cookie cleared).
pub async fn reconfirm(
    State(state): State<AppState>,
    auth: AdminSessionAuth,
    audit: AuditContext,
    Json(payload): Json<ReconfirmRequest>,
) -> Response {
    let pool = state.db.pool();
    let customer = &auth.customer;
    let has_second_factor = match admin_two_factor::status(pool, customer.id).await {
        Ok(status) => status.is_confirmed(),
        Err(e) => return e.into_response(),
    };
    match (payload.kind.as_str(), has_second_factor) {
        ("code", true) | ("password", false) => {}
        ("code", false) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "reconfirm_kind_not_allowed",
                "This account has no authenticator: confirm with your password",
            )
        }
        ("password", true) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "reconfirm_kind_not_allowed",
                "This account has an authenticator: confirm with a code from it",
            )
        }
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_kind",
                "kind must be \"code\" or \"password\"",
            )
        }
    }
    let key = state.admin_two_factor.key.as_ref();
    if has_second_factor && key.is_none() {
        return two_factor_unavailable();
    }

    match admin_lockout::reserve(pool, &customer.email).await {
        Ok(Attempt::Allowed) => {}
        Ok(Attempt::Locked {
            retry_after,
            newly_locked,
        }) => {
            if newly_locked {
                audit_lockout(&state, &audit, customer).await;
            }
            return login_throttled(retry_after);
        }
        Err(e) => return e.into_response(),
    }

    let verified = match key.filter(|_| has_second_factor) {
        Some(key) => {
            match admin_two_factor::verify_totp(pool, key, customer.id, &payload.value, Utc::now())
                .await
            {
                Ok(ok) => ok,
                Err(e) => return e.into_response(),
            }
        }
        None => match verify_password(&state, customer, &payload.value) {
            Ok(ok) => ok,
            Err(response) => return response,
        },
    };

    let kind = if has_second_factor {
        "code"
    } else {
        "password"
    };
    if !verified {
        let (failures, revoked) =
            match admin_session::record_failed_attempt(pool, auth.session.id).await {
                Ok(outcome) => outcome,
                Err(e) => return e.into_response(),
            };
        let event = audit
            .event(admin_actor(customer.id), AuditAction::AdminReconfirmFailed)
            .entity("customer", customer.id)
            .changes(
                &json!({"kind": null, "failed_attempts": failures - 1, "session_revoked": false}),
                &json!({"kind": kind, "failed_attempts": failures, "session_revoked": revoked}),
            );
        record_best_effort(pool, &event).await;
        return if revoked {
            session_ended()
        } else {
            error_response(
                StatusCode::FORBIDDEN,
                "reconfirm_failed",
                "That code or password is not right",
            )
        };
    }

    if let Err(e) = admin_lockout::clear(pool, &customer.email).await {
        return e.into_response();
    }
    let until = match admin_session::grant_reconfirm(pool, auth.session.id).await {
        Ok(Some(until)) => until,
        Ok(None) => return session_ended(),
        Err(e) => return e.into_response(),
    };
    let (before, after) = detail("kind", json!(kind));
    let event = audit
        .event(admin_actor(customer.id), AuditAction::AdminReconfirmed)
        .entity("customer", customer.id)
        .changes(&before, &after);
    record_best_effort(pool, &event).await;
    no_store(
        Json(ReconfirmResponse {
            reconfirmed_until: until,
        })
        .into_response(),
    )
}

/// Check the account's password (re-confirmation of an account without an
/// authenticator)
fn verify_password(
    state: &AppState,
    customer: &Customer,
    password: &str,
) -> Result<bool, Response> {
    let Some(hash) = customer.password_hash.as_deref() else {
        return Ok(false);
    };
    if password.is_empty() || password.len() > MAX_PASSWORD_BYTES {
        return Ok(false);
    }
    state
        .auth_service
        .verify_password(password, hash)
        .map(|(valid, _)| valid)
        .map_err(|e| e.into_response())
}

/// POST /admin/2fa/enrol/start — a new authenticator secret, stored
/// unconfirmed (replacing an earlier unconfirmed one). 409
/// `two_factor_already_enrolled` once confirmed: only an operator can reset
/// it (`rcommerce admin reset-2fa`). 503 `two_factor_unavailable` without
/// `admin.totp_key`.
pub async fn enrol_start(
    State(state): State<AppState>,
    SessionOrEnrolment(auth): SessionOrEnrolment,
) -> Response {
    let Some(key) = &state.admin_two_factor.key else {
        return two_factor_unavailable();
    };
    let secret =
        match admin_two_factor::begin_enrolment(state.db.pool(), key, auth.customer.id).await {
            Ok(Some(secret)) => secret,
            Ok(None) => {
                return error_response(
                    StatusCode::CONFLICT,
                    "two_factor_already_enrolled",
                    "Two-factor sign-in is already set up for this account",
                )
            }
            Err(e) => return e.into_response(),
        };
    no_store(
        Json(EnrolStartResponse {
            secret: admin_two_factor::encode_secret(&secret),
            otpauth_uri: admin_two_factor::otpauth_uri(
                &state.admin_two_factor.issuer,
                &auth.customer.email,
                &secret,
            ),
        })
        .into_response(),
    )
}

/// POST /admin/2fa/enrol/confirm — prove the authenticator holds the secret.
/// Success, in one transaction: the enrolment is confirmed, ten recovery
/// codes are issued (returned this once), every OTHER session of the account
/// is revoked, and this session becomes fully signed in with the second
/// factor under a NEW token (new cookie). 400 `invalid_code` for a wrong
/// code; 409 `no_enrolment_pending` without a started enrolment.
pub async fn enrol_confirm(
    State(state): State<AppState>,
    SessionOrEnrolment(auth): SessionOrEnrolment,
    audit: AuditContext,
    Json(payload): Json<CodeRequest>,
) -> Response {
    let Some(key) = &state.admin_two_factor.key else {
        return two_factor_unavailable();
    };
    match enrol_confirm_tx(&state, key, &auth, &audit, &payload.code).await {
        Ok(response) => response,
        Err(e) => e.into_response(),
    }
}

async fn enrol_confirm_tx(
    state: &AppState,
    key: &admin_two_factor::TotpKey,
    auth: &AdminSessionAuth,
    audit: &AuditContext,
    code: &str,
) -> rcommerce_core::Result<Response> {
    let customer = &auth.customer;
    let mut tx = state.db.pool().begin().await?;
    let recovery_codes =
        match admin_two_factor::confirm_enrolment(&mut tx, key, customer.id, code, Utc::now())
            .await?
        {
            ConfirmOutcome::Confirmed { recovery_codes } => recovery_codes,
            ConfirmOutcome::WrongCode => {
                return Ok(error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_code",
                    "That code is not right. Check the authenticator app and try again",
                ))
            }
            ConfirmOutcome::NothingToConfirm => {
                return Ok(error_response(
                    StatusCode::CONFLICT,
                    "no_enrolment_pending",
                    "Start enrolment first (POST /api/v1/admin/2fa/enrol/start)",
                ))
            }
        };
    let Some((token, session)) = admin_session::upgrade(
        &mut *tx,
        auth.session.id,
        auth.session.state,
        &state.admin_session_policy,
    )
    .await?
    else {
        return Ok(session_ended());
    };
    let others = admin_session::revoke_others_tx(
        &mut tx,
        customer.id,
        session.id,
        RevokeReason::SecondFactorEnrolled,
    )
    .await?;
    let event = audit
        .event(
            admin_actor(customer.id),
            AuditAction::AdminTwoFactorEnrolled,
        )
        .entity("customer", customer.id)
        .used_second_factor(Some(true))
        .changes(
            &json!({"second_factor": null, "other_sessions_ended": null}),
            &json!({"second_factor": "totp", "other_sessions_ended": others}),
        );
    admin_audit::record(&mut *tx, &event).await?;
    tx.commit().await?;

    let body = EnrolConfirmResponse {
        state: public_state(session.state),
        recovery_codes,
        session: AdminSessionInfo::new(customer, &session, session.state, true),
    };
    Ok(no_store(with_cookie(
        Json(body).into_response(),
        &token,
        &session,
    )))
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
/// routes authenticate the cookie themselves, each accepting only the session
/// states it is meant for (`crate::admin_session::SessionAccess`).
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/admin/session",
            post(sign_in).get(current).delete(sign_out),
        )
        .route("/admin/session/code", post(submit_code))
        .route("/admin/session/keepalive", post(keepalive))
        .route("/admin/session/reconfirm", post(reconfirm))
        .route("/admin/2fa/enrol/start", post(enrol_start))
        .route("/admin/2fa/enrol/confirm", post(enrol_confirm))
}
