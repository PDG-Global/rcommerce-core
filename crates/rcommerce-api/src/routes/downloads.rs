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

//! Download routes for digital products
//!
//! Provides endpoints for:
//! - Downloading files with a download token (public: the token is the secret)
//! - Listing an order's downloads (the order's customer, or an admin)
//! - Generating a download token for an order item (admin)

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, StatusCode},
    response::Response,
    routing::{get, post},
    Extension, Json, Router,
};
use sqlx::Row;
use uuid::Uuid;

use crate::middleware::JwtAuth;
use crate::state::AppState;
use rcommerce_core::models::{OrderItem, Product};
use rcommerce_core::Error;

/// JSON body on success, the error's status and message otherwise
type JsonResult = Result<Json<serde_json::Value>, Error>;

/// Download URL for a token
fn download_url(token: &str) -> String {
    format!("/api/v1/downloads/{}", token)
}

/// Build a safe Content-Disposition for a download. Product titles are
/// admin-supplied text: a `"` must not break out of the quoted filename and
/// CR/LF must never reach a header value. The quoted filename is sanitized
/// to ASCII graphics without quotes or backslashes; the full name is also
/// carried RFC 5987-style as `filename*=UTF-8''<percent-encoded>`. Returns
/// None when no safe value can be built — the caller sends plain
/// `attachment` instead of panicking.
fn content_disposition(file_name: &str) -> Option<header::HeaderValue> {
    let ascii: String = file_name
        .chars()
        .filter(|c| c.is_ascii_graphic() && *c != '"' && *c != '\\')
        .collect();
    let mut ext = String::new();
    for byte in file_name.as_bytes() {
        let c = *byte as char;
        if c.is_ascii_alphanumeric()
            || matches!(
                c,
                '!' | '#' | '$' | '&' | '+' | '-' | '.' | '^' | '_' | '`' | '|' | '~'
            )
        {
            ext.push(c);
        } else {
            ext.push_str(&format!("%{byte:02X}"));
        }
    }
    let value = if ascii.is_empty() {
        format!("attachment; filename*=UTF-8''{ext}")
    } else {
        format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{ext}")
    };
    header::HeaderValue::from_str(&value).ok()
}

/// List downloads for an order (its customer, or an admin)
///
/// GET /api/v1/orders/{id}/downloads
///
/// A customer sees the order only when it is theirs, paid and not refunded;
/// every other case answers as a missing order, so a guessed id reveals
/// nothing about whether it exists or who owns it.
pub async fn list_order_downloads(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    Path(order_id): Path<Uuid>,
) -> JsonResult {
    let row = sqlx::query(
        "SELECT customer_id, payment_status::text AS payment_status, status::text AS status \
         FROM orders WHERE id = $1",
    )
    .bind(order_id)
    .fetch_optional(state.db.pool())
    .await?;

    let allowed = match row {
        Some(row) => {
            if auth.is_admin() {
                true
            } else {
                let owner: Option<Uuid> = row.try_get("customer_id")?;
                let payment_status: String = row.try_get("payment_status")?;
                let status: String = row.try_get("status")?;
                owner == Some(auth.customer_id) && payment_status == "paid" && status != "refunded"
            }
        }
        None => false,
    };
    if !allowed {
        return Err(Error::not_found("Order not found"));
    }

    let downloads: Vec<serde_json::Value> = state
        .digital_product_service
        .get_order_downloads(order_id)
        .await?
        .into_iter()
        .map(|d| {
            serde_json::json!({
                "id": d.id,
                "order_item_id": d.order_item_id,
                "download_token": d.download_token,
                "download_count": d.download_count,
                "download_limit": d.download_limit,
                "expires_at": d.expires_at,
                "created_at": d.created_at,
                "download_url": download_url(&d.download_token),
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "downloads": downloads })))
}

/// Download a file using a token
///
/// GET /api/v1/downloads/{token}
///
/// The token is the credential (256 random bits, not guessable). The service
/// consumes the download count atomically and only serves paid, unrefunded
/// orders; expired and exhausted links answer 400, unknown ones 404.
pub async fn download_file(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Response<Body> {
    match state.digital_product_service.record_download(&token).await {
        Ok(download_response) => {
            // Stream the stored file (the storage path, not the signed URL)
            match state
                .file_upload_service
                .get_file_stream(&download_response.storage_path)
                .await
            {
                Ok(file_data) => {
                    // A title that cannot be made safe falls back to plain
                    // `attachment`; no header value is ever unwrapped.
                    let disposition = content_disposition(&download_response.file_name)
                        .unwrap_or_else(|| header::HeaderValue::from_static("attachment"));
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/octet-stream")
                        .header(header::CONTENT_DISPOSITION, disposition)
                        .header(header::CONTENT_LENGTH, file_data.len())
                        .body(Body::from(file_data))
                        .unwrap_or_else(|e| {
                            tracing::error!("Failed to build download response: {}", e);
                            let mut response = Response::new(Body::from("Download failed"));
                            *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                            response
                        })
                }
                Err(Error::Validation(msg)) => Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(Body::from(msg))
                    .unwrap(),
                Err(e) => {
                    tracing::error!("Failed to read file: {}", e);
                    Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(Body::from("Failed to read file"))
                        .unwrap()
                }
            }
        }
        Err(Error::NotFound(_)) => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("Download not found"))
            .unwrap(),
        Err(Error::Validation(msg)) => Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Body::from(msg))
            .unwrap(),
        Err(e) => {
            tracing::error!("Download error: {}", e);
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::from("Download failed"))
                .unwrap()
        }
    }
}

/// Get download info (without actually downloading)
///
/// GET /api/v1/downloads/{token}/info
pub async fn get_download_info(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> JsonResult {
    let download = state
        .digital_product_service
        .get_download_by_token(&token)
        .await?
        .ok_or_else(|| Error::not_found("Download not found"))?;
    Ok(Json(serde_json::json!({
        "id": download.id,
        "download_token": download.download_token,
        "download_count": download.download_count,
        "download_limit": download.download_limit,
        "expires_at": download.expires_at,
        "is_expired": download.expires_at.map(|exp| chrono::Utc::now() > exp).unwrap_or(false),
        "downloads_remaining": download.download_limit.map(|limit| limit - download.download_count),
    })))
}

/// Generate a new download token for an order item, with the product's
/// download limit and expiry (admin: a customer creating its own would reset
/// its download limit)
///
/// POST /api/v1/admin/orders/{id}/items/{item_id}/downloads
pub async fn create_download(
    State(state): State<AppState>,
    Path((order_id, item_id)): Path<(Uuid, Uuid)>,
) -> Result<(StatusCode, Json<serde_json::Value>), Error> {
    let item =
        sqlx::query_as::<_, OrderItem>("SELECT * FROM order_items WHERE id = $1 AND order_id = $2")
            .bind(item_id)
            .bind(order_id)
            .fetch_optional(state.db.pool())
            .await?
            .ok_or_else(|| Error::not_found("Order item not found"))?;
    let product = sqlx::query_as::<_, Product>("SELECT * FROM products WHERE id = $1")
        .bind(item.product_id)
        .fetch_optional(state.db.pool())
        .await?
        .ok_or_else(|| Error::not_found("Product not found"))?;
    // Record the order's customer on the download (it was left NULL before)
    let customer_id: Option<Uuid> =
        sqlx::query_scalar("SELECT customer_id FROM orders WHERE id = $1")
            .bind(order_id)
            .fetch_one(state.db.pool())
            .await?;

    let download = state
        .digital_product_service
        .create_download(
            item_id,
            customer_id,
            product.download_limit,
            product.download_expiry_days,
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "id": download.id,
            "download_token": download.download_token,
            "download_url": download_url(&download.download_token),
            "expires_at": download.expires_at,
            "download_limit": download.download_limit,
        })),
    ))
}

/// Public download routes: the token in the path is the credential
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/downloads/{token}", get(download_file))
        .route("/downloads/{token}/info", get(get_download_info))
}

/// Download routes for signed-in customers (mounted behind auth_middleware)
pub fn protected_router() -> Router<AppState> {
    Router::new().route("/orders/{id}/downloads", get(list_order_downloads))
}

/// Admin download routes (mounted behind admin_middleware)
pub fn admin_router() -> Router<AppState> {
    Router::new().route(
        "/admin/orders/{id}/items/{item_id}/downloads",
        post(create_download),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition_sanitizes_quotes_and_control_chars() {
        // A quote must not break out of the quoted filename
        let value = content_disposition("evil\"; filename*=UTF-8''evil.exe; x=\"")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(value.starts_with("attachment; filename=\""));
        // The quoted part carries no quote, backslash or control character
        let quoted = value
            .split("filename=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert!(!quoted.contains('"') && !quoted.contains('\\'));
        assert!(quoted.chars().all(|c| c.is_ascii_graphic()));
        // The full name survives percent-encoded in filename*
        assert!(value.contains("filename*=UTF-8''evil%22%3B%20"));
    }

    #[test]
    fn content_disposition_never_carries_crlf() {
        let value = content_disposition("book\r\nX-Injected: yes\r\n.pdf")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(!value.contains('\r') && !value.contains('\n'));
        assert!(value.contains("filename*=UTF-8''book%0D%0AX-Injected%3A%20yes%0D%0A.pdf"));
    }

    #[test]
    fn content_disposition_keeps_unicode_in_filename_star() {
        let value = content_disposition("Buch — Prüfung.pdf")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(value.contains("filename*=UTF-8''Buch%20%E2%80%94%20Pr%C3%BCfung.pdf"));
        // The ASCII fallback drops what it cannot spell safely
        let quoted = value
            .split("filename=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert!(quoted.is_ascii());
    }

    #[test]
    fn content_disposition_falls_back_when_nothing_safe_remains() {
        // Only control characters and quotes: no quoted filename at all
        let value = content_disposition("\r\n\"\\")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(value.starts_with("attachment; filename*=UTF-8''"));
        assert!(!value.contains("filename=\""));
        assert!(!value.contains('\r') && !value.contains('\n'));
    }
}
