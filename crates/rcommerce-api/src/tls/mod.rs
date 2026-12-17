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

pub mod config;

#[cfg(feature = "letsencrypt")]
pub mod letsencrypt;

use axum::{
    http::{Request, StatusCode},
    middleware::Next,
    response::Response,
};

// Re-export only the types that don't conflict with rcommerce_core
pub use config::{HstsConfig, TlsVersion};

#[cfg(feature = "letsencrypt")]
pub use letsencrypt::{CertificateInfo, LetsEncryptManager};

// Use core TlsConfig for consistency
pub use rcommerce_core::config::TlsConfig;

/// Security headers middleware
///
/// This middleware adds security headers including HSTS when TLS is enabled.
/// The TlsConfig should be passed via request extensions.
pub async fn security_headers_middleware(
    request: Request<axum::body::Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let tls_config = request.extensions().get::<TlsConfig>().cloned();
    let mut response = next.run(request).await;

    // Add security headers
    if let Some(tls_config) = tls_config {
        add_security_headers(&mut response, &tls_config);
    }

    Ok(response)
}

fn add_security_headers(response: &mut Response, tls_config: &TlsConfig) {
    let headers = response.headers_mut();

    // HSTS Header
    if let Some(hsts_config) = &tls_config.hsts {
        if hsts_config.enabled {
            headers.insert(
                "strict-transport-security",
                hsts_config.header_value().parse().unwrap(),
            );
        }
    }

    // Security headers
    headers.insert("x-frame-options", "DENY".parse().unwrap());
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    headers.insert(
        "referrer-policy",
        "strict-origin-when-cross-origin".parse().unwrap(),
    );
    headers.insert("x-xss-protection", "1; mode=block".parse().unwrap());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tls_version_ordering() {
        assert!(TlsVersion::Tls1_3 > TlsVersion::Tls1_2);
        assert_eq!(TlsVersion::Tls1_3, TlsVersion::Tls1_3);
    }
}
