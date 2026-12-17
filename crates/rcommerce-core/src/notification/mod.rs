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

pub mod channels;
pub mod email_templates;
pub mod service;
pub mod templates;
pub mod types;

#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};

pub use email_templates::{
    Address, EmailNotificationFactory, EmailTemplateType, OrderConfirmationParams, OrderItem,
};
pub use service::NotificationService;
pub use templates::{NotificationTemplate, TemplateVariables};
pub use types::{
    DeliveryAttempt, DeliveryStatus, EmailAttachment, Notification, NotificationMessage,
    NotificationPreferences, NotificationPriority, NotificationResult, Recipient,
};

/// Notification channels
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[sqlx(type_name = "notification_channel", rename_all = "snake_case")]
pub enum NotificationChannel {
    Email,
    Sms,
    Push,
    Webhook,
    InApp,
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    #[test]
    fn test_notification_channel() {
        let channel = NotificationChannel::Email;
        assert_eq!(channel, NotificationChannel::Email);
    }
}
