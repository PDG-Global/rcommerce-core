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

//! WooCommerce-compatible system status endpoint.
//!
//! GET /wp-json/wc/v3/system_status

use axum::{
    extract::State,
    response::{IntoResponse, Response},
    Extension, Json,
};

use crate::middleware::api_key_auth::ApiKeyAuth;
use crate::state::AppState;

/// GET /wp-json/wc/v3/system_status
pub async fn system_status(
    State(state): State<AppState>,
    Extension(auth): Extension<ApiKeyAuth>,
) -> Response {
    // Environment details are operator-only
    if !auth.is_admin() {
        return super::super::woocommerce_error(
            403,
            "woocommerce_rest_forbidden",
            "Sorry, you are not allowed to view this resource.",
        );
    }
    let site_url = state.branding.site_url.clone();
    let status = serde_json::json!({
        "environment": {
            "home_url": site_url,
            "site_url": site_url,
            "version": env!("CARGO_PKG_VERSION"),
            "wp_version": "rcommerce-compat",
            "wp_multisite": false,
            "wp_memory_limit": -1,
            "wp_debug_mode": false,
            "wp_cron": true,
            "language": "en_US",
            "external_object_cache": false,
            "php_version": "N/A",
            "server_info": "rCommerce Rust API",
            "max_upload_size": 52428800,
            "mysql_version": "PostgreSQL",
            "permalink_structure": "/%postname%/",
            "woocommerce_version": "9.9.0",
            "log_directory": "/var/log/rcommerce",
            "log_file": "rcommerce.log",
        },
        "settings": {
            "api_enabled": true,
            "force_ssl": true,
            "currency": "USD",
            "currency_position": "left",
            "thousand_separator": ",",
            "decimal_separator": ".",
            "number_of_decimals": 2,
            "tax_enabled": true,
            "weight_unit": "lbs",
            "dimension_unit": "in",
            "coupons_enabled": true,
            "stock_management": true,
            "woocommerce_cart_page_id": 0,
            "woocommerce_checkout_page_id": 0,
            "woocommerce_myaccount_page_id": 0,
            "woocommerce_shop_page_id": 0,
        },
        "pages": [],
        "post_type_counts": [],
        "active_plugins": [
            "rcommerce-woocommerce-compat/1.0.0",
        ],
        "theme": {
            "name": "rCommerce Storefront",
            "version": "1.0.0",
            "author_url": "https://rcommerce.app",
        },
    });

    Json(status).into_response()
}
