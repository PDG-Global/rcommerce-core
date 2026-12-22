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

pub mod accounting;
pub mod admin;
pub mod admin_session;
pub mod auth;
pub mod cart;
pub mod checkout;
pub mod contact;
pub mod coupon;
pub mod customer;
pub mod downloads;
pub mod dunning;
pub mod email_helpers;
pub mod invoice;
pub mod newsletter;
pub mod order;
pub mod payment;
pub mod product;
pub mod review;
pub mod statistics;
pub mod subscription;
pub mod webhook;
pub mod woocommerce;

/// Out-of-range pagination guard shared by the list endpoints (#181):
/// `page` and `per_page` must be at least 1, `per_page` above
/// `max_per_page` clamps (the long-standing tolerant behavior), and the
/// resulting offset must not overflow. Errors are 400s that name the
/// parameter — the same answer the order and customer lists give (#98/#165).
pub(crate) fn checked_pagination(
    page: Option<i64>,
    per_page: Option<i64>,
    default_per_page: i64,
    max_per_page: i64,
) -> Result<(i64, i64, i64), rcommerce_core::Error> {
    let page = page.unwrap_or(1);
    if page < 1 {
        return Err(rcommerce_core::Error::validation("page must be at least 1"));
    }
    let per_page = per_page.unwrap_or(default_per_page).min(max_per_page);
    if per_page < 1 {
        return Err(rcommerce_core::Error::validation(
            "per_page must be at least 1",
        ));
    }
    let offset = (page - 1)
        .checked_mul(per_page)
        .ok_or_else(|| rcommerce_core::Error::validation("page is too large"))?;
    Ok((page, per_page, offset))
}

/// Phone numbers are mandatory on all newly written addresses (account
/// addresses and checkout shipping/billing addresses). The DB column stays
/// nullable for legacy/imported rows; this is enforced at the API boundary.
pub(crate) fn require_address_phone(phone: &Option<String>) -> Result<(), rcommerce_core::Error> {
    match phone.as_deref().map(str::trim) {
        Some(p) if !p.is_empty() => Ok(()),
        _ => Err(rcommerce_core::Error::validation(
            "Phone number is required",
        )),
    }
}

pub use accounting::accounting_router;
pub use admin::router as admin_router;
pub use admin_session::router as admin_session_router;
pub use auth::protected_router as auth_protected_router;
pub use auth::public_router as auth_public_router;
pub use cart::protected_router as cart_protected_router;
pub use cart::public_router as cart_public_router;
pub use cart::router as cart_router;
pub use checkout::router as checkout_router;
pub use coupon::router as coupon_router;
pub use customer::router as customer_router;
pub use downloads::router as downloads_router;
pub use downloads::{
    admin_router as downloads_admin_router, protected_router as downloads_protected_router,
};
pub use dunning::{admin_router as dunning_admin_router, router as dunning_router};
pub use newsletter::router as newsletter_router;
pub use order::router as order_router;
pub use payment::router as payment_router;
pub use product::admin_router as product_admin_router;
pub use product::router as product_router;
pub use review::admin_router as review_admin_router;
pub use review::protected_router as review_protected_router;
pub use review::public_router as review_public_router;
pub use statistics::router as statistics_router;
pub use subscription::{admin_router as subscription_admin_router, router as subscription_router};
pub use webhook::router as webhook_router;

/// The client-safe `{"error": ...}` response for handlers that build their
/// error JSON by hand (checkout, saved-card consents) instead of returning
/// `Error::into_response`. One rule for the whole API:
///
/// - the error's OWN status is kept — 401/403/404/409/422 stay themselves,
///   they are never flattened to 400;
/// - client errors (4xx) keep their message;
/// - server failures (5xx) answer their own 5xx status with a generic
///   message, and the details are logged with the error category.
pub(crate) fn error_json(
    error: rcommerce_core::Error,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    let status = axum::http::StatusCode::from_u16(error.status_code())
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    if status.is_server_error() {
        tracing::error!(category = error.category(), "request failed: {}", error);
    }
    (
        status,
        axum::Json(serde_json::json!({ "error": error.public_message() })),
    )
}

/// WooCommerce-format error response
pub fn woocommerce_error(status: u16, code: &str, message: &str) -> axum::response::Response {
    let body = serde_json::json!({
        "code": code,
        "message": message,
        "data": { "status": status }
    });
    axum::http::Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=UTF-8")
        .body(axum::body::Body::from(
            serde_json::to_string(&body).unwrap_or_default(),
        ))
        .unwrap()
}

#[cfg(test)]
mod pagination_tests {
    //! The out-of-range guard every list endpoint shares (#181): below-1
    //! values and overflowing offsets are 400s that name the parameter,
    //! like the order and customer lists (#98/#165); per_page above the
    //! cap keeps the long-standing silent clamp.
    use super::checked_pagination;

    #[test]
    fn defaults_when_absent() {
        let (page, per_page, offset) = checked_pagination(None, None, 20, 100).unwrap();
        assert_eq!((page, per_page, offset), (1, 20, 0));
    }

    #[test]
    fn page_zero_is_rejected_and_names_page() {
        let err = checked_pagination(Some(0), None, 20, 100).unwrap_err();
        assert!(err.to_string().contains("page"), "unexpected: {err}");
    }

    #[test]
    fn negative_page_is_rejected() {
        assert!(checked_pagination(Some(-3), None, 20, 100).is_err());
    }

    #[test]
    fn zero_and_negative_per_page_are_rejected_and_name_per_page() {
        for bad in [0, -1] {
            let err = checked_pagination(None, Some(bad), 20, 100).unwrap_err();
            assert!(err.to_string().contains("per_page"), "unexpected: {err}");
        }
    }

    #[test]
    fn per_page_above_the_cap_clamps() {
        let (_p, per_page, _o) = checked_pagination(None, Some(500), 20, 100).unwrap();
        assert_eq!(per_page, 100);
    }

    #[test]
    fn overflowing_offset_is_rejected_as_page_too_large() {
        // The reporter's cases: i64::MAX and 2^58+1 with per_page 64 both
        // wrapped to a negative or zero offset in a release build.
        for page in [i64::MAX, (1i64 << 58) + 1] {
            let err = checked_pagination(Some(page), Some(64), 20, 100).unwrap_err();
            assert!(
                err.to_string().contains("page is too large"),
                "unexpected: {err}"
            );
        }
    }

    #[test]
    fn largest_valid_page_still_works() {
        // (page - 1) * per_page must fit: page * 100 <= i64::MAX
        let page = i64::MAX / 100;
        let (p, per_page, offset) = checked_pagination(Some(page), Some(100), 20, 100).unwrap();
        assert_eq!(p, page);
        assert_eq!(per_page, 100);
        assert_eq!(offset, (page - 1) * 100);
    }
}

#[cfg(test)]
mod tests {
    use super::require_address_phone;

    /// Server failures answer their own 5xx status with a generic message;
    /// the internal details (column names, upstream hosts) never reach the
    /// body.
    #[test]
    fn error_json_hides_server_failures_and_keeps_their_status() {
        let db = rcommerce_core::Error::Database(sqlx::Error::ColumnNotFound(
            "customers.secret_column".to_string(),
        ));
        let (status, body) = super::error_json(db);
        assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.0["error"], "Internal server error");
        assert!(!body.0.to_string().contains("secret_column"));

        let net = rcommerce_core::Error::Network(
            "connect to https://upstream.internal:443 failed".to_string(),
        );
        let (status, body) = super::error_json(net);
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body.0["error"], "Service temporarily unavailable");
        assert!(!body.0.to_string().contains("upstream.internal"));
    }

    /// Client errors keep their message AND their own status — 401/403/409/422
    /// are never flattened to 400.
    #[test]
    fn error_json_keeps_client_statuses_and_messages() {
        let cases: Vec<(rcommerce_core::Error, u16, &str)> = vec![
            (
                rcommerce_core::Error::Unauthorized("Invalid or expired token".into()),
                401,
                "Invalid or expired token",
            ),
            (
                rcommerce_core::Error::Forbidden("Admin access required".into()),
                403,
                "Admin access required",
            ),
            (
                rcommerce_core::Error::NotFound("Order not found".into()),
                404,
                "Order not found",
            ),
            (
                rcommerce_core::Error::Validation("Phone number is required".into()),
                400,
                "Phone number is required",
            ),
            (
                rcommerce_core::Error::Payment("Card declined".into()),
                402,
                "Card declined",
            ),
            (
                rcommerce_core::Error::HttpError(
                    axum::http::StatusCode::CONFLICT,
                    "Email already registered".into(),
                ),
                409,
                "Email already registered",
            ),
            (
                rcommerce_core::Error::HttpError(
                    axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                    "Coupon expired".into(),
                ),
                422,
                "Coupon expired",
            ),
        ];
        for (err, status, _msg) in cases {
            // 4xx keep their full Display message (prefix included), exactly
            // as Error::into_response has always answered it.
            let expected = err.to_string();
            let (got_status, body) = super::error_json(err);
            assert_eq!(got_status.as_u16(), status);
            assert_eq!(body.0["error"], expected);
        }
    }

    #[test]
    fn require_address_phone_accepts_present_numbers() {
        assert!(require_address_phone(&Some("+852 9123 4567".to_string())).is_ok());
        assert!(require_address_phone(&Some(" 5551234 ".to_string())).is_ok());
    }

    #[test]
    fn require_address_phone_rejects_missing_or_blank() {
        for phone in [None, Some(String::new()), Some("   ".to_string())] {
            let err = require_address_phone(&phone).expect_err("phone must be rejected");
            assert!(
                err.to_string().contains("Phone number is required"),
                "unexpected error: {err}"
            );
        }
    }
}
