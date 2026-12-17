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

//! WebSocket pub/sub (Simplified stub for initial release)

use crate::cache::RedisPool;
use crate::websocket::{ConnectionId, WebSocketMessage};
use std::sync::Arc;

/// Stub pub/sub manager
pub struct RedisPubSub {
    _pool: Arc<RedisPool>,
}

impl RedisPubSub {
    pub fn new(pool: RedisPool) -> Self {
        Self {
            _pool: Arc::new(pool),
        }
    }

    pub async fn publish_to_topic(
        &self,
        _topic: &str,
        _message: WebSocketMessage,
    ) -> crate::cache::CacheResult<usize> {
        Ok(0)
    }

    pub async fn run_subscriber(&self) {
        // Stub - does nothing
        tokio::time::sleep(tokio::time::Duration::from_secs(3600)).await;
    }
}

/// Stub subscription
pub struct Subscription {
    pub id: uuid::Uuid,
    pub topic: String,
    pub connection_id: ConnectionId,
}
