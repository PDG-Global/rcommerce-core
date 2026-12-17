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

//! Import error types

use thiserror::Error;

/// Errors that can occur during import operations
#[derive(Error, Debug)]
pub enum ImportError {
    #[error("Platform not supported: {0}")]
    UnsupportedPlatform(String),

    #[error("File format not supported: {0}")]
    UnsupportedFormat(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Parse error: {0}")]
    Parse(String),

    #[error("API error: {0}")]
    Api(String),

    #[error("Database error: {0}")]
    Database(#[from] crate::Error),

    #[error("Validation error: {0}")]
    Validation(String),

    #[error("Configuration error: {0}")]
    Configuration(String),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("CSV error: {0}")]
    Csv(#[from] csv::Error),

    #[error("XML error: {0}")]
    Xml(String),

    #[error("Import cancelled by user")]
    Cancelled,

    #[error("Rate limit exceeded. Retry after: {0} seconds")]
    RateLimit(u64),

    #[error("Authentication failed: {0}")]
    Authentication(String),

    #[error("{entity_type} with identifier '{identifier}' already exists")]
    Duplicate {
        entity_type: String,
        identifier: String,
    },

    #[error("Import failed: {0}")]
    Other(String),
}

/// Result type for import operations
pub type ImportResult<T> = Result<T, ImportError>;
