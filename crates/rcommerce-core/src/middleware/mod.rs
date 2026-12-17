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

//! Middleware components for request processing
//!
//! This module contains Axum middleware for cross-cutting concerns
//! like rate limiting, authentication, logging, and security.

pub mod rate_limit;

// Re-export commonly used middleware types
pub use rate_limit::{
    check_for_api_key, rate_limit_middleware, RateLimitConfig, RateLimitError, RateLimitStats,
    RateLimiter,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_middleware_modules_exist() {
        // This test ensures middleware modules compile
        let _config = RateLimitConfig::default();
        assert!(_config.enabled);
    }
}
