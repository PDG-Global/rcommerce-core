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

//! Newsletter subscription routes
//!
//! - POST /api/v1/newsletter/subscribe (public)

use axum::{extract::State, routing::post, Json, Router};

use crate::state::AppState;
use rcommerce_core::models::SubscribeNewsletterRequest;
use rcommerce_core::repository::{Database, PostgresNewsletterRepository};
use rcommerce_core::services::NewsletterService;
use rcommerce_core::Error;

/// POST /api/v1/newsletter/subscribe - Subscribe an email to the newsletter
///
/// Idempotent: subscribing an existing active subscriber still returns 200.
pub async fn subscribe(
    State(state): State<AppState>,
    Json(mut request): Json<SubscribeNewsletterRequest>,
) -> Result<Json<serde_json::Value>, Error> {
    // Normalize before validation so padded input ("  a@b.com  ") is accepted
    request.email = request.email.trim().to_string();

    use validator::Validate;
    request
        .validate()
        .map_err(|e| Error::validation(format!("Invalid email: {}", e)))?;
    state.disposable_email.check(&request.email)?;

    let service = NewsletterService::new(PostgresNewsletterRepository::new(Database::new(
        state.db.pool().clone(),
    )));

    service.subscribe(&request.email).await?;

    Ok(Json(serde_json::json!({ "success": true })))
}

/// Router for newsletter routes (public)
pub fn router() -> Router<AppState> {
    Router::new().route("/newsletter/subscribe", post(subscribe))
}
