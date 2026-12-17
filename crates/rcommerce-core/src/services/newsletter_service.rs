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

use crate::{repository::PostgresNewsletterRepository, Error, Result};

/// Newsletter subscription service
///
/// Subscriptions are idempotent: subscribing an existing active subscriber is
/// a no-op, and a previously unsubscribed email is re-subscribed.
#[derive(Clone)]
pub struct NewsletterService {
    repository: PostgresNewsletterRepository,
}

impl NewsletterService {
    pub fn new(repository: PostgresNewsletterRepository) -> Self {
        Self { repository }
    }

    /// Subscribe an email address (trims + lowercases, idempotent)
    pub async fn subscribe(&self, email: &str) -> Result<()> {
        let email = email.trim().to_lowercase();

        if email.is_empty() || !email.contains('@') || email.len() > 255 {
            return Err(Error::validation("A valid email address is required"));
        }

        if let Some(existing) = self.repository.find_by_email(&email).await? {
            if existing.status != "subscribed" {
                self.repository
                    .set_status(existing.id, "subscribed")
                    .await?;
            }
            return Ok(());
        }

        self.repository.create(&email).await?;
        Ok(())
    }
}
