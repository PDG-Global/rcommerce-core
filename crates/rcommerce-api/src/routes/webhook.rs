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

//! Webhook Management API Routes
//!
//! Provides endpoints for managing webhooks including:
//! - Creating, updating, and deleting webhooks
//! - Testing webhook deliveries
//! - Viewing delivery history
//!
//! Admin only: mounted behind admin_middleware under `/admin/webhooks`
//! (`/webhooks/{gateway_id}` receives payment provider webhooks).
//!
//! Test deliveries are SSRF-hardened: https only (http only when
//! `payment.test_mode`), the host is resolved here and every answer checked
//! against a refuse list, the connection is pinned to a checked address,
//! redirects are never followed, timeouts are short, the response is read
//! only up to a cap, and the response body is never stored or echoed.

use axum::{
    extract::{Path, Query, State},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use uuid::Uuid;

use crate::state::AppState;
use rcommerce_core::Error;

/// JSON body on success, the error's status and message otherwise
type JsonResult = Result<Json<serde_json::Value>, Error>;

/// Webhook response
#[derive(Debug, Serialize)]
pub struct WebhookResponse {
    pub id: String,
    pub name: String,
    pub url: String,
    pub events: Vec<String>,
    pub is_active: bool,
    pub last_triggered_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// Create webhook request
#[derive(Debug, Deserialize)]
pub struct CreateWebhookRequest {
    pub name: String,
    pub url: String,
    pub events: Vec<String>,
    pub secret: Option<String>,
}

/// Update webhook request
#[derive(Debug, Deserialize)]
pub struct UpdateWebhookRequest {
    pub name: Option<String>,
    pub url: Option<String>,
    pub events: Option<Vec<String>>,
    pub is_active: Option<bool>,
}

/// Test webhook request
#[derive(Debug, Deserialize)]
pub struct TestWebhookRequest {
    pub event_type: String,
    pub payload: Option<serde_json::Value>,
}

/// Webhook delivery response
#[derive(Debug, Serialize)]
pub struct WebhookDeliveryResponse {
    pub id: String,
    pub event_type: String,
    pub status: i32,
    pub delivered_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// List webhooks query params
#[derive(Debug, Deserialize)]
pub struct ListWebhooksQuery {
    pub is_active: Option<bool>,
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

/// List all webhooks
pub async fn list_webhooks(
    State(state): State<AppState>,
    Query(query): Query<ListWebhooksQuery>,
) -> Result<Json<Vec<WebhookResponse>>, Error> {
    let pool = state.db.pool();

    let page = query.page.unwrap_or(1).max(1);
    let per_page = query.per_page.unwrap_or(20).clamp(1, 100);
    let offset = (page - 1) * per_page;

    let rows = sqlx::query(
        "SELECT id, name, url, events, is_active, last_triggered_at, created_at FROM webhooks ORDER BY created_at DESC LIMIT $1 OFFSET $2"
    )
    .bind(per_page)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    let webhooks: Vec<WebhookResponse> = rows
        .iter()
        .map(|r| WebhookResponse {
            id: r
                .try_get::<Uuid, _>("id")
                .map(|id| id.to_string())
                .unwrap_or_default(),
            name: r.try_get("name").unwrap_or_default(),
            url: r.try_get("url").unwrap_or_default(),
            events: r.try_get::<Vec<String>, _>("events").unwrap_or_default(),
            is_active: r.try_get("is_active").unwrap_or(true),
            last_triggered_at: r.try_get("last_triggered_at").ok(),
            created_at: r.try_get("created_at").unwrap_or(Utc::now()),
        })
        .collect();

    Ok(Json(webhooks))
}

/// Get a single webhook
pub async fn get_webhook(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<WebhookResponse>, Error> {
    let pool = state.db.pool();

    let row = sqlx::query(
        "SELECT id, name, url, events, is_active, last_triggered_at, created_at FROM webhooks WHERE id = $1"
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::not_found("Webhook not found"))?;

    let webhook = WebhookResponse {
        id: row
            .try_get::<Uuid, _>("id")
            .map(|id| id.to_string())
            .unwrap_or_default(),
        name: row.try_get("name").unwrap_or_default(),
        url: row.try_get("url").unwrap_or_default(),
        events: row.try_get::<Vec<String>, _>("events").unwrap_or_default(),
        is_active: row.try_get("is_active").unwrap_or(true),
        last_triggered_at: row.try_get("last_triggered_at").ok(),
        created_at: row.try_get("created_at").unwrap_or(Utc::now()),
    };

    Ok(Json(webhook))
}

/// Create a new webhook
pub async fn create_webhook(
    State(state): State<AppState>,
    Json(request): Json<CreateWebhookRequest>,
) -> Result<Json<WebhookResponse>, Error> {
    let pool = state.db.pool();

    // Validate the URL with the same gate the test delivery uses, so a
    // future dispatcher cannot inherit an internal target from the DB.
    resolve_webhook_target(&request.url, state.payment_test_mode).await?;

    // Validate events
    if request.events.is_empty() {
        return Err(Error::validation("At least one event is required"));
    }

    // Generate secret if not provided
    let secret = request.secret.unwrap_or_else(|| {
        use rand::RngExt;
        let mut rng = rand::rng();
        let bytes: Vec<u8> = (0..32).map(|_| rng.random()).collect();
        hex::encode(bytes)
    });

    let id = Uuid::new_v4();

    let row = sqlx::query(
        r#"
        INSERT INTO webhooks (id, name, url, secret, events, is_active, created_at, updated_at)
        VALUES ($1, $2, $3, $4, $5, true, NOW(), NOW())
        RETURNING id, name, url, events, is_active, last_triggered_at, created_at
        "#,
    )
    .bind(id)
    .bind(&request.name)
    .bind(&request.url)
    .bind(&secret)
    .bind(&request.events)
    .fetch_one(pool)
    .await?;

    let webhook = WebhookResponse {
        id: row
            .try_get::<Uuid, _>("id")
            .map(|id| id.to_string())
            .unwrap_or_default(),
        name: row.try_get("name").unwrap_or_default(),
        url: row.try_get("url").unwrap_or_default(),
        events: row.try_get::<Vec<String>, _>("events").unwrap_or_default(),
        is_active: row.try_get("is_active").unwrap_or(true),
        last_triggered_at: row.try_get("last_triggered_at").ok(),
        created_at: row.try_get("created_at").unwrap_or(Utc::now()),
    };

    Ok(Json(webhook))
}

/// Update a webhook
pub async fn update_webhook(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<UpdateWebhookRequest>,
) -> Result<Json<WebhookResponse>, Error> {
    let pool = state.db.pool();

    // Build dynamic update - simplified version
    let mut updates = vec![];

    if let Some(name) = request.name {
        sqlx::query("UPDATE webhooks SET name = $1, updated_at = NOW() WHERE id = $2")
            .bind(&name)
            .bind(id)
            .execute(pool)
            .await?;
        updates.push("name");
    }

    if let Some(url) = request.url {
        // Same gate as create and test delivery: no internal target may be
        // stored for a future dispatcher.
        resolve_webhook_target(&url, state.payment_test_mode).await?;
        sqlx::query("UPDATE webhooks SET url = $1, updated_at = NOW() WHERE id = $2")
            .bind(&url)
            .bind(id)
            .execute(pool)
            .await?;
        updates.push("url");
    }

    if let Some(events) = request.events {
        if events.is_empty() {
            return Err(Error::validation("At least one event is required"));
        }
        sqlx::query("UPDATE webhooks SET events = $1, updated_at = NOW() WHERE id = $2")
            .bind(&events)
            .bind(id)
            .execute(pool)
            .await?;
        updates.push("events");
    }

    if let Some(is_active) = request.is_active {
        sqlx::query("UPDATE webhooks SET is_active = $1, updated_at = NOW() WHERE id = $2")
            .bind(is_active)
            .bind(id)
            .execute(pool)
            .await?;
        updates.push("is_active");
    }

    if updates.is_empty() {
        return Err(Error::validation("No fields to update"));
    }

    // Fetch updated webhook
    let row = sqlx::query(
        "SELECT id, name, url, events, is_active, last_triggered_at, created_at FROM webhooks WHERE id = $1"
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::not_found("Webhook not found"))?;

    let webhook = WebhookResponse {
        id: row
            .try_get::<Uuid, _>("id")
            .map(|id| id.to_string())
            .unwrap_or_default(),
        name: row.try_get("name").unwrap_or_default(),
        url: row.try_get("url").unwrap_or_default(),
        events: row.try_get::<Vec<String>, _>("events").unwrap_or_default(),
        is_active: row.try_get("is_active").unwrap_or(true),
        last_triggered_at: row.try_get("last_triggered_at").ok(),
        created_at: row.try_get("created_at").unwrap_or(Utc::now()),
    };

    Ok(Json(webhook))
}

/// Delete a webhook
pub async fn delete_webhook(State(state): State<AppState>, Path(id): Path<Uuid>) -> JsonResult {
    let pool = state.db.pool();

    let result = sqlx::query("DELETE FROM webhooks WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;

    if result.rows_affected() == 0 {
        return Err(Error::not_found("Webhook not found"));
    }

    Ok(Json(serde_json::json!({
        "success": true,
        "message": "Webhook deleted successfully"
    })))
}

/// Maximum bytes read from a test webhook response. The body is discarded:
/// it is never stored and never echoed to the caller.
const MAX_TEST_RESPONSE_BYTES: usize = 64 * 1024;

/// Whether an address is one a webhook must never reach: loopback, private,
/// link-local (including the 169.254.169.254 metadata address), CGNAT,
/// 240.0.0.0/4 (reserved, incl. broadcast), 192.0.0.0/24 (IETF assignments),
/// 198.18.0.0/15 (benchmarking), 192.88.99.0/24 (6to4 relay anycast), the
/// TEST-NET documentation ranges, ULA, deprecated site-local fec0::/10,
/// discard-only 100::/64, multicast, unspecified, and IPv4-mapped IPv6. The
/// whole 0.0.0.0/8 block
/// is refused with unspecified (it routes to loopback on some systems).
/// Transition mechanisms are judged by their embedded IPv4: IPv4-compatible
/// (deprecated), NAT64 64:ff9b::/96, 6to4 2002::/16, Teredo 2001::/32 (server
/// and de-obfuscated client address); the NAT64 local-use 64:ff9b:1::/48
/// block (variable embedding) and 2001:db8::/32 documentation are refused
/// outright.
fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => {
            // IPv4-mapped IPv6 (::ffff:a.b.c.d) is refused outright: it is
            // another spelling of an IPv4 target and must not slip past.
            if v6.to_ipv4_mapped().is_some() {
                return true;
            }
            let segments = v6.segments();
            let embedded = |hi: u16, lo: u16| {
                Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8)
            };
            // IPv4-compatible IPv6 (::a.b.c.d, deprecated): judge the
            // embedded IPv4 address (::1 and :: fall out as forbidden too).
            if segments[..6].iter().all(|&s| s == 0) {
                return is_forbidden_v4(embedded(segments[6], segments[7]));
            }
            // NAT64 well-known prefix 64:ff9b::/96: judge the embedded IPv4
            if segments[0] == 0x0064
                && segments[1] == 0xff9b
                && segments[2..6].iter().all(|&s| s == 0)
            {
                return is_forbidden_v4(embedded(segments[6], segments[7]));
            }
            // NAT64 local-use prefix 64:ff9b:1::/48: the embedding varies
            // with the prefix length, so refuse the whole local-use block
            if segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 0x0001 {
                return true;
            }
            // 6to4 2002::/16: the embedded IPv4 is the host's own address
            if segments[0] == 0x2002 {
                return is_forbidden_v4(embedded(segments[1], segments[2]));
            }
            // Teredo 2001::/32: the server IPv4 sits in bytes 4..8 and the
            // client IPv4 is obfuscated (XOR 0xFF) in the last 4 bytes;
            // judge both
            if segments[0] == 0x2001 && segments[1] == 0x0000 {
                let server = embedded(segments[2], segments[3]);
                let client =
                    Ipv4Addr::from(u32::from(embedded(segments[6], segments[7])) ^ 0xffff_ffff);
                return is_forbidden_v4(server) || is_forbidden_v4(client);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segments[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (segments[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (segments[0] & 0xffc0) == 0xfec0 // deprecated site-local fec0::/10
                || (segments[0] == 0x0100 && segments[1..4].iter().all(|&s| s == 0)) // discard-only 100::/64
                || (segments[0] == 0x2001 && segments[1] == 0x0db8) // docs 2001:db8::/32
        }
    }
}

/// The IPv4 refuse list (see `is_forbidden_ip`)
fn is_forbidden_v4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_multicast()
        || v4.is_unspecified()
        || octets[0] == 0 // 0.0.0.0/8 "this network"
        || (octets[0] == 100 && (octets[1] & 0xc0) == 64) // CGNAT 100.64.0.0/10
        || octets[0] >= 240 // 240.0.0.0/4 reserved, incl. 255.255.255.255
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0) // 192.0.0.0/24 IETF
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)) // 198.18.0.0/15 benchmark
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 2) // TEST-NET-1
        || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100) // TEST-NET-2
        || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113) // TEST-NET-3
        || (octets[0] == 192 && octets[1] == 88 && octets[2] == 99) // 6to4 relay anycast 192.88.99.0/24
}

/// Parse and check a webhook URL before any connection is made: https only
/// (http only when `payment.test_mode` is on), the host resolved here, and
/// every resolved address checked. Returns the host and the checked address
/// to pin the connection to, so a second DNS answer cannot swap the target
/// (DNS rebinding).
///
/// There is no real webhook-delivery engine yet (the notification
/// `WebhookChannel` is a stub and nothing consumes the `webhooks` table for
/// delivery). Any future delivery path MUST reuse this gate and the
/// `test_delivery_client` policy: checked-IP connect, no redirects, short
/// timeouts, capped read, no body echo.
async fn resolve_webhook_target(
    url: &str,
    allow_http: bool,
) -> Result<(String, SocketAddr), Error> {
    let parsed = reqwest::Url::parse(url).map_err(|_| Error::validation("Invalid webhook URL"))?;
    let scheme = parsed.scheme();
    if scheme != "https" && !(allow_http && scheme == "http") {
        return Err(Error::validation("Webhook URL must use https"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| Error::validation("Webhook URL has no host"))?
        .to_string();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| Error::validation("Webhook URL has no port"))?;

    // IP literals are checked directly and pinned: host_str() keeps the
    // brackets on IPv6, which would fail resolution and refuse the address
    // on the wrong branch. Only domain names go through DNS.
    let addresses: Vec<SocketAddr> = match parsed.host() {
        Some(url::Host::Ipv4(v4)) => vec![SocketAddr::new(IpAddr::V4(v4), port)],
        Some(url::Host::Ipv6(v6)) => vec![SocketAddr::new(IpAddr::V6(v6), port)],
        _ => tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|_| Error::validation("Webhook host does not resolve"))?
            .collect(),
    };
    if addresses.is_empty() {
        return Err(Error::validation("Webhook host does not resolve"));
    }
    if addresses.iter().any(|addr| is_forbidden_ip(addr.ip())) {
        return Err(Error::validation(
            "Webhook URL points to a forbidden address",
        ));
    }
    Ok((host, addresses[0]))
}

/// The hardened client for test deliveries: no redirects, short timeouts,
/// no proxy (a proxy would bypass the address pin), and the host pinned to
/// the address that was checked.
fn test_delivery_client(host: &str, target: SocketAddr) -> Result<reqwest::Client, Error> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .no_proxy()
        .resolve(host, target)
        .build()
        .map_err(|e| Error::internal(format!("Failed to build webhook client: {e}")))
}

/// Read at most `cap` bytes of the response (plus the overshoot of the last
/// chunk) and discard them: the body is never stored or echoed, and a huge
/// response cannot exhaust memory.
async fn drain_capped(response: &mut reqwest::Response, cap: usize) -> usize {
    let mut received = 0usize;
    while received < cap {
        match response.chunk().await {
            Ok(Some(chunk)) => received += chunk.len(),
            _ => break,
        }
    }
    received
}

/// The client answer for a test delivery: status and latency only — the
/// response body is never echoed.
fn test_result_json(status: u16, duration_ms: i64) -> serde_json::Value {
    let success = (200..300).contains(&status);
    serde_json::json!({
        "success": success,
        "status_code": status,
        "duration_ms": duration_ms,
        "message": if success {
            "Webhook test successful"
        } else {
            "Webhook returned non-success status"
        },
    })
}

/// Test a webhook
pub async fn test_webhook(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<TestWebhookRequest>,
) -> JsonResult {
    let pool = state.db.pool();

    // Get webhook details
    let row =
        sqlx::query("SELECT url, secret, events FROM webhooks WHERE id = $1 AND is_active = true")
            .bind(id)
            .fetch_optional(pool)
            .await?
            .ok_or_else(|| Error::not_found("Webhook not found"))?;

    let url: String = row.try_get("url")?;
    let secret: String = row.try_get("secret")?;
    let events: Vec<String> = row.try_get("events")?;

    // Verify event type is in webhook's events
    if !events.contains(&request.event_type) {
        return Err(Error::validation(
            "Event type is not subscribed for this webhook",
        ));
    }

    // Build test payload
    let payload = request.payload.unwrap_or_else(|| {
        serde_json::json!({
            "event": request.event_type,
            "test": true,
            "timestamp": Utc::now().to_rfc3339(),
            "data": {
                "message": "This is a test webhook delivery"
            }
        })
    });

    // Sign payload
    let signature = sign_payload(&payload, &secret);

    // SSRF gate: scheme and resolved-address checks before any connection,
    // then connect only to the checked address.
    let (host, target) = resolve_webhook_target(&url, state.payment_test_mode).await?;
    let client = test_delivery_client(&host, target)?;
    let start = std::time::Instant::now();

    let response = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("X-Webhook-Signature", signature)
        .header("X-Webhook-Test", "true")
        .json(&payload)
        .send()
        .await;

    let duration_ms = start.elapsed().as_millis() as i64;

    match response {
        Ok(mut resp) => {
            let status = resp.status().as_u16();
            // Read a bounded amount and discard it; the body is never
            // stored or returned.
            drain_capped(&mut resp, MAX_TEST_RESPONSE_BYTES).await;

            // Record delivery (status only, no response body)
            let _ = sqlx::query(
                r#"
                INSERT INTO webhook_deliveries (id, webhook_id, event_type, payload, response_status, delivered_at, created_at)
                VALUES ($1, $2, $3, $4, $5, NOW(), NOW())
                "#
            )
            .bind(Uuid::new_v4())
            .bind(id)
            .bind(&request.event_type)
            .bind(&payload)
            .bind(status as i32)
            .execute(pool)
            .await;

            // Update last_triggered_at
            let _ = sqlx::query("UPDATE webhooks SET last_triggered_at = NOW() WHERE id = $1")
                .bind(id)
                .execute(pool)
                .await;

            Ok(Json(test_result_json(status, duration_ms)))
        }
        Err(e) => {
            // Record failed delivery (the error text stays in the database;
            // the client gets a generic server-failure answer)
            let _ = sqlx::query(
                r#"
                INSERT INTO webhook_deliveries (id, webhook_id, event_type, payload, error_message, created_at)
                VALUES ($1, $2, $3, $4, $5, NOW())
                "#
            )
            .bind(Uuid::new_v4())
            .bind(id)
            .bind(&request.event_type)
            .bind(&payload)
            .bind(e.to_string())
            .execute(pool)
            .await;

            Err(Error::network(format!("Webhook test delivery failed: {e}")))
        }
    }
}

/// Get webhook delivery history
pub async fn get_webhook_deliveries(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Query(query): Query<ListWebhooksQuery>,
) -> Result<Json<Vec<WebhookDeliveryResponse>>, Error> {
    let pool = state.db.pool();

    let page = query.page.unwrap_or(1).max(1);
    let per_page = query.per_page.unwrap_or(20).clamp(1, 100);
    let offset = (page - 1) * per_page;

    let rows = sqlx::query(
        r#"
        SELECT id, event_type, response_status, delivered_at, created_at
        FROM webhook_deliveries
        WHERE webhook_id = $1
        ORDER BY created_at DESC
        LIMIT $2 OFFSET $3
        "#,
    )
    .bind(id)
    .bind(per_page)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    let deliveries: Vec<WebhookDeliveryResponse> = rows
        .iter()
        .map(|r| WebhookDeliveryResponse {
            id: r
                .try_get::<Uuid, _>("id")
                .map(|id| id.to_string())
                .unwrap_or_default(),
            event_type: r.try_get("event_type").unwrap_or_default(),
            status: r.try_get::<i32, _>("response_status").unwrap_or(0),
            delivered_at: r.try_get("delivered_at").ok(),
            created_at: r.try_get("created_at").unwrap_or(Utc::now()),
        })
        .collect();

    Ok(Json(deliveries))
}

/// Sign webhook payload with HMAC-SHA256
fn sign_payload(payload: &serde_json::Value, secret: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    type HmacSha256 = Hmac<Sha256>;

    let payload_str = payload.to_string();
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC can take key of any size");
    mac.update(payload_str.as_bytes());
    let result = mac.finalize();
    format!("sha256={}", hex::encode(result.into_bytes()))
}

/// Create webhook router (admin only; mounted behind admin_middleware)
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/webhooks", get(list_webhooks).post(create_webhook))
        .route(
            "/admin/webhooks/{id}",
            get(get_webhook).put(update_webhook).delete(delete_webhook),
        )
        .route("/admin/webhooks/{id}/test", post(test_webhook))
        .route(
            "/admin/webhooks/{id}/deliveries",
            get(get_webhook_deliveries),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Every refused range, and public addresses just outside the refused
    /// ranges, so an over-broad refuse list fails too.
    #[test]
    fn forbidden_ip_ranges() {
        let forbidden = [
            "127.0.0.1",
            "127.5.5.5",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "169.254.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.1",
            "239.1.1.1",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:8.8.8.8",
            "::127.0.0.1",
            "::10.0.0.1",
            // Reserved / IETF / benchmarking / documentation
            "240.0.0.1",
            "255.255.255.255",
            "192.0.0.1",
            "198.18.0.1",
            "198.19.255.255",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "2001:db8::1",
            // NAT64: well-known /96 judged by the embedded IPv4, local-use
            // /48 refused outright
            "64:ff9b::7f00:1",
            "64:ff9b::a00:1",
            "64:ff9b:1::1",
            // 6to4: judged by the embedded IPv4
            "2002:7f00:1::",
            "2002:a00:1::",
            // Teredo: server IPv4, and the de-obfuscated client IPv4
            "2001:0:7f00:1::1",
            "2001:0:808:808:0:0:80ff:fffe",
            // Deprecated site-local, discard-only, 6to4 relay anycast
            "fec0::1",
            "feff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "100::1",
            "192.88.99.1",
        ];
        for ip in forbidden {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(is_forbidden_ip(parsed), "{ip} must be refused");
        }
        let allowed = [
            "8.8.8.8",
            "1.1.1.1",
            "11.0.0.1",
            "172.32.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "169.253.1.1",
            "169.255.1.1",
            "223.255.255.255",
            "2606:4700::1111",
            "fbff::1",
            // Just outside the reserved / IETF / benchmark / doc blocks
            "192.0.1.1",
            "192.0.3.1",
            "198.17.255.255",
            "198.20.0.1",
            "198.51.101.1",
            "203.0.114.1",
            // Transition mechanisms embedding a PUBLIC IPv4 are fine
            "64:ff9b::808:808",
            "2002:808:808::",
            "2001:0:808:808:0:0:fefd:fcfb",
            // Just outside discard-only 100::/64 and the 6to4 relay block
            "100:0:0:1::1",
            "192.88.98.255",
            "192.88.100.1",
        ];
        for ip in allowed {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(!is_forbidden_ip(parsed), "{ip} must be allowed");
        }
    }

    /// https only in production; http allowed only in test mode; forbidden
    /// addresses refused under both schemes. IP literals need no DNS.
    #[tokio::test]
    async fn webhook_url_scheme_and_address_gate() {
        // Production mode: http refused before any resolution
        assert!(resolve_webhook_target("http://example.com/", false)
            .await
            .is_err());
        // ...even to a public address (IP literal: no DNS involved)
        assert!(resolve_webhook_target("http://8.8.8.8/", false)
            .await
            .is_err());
        // Other schemes refused in both modes
        assert!(resolve_webhook_target("ftp://example.com/", true)
            .await
            .is_err());
        assert!(resolve_webhook_target("not a url", false).await.is_err());
        // https to a public address is fine in production (no connection)
        assert!(resolve_webhook_target("https://8.8.8.8/", false)
            .await
            .is_ok());
        // Test mode allows http to a public address...
        assert!(resolve_webhook_target("http://8.8.8.8/", true)
            .await
            .is_ok());
        // ...but never to a forbidden one, under either scheme
        assert!(resolve_webhook_target("http://127.0.0.1:8080/", true)
            .await
            .is_err());
        assert!(resolve_webhook_target("https://127.0.0.1/", false)
            .await
            .is_err());
        assert!(resolve_webhook_target("https://[::1]/", false)
            .await
            .is_err());
        // IPv6 literals reach the ADDRESS gate, not the resolver: the
        // bracketed host_str used to fail lookup and refuse on the wrong
        // branch. The refusal must name the forbidden address...
        let err = resolve_webhook_target("https://[::1]/", false)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, Error::Validation(m) if m.contains("forbidden address")),
            "{err}"
        );
        // ...and a PUBLIC IPv6 literal is checked directly and pinned
        let (host, addr) = resolve_webhook_target("https://[2606:4700::1111]/", false)
            .await
            .expect("public IPv6 literal must pass");
        assert_eq!(addr.ip().to_string(), "2606:4700::1111");
        assert_eq!(host, "[2606:4700::1111]");
        assert!(resolve_webhook_target("https://169.254.169.254/", true)
            .await
            .is_err());
        // A hostname that resolves to loopback is refused too
        assert!(resolve_webhook_target("https://localhost/", false)
            .await
            .is_err());
    }

    /// A local server that answers each request with a 302 to an internal
    /// address, counting the requests it sees.
    async fn redirecting_server() -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                // Read the request head, then answer 302 to an internal target
                let mut buf = [0u8; 4096];
                let mut head = Vec::new();
                loop {
                    let Ok(n) = socket.read(&mut buf).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    head.extend_from_slice(&buf[..n]);
                    if head.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/internal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let _ = socket.shutdown().await;
            }
        });
        (addr, count, handle)
    }

    /// The test client never follows redirects: a 302 to an internal address
    /// is surfaced as a 302 answer, and the internal target is never hit.
    #[tokio::test]
    async fn test_client_does_not_follow_redirects() {
        let (addr, count, server) = redirecting_server().await;
        let client = test_delivery_client("127.0.0.1", addr).unwrap();
        let response = client
            .post(format!("http://{addr}/hook"))
            .body("{}")
            .send()
            .await
            .expect("the 302 itself must be returned, not followed");
        assert_eq!(response.status().as_u16(), 302);
        assert_eq!(
            response.headers().get("location").unwrap(),
            "http://127.0.0.1:9/internal"
        );
        assert_eq!(count.load(Ordering::SeqCst), 1, "exactly one request");
        server.abort();
    }

    /// A local server with a fixed-size body, for the capped-read test.
    async fn body_server(body_len: usize) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 4096];
            let mut head = Vec::new();
            loop {
                let Ok(n) = socket.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                head.extend_from_slice(&buf[..n]);
                if head.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
            );
            if socket.write_all(header.as_bytes()).await.is_err() {
                return;
            }
            let chunk = vec![b'x'; 16 * 1024];
            let mut sent = 0usize;
            while sent < body_len {
                let take = (body_len - sent).min(chunk.len());
                // The reader may stop at its cap and close: that is fine.
                if socket.write_all(&chunk[..take]).await.is_err() {
                    return;
                }
                sent += take;
            }
            let _ = socket.shutdown().await;
        });
        (addr, handle)
    }

    /// The capped read stops at the cap on a huge body and reads a small
    /// body completely; nothing is kept.
    #[tokio::test]
    async fn drain_capped_stops_at_the_cap() {
        const TOTAL: usize = 200 * 1024;
        let (addr, server) = body_server(TOTAL).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut response = client.get(format!("http://{addr}/")).send().await.unwrap();
        let received = drain_capped(&mut response, MAX_TEST_RESPONSE_BYTES).await;
        assert!(
            received >= MAX_TEST_RESPONSE_BYTES && received < TOTAL,
            "read {received} bytes: must stop at the cap, not drain {TOTAL}"
        );
        server.abort();

        let (addr, server) = body_server(10).await;
        let mut response = client.get(format!("http://{addr}/")).send().await.unwrap();
        let received = drain_capped(&mut response, MAX_TEST_RESPONSE_BYTES).await;
        assert_eq!(received, 10, "a small body is read completely");
        server.abort();
    }

    /// The test answer carries status and latency only — never a body.
    #[test]
    fn test_answer_never_echoes_a_body() {
        for status in [200u16, 204, 299, 302, 404, 500] {
            let json = test_result_json(status, 12);
            let object = json.as_object().unwrap();
            let mut keys: Vec<&str> = object.keys().map(|k| k.as_str()).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                ["duration_ms", "message", "status_code", "success"],
                "no extra fields (a response body must never be echoed)"
            );
            assert_eq!(json["status_code"], status);
            assert_eq!(json["success"], (200..300).contains(&status));
        }
    }
}
