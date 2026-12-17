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

//! WooCommerce Shipment Tracking API
//!
//! Compatible with the WooCommerce Shipment Tracking plugin:
//! https://woocommerce.com/document/shipment-tracking/shipment-tracking-rest-api/
//!
//! POST   /wp-json/wc/v3/orders/{order_id}/shipment-trackings
//! GET    /wp-json/wc/v3/orders/{order_id}/shipment-trackings
//! PUT    /wp-json/wc/v3/orders/{order_id}/shipment-trackings/{id}

use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde::{Deserialize, Serialize};

use crate::middleware::api_key_auth::ApiKeyAuth;
use crate::state::AppState;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct ShipmentTracking {
    pub id: uuid::Uuid,
    pub order_id: i64,
    pub tracking_number: String,
    pub tracking_provider: Option<String>,
    pub tracking_link: Option<String>,
    pub date_shipped: Option<chrono::DateTime<chrono::Utc>>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Deserialize)]
pub struct CreateTrackingRequest {
    pub tracking_number: String,
    pub tracking_provider: Option<String>,
    pub tracking_link: Option<String>,
    pub date_shipped: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateTrackingRequest {
    pub tracking_number: Option<String>,
    pub tracking_provider: Option<String>,
    pub tracking_link: Option<String>,
}

impl ShipmentTracking {
    fn to_wc_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id.to_string(),
            "tracking_number": self.tracking_number,
            "tracking_provider": self.tracking_provider.as_deref().unwrap_or(""),
            "tracking_link": self.tracking_link.as_deref().unwrap_or(""),
            "date_shipped": self.date_shipped.map(|d| d.to_rfc3339()),
            "date_shipped_gmt": self.date_shipped.map(|d| d.to_rfc3339().replace("+00:00", "Z")),
        })
    }
}

/// POST /wp-json/wc/v3/orders/:order_id/shipment-trackings
pub async fn create_tracking(
    State(state): State<AppState>,
    Extension(auth): Extension<ApiKeyAuth>,
    Path(order_id): Path<String>,
    Json(body): Json<CreateTrackingRequest>,
) -> Response {
    if let Some(refusal) = super::require_order_write(&auth) {
        return refusal;
    }
    let order_id_int: i64 = match order_id.parse() {
        Ok(n) => n,
        Err(_) => {
            return super::super::woocommerce_error(
                400,
                "woocommerce_rest_invalid_id",
                "Invalid order ID.",
            )
        }
    };

    // Resolve the WC integer id to the order up front: pushing tracking
    // ships the order and emails the customer, so the same payment gate as
    // the status write applies — an unpaid order must never be marked
    // shipped through this route either.
    let (order_uuid, payment_status): (uuid::Uuid, String) = match sqlx::query_as(
        // abs(): map_order exposes unsigned_abs(i64); high-bit UUIDs
        // produce negative bit(64)::bigint values
        r#"SELECT id, payment_status::text FROM orders
           WHERE abs(('x' || encode(substring(uuid_send(id) from 1 for 8), 'hex'))::bit(64)::bigint) = $1"#,
    )
    .bind(order_id_int)
    .fetch_optional(state.db.pool())
    .await
    {
        Ok(Some(row)) => row,
        // An id that matches no order is a 404, not a tracking row on
        // nothing; a database error is a 500. Neither writes anything.
        Ok(None) => {
            return super::super::woocommerce_error(
                404,
                "woocommerce_rest_invalid_id",
                "Invalid ID.",
            )
        }
        Err(e) => {
            tracing::error!("[WC] Tracking order lookup failed: {}", e);
            return super::super::woocommerce_error(
                500,
                "internal_server_error",
                "Failed to load order.",
            )
        }
    };

    if payment_status != "paid" {
        return super::super::woocommerce_error(
            400,
            "woocommerce_rest_invalid_status",
            "An unpaid order cannot be shipped.",
        );
    }

    let tracking_id = uuid::Uuid::new_v4();
    let date_shipped = body
        .date_shipped
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));

    // One transaction: the tracking row, the shipped transition, and ending
    // the committed reservations' claim on stock. A refund after this cannot
    // restock goods that already shipped — mirroring persist_manual_fulfillment.
    // The Woo/ERP tracking path used to mark orders shipped WITHOUT ending the
    // claim; that left reserved stock high for goods that already shipped.
    let mut tx = match state.db.pool().begin().await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!("[WC] Tracking begin failed: {}", e);
            return super::super::woocommerce_error(
                500,
                "internal_server_error",
                "Failed to create tracking.",
            );
        }
    };

    let record = match sqlx::query_as::<_, ShipmentTracking>(
        r#"INSERT INTO shipment_tracking (id, order_id, tracking_number, tracking_provider, tracking_link, date_shipped)
           VALUES ($1, $2, $3, $4, $5, $6) RETURNING *"#,
    )
    .bind(tracking_id)
    .bind(order_id_int)
    .bind(&body.tracking_number)
    .bind(&body.tracking_provider)
    .bind(&body.tracking_link)
    .bind(date_shipped)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(record) => record,
        Err(e) => {
            tracing::error!("[WC] Failed to create tracking: {}", e);
            return super::super::woocommerce_error(
                500,
                "internal_server_error",
                "Failed to create tracking.",
            );
        }
    };

    tracing::info!(
        "[WC] Tracking created for order {}: {}",
        order_id,
        body.tracking_number
    );

    // Mark shipped only from pending/processing: a repeat push (or a tracking
    // added after the order already shipped through the status route) does not
    // re-transition, so it neither re-emails nor re-fulfils.
    let updated = sqlx::query(
        "UPDATE orders SET fulfillment_status = 'shipped', updated_at = NOW() \
         WHERE id = $1 AND fulfillment_status IN ('pending', 'processing')",
    )
    .bind(order_uuid)
    .execute(&mut *tx)
    .await;
    let transitioned = match updated {
        Ok(r) => r.rows_affected() > 0,
        Err(e) => {
            tracing::error!("[WC] Failed to mark order {} shipped: {}", order_uuid, e);
            return super::super::woocommerce_error(
                500,
                "internal_server_error",
                "Failed to create tracking.",
            );
        }
    };

    // On the real transition into shipped, end the committed reservations'
    // claim in this same transaction. fulfill_reservation_on is guarded on
    // committed + FOR UPDATE so it fires once. A partly-shipped order never
    // reaches here: the UPDATE only matches pending/processing.
    if transitioned {
        let reservations = sqlx::query_as::<_, rcommerce_core::inventory::StockReservation>(
            "SELECT * FROM stock_reservations WHERE order_id = $1 AND status = 'committed' ORDER BY product_id, variant_id, location_id, id",
        )
        .bind(order_uuid)
        .fetch_all(&mut *tx)
        .await;
        let reservations = match reservations {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("[WC] Tracking read reservations: {}", e);
                return super::super::woocommerce_error(
                    500,
                    "internal_server_error",
                    "Failed to create tracking.",
                );
            }
        };
        for reservation in reservations {
            if let Err(e) = state
                .inventory_service
                .fulfill_reservation_on(reservation.id, reservation.quantity, &mut tx)
                .await
            {
                tracing::error!("[WC] Tracking fulfil reservation: {}", e);
                return super::super::woocommerce_error(
                    500,
                    "internal_server_error",
                    "Failed to create tracking.",
                );
            }
        }
    }

    if let Err(e) = tx.commit().await {
        tracing::error!("[WC] Tracking commit failed: {}", e);
        return super::super::woocommerce_error(
            500,
            "internal_server_error",
            "Failed to create tracking.",
        );
    }

    // Email only on the real transition, AFTER commit: a rolled-back shipment
    // must not email the customer.
    if transitioned {
        crate::routes::email_helpers::send_order_shipped_email(
            &state,
            order_uuid,
            &body.tracking_number,
            body.tracking_provider.as_deref(),
            body.tracking_link.as_deref(),
        )
        .await;
    }

    Json(record.to_wc_json()).into_response()
}

/// GET /wp-json/wc/v3/orders/:order_id/shipment-trackings
pub async fn list_trackings(
    State(state): State<AppState>,
    Extension(auth): Extension<ApiKeyAuth>,
    Path(order_id): Path<String>,
) -> Response {
    if let Some(refusal) = super::require_read(&auth, rcommerce_core::services::Resource::Orders) {
        return refusal.into_response();
    }
    let order_id_int: i64 = match order_id.parse() {
        Ok(n) => n,
        Err(_) => {
            return super::super::woocommerce_error(
                400,
                "woocommerce_rest_invalid_id",
                "Invalid order ID.",
            )
        }
    };

    match sqlx::query_as::<_, ShipmentTracking>(
        "SELECT * FROM shipment_tracking WHERE order_id = $1 ORDER BY created_at DESC",
    )
    .bind(order_id_int)
    .fetch_all(state.db.pool())
    .await
    {
        Ok(records) => {
            let json: Vec<_> = records.iter().map(|r| r.to_wc_json()).collect();
            Json(json).into_response()
        }
        Err(e) => {
            tracing::error!("[WC] Failed to list trackings: {}", e);
            super::super::woocommerce_error(
                500,
                "internal_server_error",
                "Failed to list trackings.",
            )
        }
    }
}

/// PUT /wp-json/wc/v3/orders/:order_id/shipment-trackings/:id
pub async fn update_tracking(
    State(state): State<AppState>,
    Extension(auth): Extension<ApiKeyAuth>,
    Path((order_id, tracking_id)): Path<(String, String)>,
    Json(body): Json<UpdateTrackingRequest>,
) -> Response {
    if let Some(refusal) = super::require_order_write(&auth) {
        return refusal;
    }
    let tracking_uuid = match uuid::Uuid::parse_str(&tracking_id) {
        Ok(u) => u,
        Err(_) => {
            return super::super::woocommerce_error(
                400,
                "woocommerce_rest_invalid_id",
                "Invalid tracking ID.",
            )
        }
    };

    let order_id_int: i64 = match order_id.parse() {
        Ok(n) => n,
        Err(_) => {
            return super::super::woocommerce_error(
                400,
                "woocommerce_rest_invalid_id",
                "Invalid order ID.",
            )
        }
    };

    // Fetch existing
    let existing = match sqlx::query_as::<_, ShipmentTracking>(
        "SELECT * FROM shipment_tracking WHERE id = $1 AND order_id = $2",
    )
    .bind(tracking_uuid)
    .bind(order_id_int)
    .fetch_optional(state.db.pool())
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("[WC] Failed to fetch tracking: {}", e);
            return super::super::woocommerce_error(
                500,
                "internal_server_error",
                "Failed to fetch tracking.",
            );
        }
    };

    let mut record = match existing {
        Some(r) => r,
        None => {
            return super::super::woocommerce_error(
                404,
                "woocommerce_rest_invalid_id",
                "Tracking not found.",
            )
        }
    };

    // Apply updates
    if let Some(tn) = body.tracking_number {
        record.tracking_number = tn;
    }
    if let Some(tp) = body.tracking_provider {
        record.tracking_provider = Some(tp);
    }
    if let Some(tl) = body.tracking_link {
        record.tracking_link = Some(tl);
    }

    match sqlx::query(
        "UPDATE shipment_tracking SET tracking_number=$1, tracking_provider=$2, tracking_link=$3, updated_at=NOW() WHERE id=$4",
    )
    .bind(&record.tracking_number)
    .bind(&record.tracking_provider)
    .bind(&record.tracking_link)
    .bind(tracking_uuid)
    .execute(state.db.pool())
    .await
    {
        Ok(_) => {
            tracing::info!("[WC] Tracking {} updated for order {}", tracking_id, order_id);
            Json(record.to_wc_json()).into_response()
        }
        Err(e) => {
            tracing::error!("[WC] Failed to update tracking: {}", e);
            super::super::woocommerce_error(500, "internal_server_error", "Failed to update tracking.")
        }
    }
}
