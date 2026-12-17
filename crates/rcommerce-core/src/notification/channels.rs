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

//! Notification channel implementations

use crate::notification::types::{NotificationMessage, NotificationResult};
use crate::Result;
use async_trait::async_trait;

pub mod email;

// Re-export EmailChannel from the email module
pub use email::EmailChannel;

/// Channel sender trait for sending notification messages
#[async_trait]
pub trait ChannelSender: Send + Sync {
    async fn send(&self, message: &NotificationMessage) -> Result<NotificationResult>;
    fn channel_name(&self) -> &'static str;
}

/// SMS notification channel
pub struct SmsChannel;

#[async_trait]
impl ChannelSender for SmsChannel {
    async fn send(&self, message: &NotificationMessage) -> Result<NotificationResult> {
        tracing::info!(
            "Sending SMS to: {}, body length: {}",
            message.recipient,
            message.body.len()
        );

        Ok(NotificationResult {
            success: true,
            channel: "sms".to_string(),
            message_id: Some(format!("sms_{}", uuid::Uuid::new_v4())),
            error: None,
        })
    }

    fn channel_name(&self) -> &'static str {
        "sms"
    }
}

/// Push notification channel
pub struct PushChannel;

#[async_trait]
impl ChannelSender for PushChannel {
    async fn send(&self, message: &NotificationMessage) -> Result<NotificationResult> {
        tracing::info!("Sending push notification to: {}", message.recipient);

        Ok(NotificationResult {
            success: true,
            channel: "push".to_string(),
            message_id: Some(format!("push_{}", uuid::Uuid::new_v4())),
            error: None,
        })
    }

    fn channel_name(&self) -> &'static str {
        "push"
    }
}

/// Webhook notification channel
pub struct WebhookChannel;

#[async_trait]
impl ChannelSender for WebhookChannel {
    async fn send(&self, message: &NotificationMessage) -> Result<NotificationResult> {
        tracing::info!("Sending webhook to: {}", message.recipient);

        Ok(NotificationResult {
            success: true,
            channel: "webhook".to_string(),
            message_id: Some(format!("webhook_{}", uuid::Uuid::new_v4())),
            error: None,
        })
    }

    fn channel_name(&self) -> &'static str {
        "webhook"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::types::TemplateVariables;

    #[tokio::test]
    async fn test_sms_channel() {
        let channel = SmsChannel;
        let message = NotificationMessage {
            template_id: "shipped".to_string(),
            recipient: "+1234567890".to_string(),
            subject: None,
            body: "Your order has shipped!".to_string(),
            variables: TemplateVariables::new(),
        };

        let result = channel.send(&message).await.unwrap();
        assert!(result.success);
        assert_eq!(result.channel, "sms");
        assert!(result.message_id.is_some());
    }

    #[tokio::test]
    async fn test_push_channel() {
        let channel = PushChannel;
        let message = NotificationMessage {
            template_id: "in_stock".to_string(),
            recipient: "device_token_123".to_string(),
            subject: None,
            body: "Item back in stock".to_string(),
            variables: TemplateVariables::new(),
        };

        let result = channel.send(&message).await.unwrap();
        assert!(result.success);
        assert_eq!(result.channel, "push");
    }
}
