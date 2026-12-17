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

//! WebSocket connection management (Simplified stub for initial release)

use uuid::Uuid;

pub type ConnectionId = Uuid;
pub type UserId = Uuid;

#[derive(Clone, Debug)]
pub struct AuthToken {
    pub user_id: UserId,
    pub token: String,
    pub claims: serde_json::Value,
}

impl AuthToken {
    pub fn validate(_token: &str) -> Option<Self> {
        None // Stub - always invalid in initial release
    }
}

/// Stub connection for initial release
pub struct WebSocketConnection {
    #[allow(dead_code)]
    id: ConnectionId,
    user_id: Option<UserId>,
    subscriptions: Vec<String>,
}

impl WebSocketConnection {
    pub fn new(id: ConnectionId) -> Self {
        Self {
            id,
            user_id: None,
            subscriptions: vec![],
        }
    }

    pub fn set_authenticated(&mut self, user_id: UserId) {
        self.user_id = Some(user_id);
    }

    pub fn get_subscriptions(&self) -> &[String] {
        &self.subscriptions
    }

    pub fn is_authenticated(&self) -> bool {
        self.user_id.is_some()
    }
}
