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

//! Magento importer implementation (stub)

use crate::import::{
    error::{ImportError, ImportResult},
    types::{ImportConfig, ImportProgress, ImportStats},
    PlatformImporter,
};
use async_trait::async_trait;

/// Magento API client and importer
pub struct MagentoImporter;

impl MagentoImporter {
    pub fn new() -> Self {
        Self
    }
}

impl Default for MagentoImporter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PlatformImporter for MagentoImporter {
    fn platform(&self) -> &'static str {
        "magento"
    }

    async fn import_products(
        &self,
        _config: &ImportConfig,
        _progress: &(dyn Fn(ImportProgress) + Send + Sync),
    ) -> ImportResult<ImportStats> {
        Err(ImportError::Other(
            "Magento importer not yet implemented. Use CSV/JSON export instead.".to_string(),
        ))
    }

    async fn import_customers(
        &self,
        _config: &ImportConfig,
        _progress: &(dyn Fn(ImportProgress) + Send + Sync),
    ) -> ImportResult<ImportStats> {
        Err(ImportError::Other(
            "Magento importer not yet implemented. Use CSV/JSON export instead.".to_string(),
        ))
    }

    async fn import_orders(
        &self,
        _config: &ImportConfig,
        _progress: &(dyn Fn(ImportProgress) + Send + Sync),
    ) -> ImportResult<ImportStats> {
        Err(ImportError::Other(
            "Magento importer not yet implemented. Use CSV/JSON export instead.".to_string(),
        ))
    }
}
