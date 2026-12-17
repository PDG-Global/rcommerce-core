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

//! WebSocket broadcast (Simplified stub for initial release)

use crate::websocket::{ConnectionId, WebSocketMessage};
use std::collections::HashMap;
use uuid::Uuid;

/// Stub broadcast manager  
pub struct BroadcastManager;

impl Default for BroadcastManager {
    fn default() -> Self {
        Self
    }
}

impl BroadcastManager {
    pub fn new() -> Self {
        Self
    }

    pub async fn subscribe(&self, _topic: &str) -> Result<Subscription, ()> {
        let (_, rx) = tokio::sync::mpsc::unbounded_channel();
        Ok(Subscription {
            id: Uuid::new_v4(),
            topic: _topic.to_string(),
            connection_id: Uuid::new_v4(),
            receiver: rx,
        })
    }

    pub fn broadcast_to_topic(&self, _topic: &str, _message: WebSocketMessage) -> usize {
        0
    }

    pub fn subscriber_count(&self, _topic: &str) -> usize {
        0
    }

    pub fn receiver(&self) -> tokio::sync::mpsc::UnboundedReceiver<WebSocketMessage> {
        let (_, rx) = tokio::sync::mpsc::unbounded_channel();
        rx
    }
}

/// Stub local broadcaster
#[derive(Clone, Default)]
pub struct BroadcastLocal {
    #[allow(dead_code)]
    subscriptions: HashMap<String, Vec<ConnectionId>>,
}

impl BroadcastLocal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscriber_count(&self, _topic: &str) -> usize {
        0
    }

    pub fn broadcast_to_topic(&self, _topic: &str, _message: WebSocketMessage) -> usize {
        0
    }

    pub fn receiver(&self) -> tokio::sync::mpsc::UnboundedReceiver<WebSocketMessage> {
        let (_, rx) = tokio::sync::mpsc::unbounded_channel();
        rx
    }
}

/// Stub subscription
pub struct Subscription {
    pub id: Uuid,
    pub topic: String,
    pub connection_id: ConnectionId,
    pub receiver: tokio::sync::mpsc::UnboundedReceiver<WebSocketMessage>,
}

impl Subscription {
    pub fn connection_id(&self) -> ConnectionId {
        self.connection_id
    }
}

/// Stub subscribe error
#[derive(Debug)]
pub enum SubscribeError {
    NotAuthenticated,
    InvalidTopic,
}
