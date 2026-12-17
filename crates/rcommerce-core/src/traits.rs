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

/// Core repository trait - simplified
use async_trait::async_trait;

use crate::Result;

/// Repository pattern trait for basic CRUD operations
#[async_trait]
pub trait Repository<T, ID>: Send + Sync {
    /// Find entity by ID
    async fn find_by_id(&self, id: ID) -> Result<Option<T>>;

    /// List entities
    async fn list(&self) -> Result<Vec<T>>;

    /// Create new entity
    async fn create(&self, entity: T) -> Result<T>;

    /// Update existing entity
    async fn update(&self, entity: T) -> Result<T>;

    /// Delete entity by ID
    async fn delete(&self, id: ID) -> Result<bool>;
}

/// Service pattern trait for business logic
#[async_trait]
pub trait Service: Send + Sync {
    /// Health check for the service
    async fn health_check(&self) -> Result<()>;
}
