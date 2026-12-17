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

//! PostgreSQL repository for newsletter subscribers

use uuid::Uuid;

use super::PostgresDb;
use crate::{models::NewsletterSubscriber, Result};

/// PostgreSQL newsletter subscriber repository
#[derive(Clone)]
pub struct PostgresNewsletterRepository {
    db: PostgresDb,
}

impl PostgresNewsletterRepository {
    pub fn new(db: PostgresDb) -> Self {
        Self { db }
    }

    /// Find a subscriber by email (case-insensitive). The caller passes the
    /// already-normalized (trimmed + lowercased) email.
    pub async fn find_by_email(&self, email: &str) -> Result<Option<NewsletterSubscriber>> {
        let subscriber = sqlx::query_as::<_, NewsletterSubscriber>(
            "SELECT * FROM newsletter_subscribers WHERE lower(email) = lower($1)",
        )
        .bind(email)
        .fetch_optional(self.db.pool())
        .await?;

        Ok(subscriber)
    }

    /// Insert a new subscriber (email must already be normalized)
    pub async fn create(&self, email: &str) -> Result<NewsletterSubscriber> {
        let subscriber = sqlx::query_as::<_, NewsletterSubscriber>(
            r#"
            INSERT INTO newsletter_subscribers (id, email, status, created_at)
            VALUES ($1, $2, 'subscribed', NOW())
            RETURNING *
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(email)
        .fetch_one(self.db.pool())
        .await?;

        Ok(subscriber)
    }

    /// Update the subscription status (e.g. re-subscribe after unsubscribe)
    pub async fn set_status(&self, id: Uuid, status: &str) -> Result<()> {
        sqlx::query("UPDATE newsletter_subscribers SET status = $2 WHERE id = $1")
            .bind(id)
            .bind(status)
            .execute(self.db.pool())
            .await?;

        Ok(())
    }
}
