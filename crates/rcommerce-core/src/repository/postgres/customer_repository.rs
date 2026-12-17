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

use async_trait::async_trait;
use uuid::Uuid;

use super::PostgresDb;
use crate::repository::traits::CustomerRepositoryTrait;
use crate::{
    models::{CreateCustomerRequest, Customer, UpdateCustomerRequest},
    Result,
};

/// The e-mail unique constraint refusing a second account is a client error:
/// two sign-ups can both pass the service's existence check and race here.
/// Match the constraint by name so an unrelated unique violation is never
/// reported as a duplicate e-mail.
fn duplicate_email(e: sqlx::Error) -> crate::Error {
    match &e {
        sqlx::Error::Database(db)
            if db.is_unique_violation() && db.constraint() == Some("customers_email_key") =>
        {
            crate::Error::validation("Email already exists")
        }
        _ => crate::Error::Database(e),
    }
}

/// Column list for Customer row reads. `first_name`/`last_name` are
/// nullable in the schema (imports and nameless signups), so they are
/// COALESCEd to '' — without this a single NULL-name row fails the whole
/// decode and every read 500s (admin customers list included).
pub const CUSTOMER_COLUMNS: &str = "id, email, COALESCE(first_name, '') AS first_name, COALESCE(last_name, '') AS last_name, phone, accepts_marketing, tax_exempt, currency, created_at, updated_at, confirmed_at, timezone, marketing_opt_in, email_notifications, sms_notifications, push_notifications, password_hash, password_changed_at, is_verified, is_imported, email_verified, last_login_at, role";

/// Same treatment for address names (addresses.first_name/last_name are
/// nullable too).
pub const ADDRESS_COLUMNS: &str = "id, customer_id, COALESCE(first_name, '') AS first_name, COALESCE(last_name, '') AS last_name, company, phone, address1, address2, city, province, country, zip, is_default_shipping, is_default_billing, created_at, updated_at";

#[derive(Clone)]
pub struct PostgresCustomerRepository {
    db: PostgresDb,
}

impl PostgresCustomerRepository {
    pub fn new(db: PostgresDb) -> Self {
        Self { db }
    }

    // Inherent methods for direct access
    pub async fn find_by_email(&self, email: &str) -> Result<Option<Customer>> {
        let customer = sqlx::query_as::<_, Customer>(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM customers WHERE email = $1",
            CUSTOMER_COLUMNS
        )))
        .bind(email)
        .fetch_optional(self.db.pool())
        .await?;

        Ok(customer)
    }

    pub async fn create_with_request(&self, request: CreateCustomerRequest) -> Result<Customer> {
        let customer = sqlx::query_as::<_, Customer>(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO customers (email, first_name, last_name, phone, accepts_marketing, currency)
            VALUES ($1, $2, $3, $4, $5, $6)
            RETURNING {CUSTOMER_COLUMNS}"#
        )))
        .bind(request.email)
        .bind(request.first_name)
        .bind(request.last_name)
        .bind(request.phone)
        .bind(request.accepts_marketing)
        .bind(request.currency)
        .fetch_one(self.db.pool())
        .await
        .map_err(duplicate_email)?;

        Ok(customer)
    }

    pub async fn create_with_password(
        &self,
        request: CreateCustomerRequest,
        password_hash: String,
    ) -> Result<Customer> {
        let customer = sqlx::query_as::<_, Customer>(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO customers (email, first_name, last_name, phone, accepts_marketing, currency, password_hash)
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            RETURNING {CUSTOMER_COLUMNS}"#
        )))
        .bind(request.email)
        .bind(request.first_name)
        .bind(request.last_name)
        .bind(request.phone)
        .bind(request.accepts_marketing)
        .bind(request.currency)
        .bind(password_hash)
        .fetch_one(self.db.pool())
        .await
        .map_err(duplicate_email)?;

        Ok(customer)
    }

    /// Update the fields set in `request`; `None` leaves a field unchanged and
    /// an empty `phone` clears it. This is the shared repository path: admin
    /// callers may set email/tax_exempt here; the self-service profile route
    /// builds its request without them (its type cannot carry them).
    pub async fn update_with_request(
        &self,
        id: Uuid,
        request: UpdateCustomerRequest,
    ) -> Result<Customer> {
        let mut query =
            sqlx::QueryBuilder::<sqlx::Postgres>::new("UPDATE customers SET updated_at = NOW()");
        let mut changed = false;
        let mut set = |column: &str| {
            changed = true;
            format!(", {column} = ")
        };
        if let Some(email) = request.email {
            query.push(set("email")).push_bind(email);
        }
        if let Some(first_name) = request.first_name {
            query.push(set("first_name")).push_bind(first_name);
        }
        if let Some(last_name) = request.last_name {
            query.push(set("last_name")).push_bind(last_name);
        }
        if let Some(phone) = request.phone {
            query
                .push(set("phone"))
                .push("NULLIF(")
                .push_bind(phone)
                .push(", '')");
        }
        if let Some(accepts_marketing) = request.accepts_marketing {
            query
                .push(set("accepts_marketing"))
                .push_bind(accepts_marketing);
        }
        if let Some(tax_exempt) = request.tax_exempt {
            query.push(set("tax_exempt")).push_bind(tax_exempt);
        }
        if !changed {
            return Err(crate::Error::Validation("No fields to update".to_string()));
        }
        query
            .push(" WHERE id = ")
            .push_bind(id)
            .push(" RETURNING ")
            .push(CUSTOMER_COLUMNS);
        let customer = query
            .build_query_as::<Customer>()
            .fetch_one(self.db.pool())
            .await?;
        Ok(customer)
    }

    pub async fn find_addresses(&self, customer_id: Uuid) -> Result<Vec<crate::models::Address>> {
        let addresses = sqlx::query_as::<_, crate::models::Address>(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM addresses WHERE customer_id = $1 ORDER BY created_at",
            ADDRESS_COLUMNS
        )))
        .bind(customer_id)
        .fetch_all(self.db.pool())
        .await?;

        Ok(addresses)
    }

    pub async fn find_address_by_id(
        &self,
        customer_id: Uuid,
        address_id: Uuid,
    ) -> Result<Option<crate::models::Address>> {
        let address = sqlx::query_as::<_, crate::models::Address>(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM addresses WHERE id = $1 AND customer_id = $2",
            ADDRESS_COLUMNS
        )))
        .bind(address_id)
        .bind(customer_id)
        .fetch_optional(self.db.pool())
        .await?;

        Ok(address)
    }

    /// Serialize a customer's address writes: two concurrent "make this my
    /// default" writes must not both clear-then-set and leave two defaults.
    /// The customer row lock is the same pattern the product writes use.
    async fn lock_customer(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        customer_id: Uuid,
    ) -> Result<()> {
        sqlx::query("SELECT id FROM customers WHERE id = $1 FOR UPDATE")
            .bind(customer_id)
            .fetch_optional(&mut **tx)
            .await?;
        Ok(())
    }

    /// Create an address. When it claims a default (shipping or billing),
    /// the customer's other addresses lose that flag in the SAME
    /// transaction, so there is never more than one default per kind.
    pub async fn create_address(
        &self,
        customer_id: Uuid,
        address: crate::models::Address,
    ) -> Result<crate::models::Address> {
        let mut tx = self.db.pool().begin().await?;
        Self::lock_customer(&mut tx, customer_id).await?;
        if address.is_default_shipping {
            sqlx::query(
                "UPDATE addresses SET is_default_shipping = false \
                 WHERE customer_id = $1 AND is_default_shipping = true",
            )
            .bind(customer_id)
            .execute(&mut *tx)
            .await?;
        }
        if address.is_default_billing {
            sqlx::query(
                "UPDATE addresses SET is_default_billing = false \
                 WHERE customer_id = $1 AND is_default_billing = true",
            )
            .bind(customer_id)
            .execute(&mut *tx)
            .await?;
        }
        let created = sqlx::query_as::<_, crate::models::Address>(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO addresses (
                customer_id, first_name, last_name, company, phone,
                address1, address2, city, province, country, zip,
                is_default_shipping, is_default_billing
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
            RETURNING {ADDRESS_COLUMNS}"#
        )))
        .bind(customer_id)
        .bind(address.first_name)
        .bind(address.last_name)
        .bind(address.company)
        .bind(address.phone)
        .bind(address.address1)
        .bind(address.address2)
        .bind(address.city)
        .bind(address.state)
        .bind(address.country)
        .bind(address.zip)
        .bind(address.is_default_shipping)
        .bind(address.is_default_billing)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(created)
    }

    /// Update an address. Claiming a default clears the flag on the
    /// customer's OTHER addresses in the same transaction; setting a flag
    /// to false simply un-defaults this address (no other row is promoted).
    pub async fn update_address(
        &self,
        customer_id: Uuid,
        address: crate::models::Address,
    ) -> Result<crate::models::Address> {
        let mut tx = self.db.pool().begin().await?;
        Self::lock_customer(&mut tx, customer_id).await?;
        if address.is_default_shipping {
            sqlx::query(
                "UPDATE addresses SET is_default_shipping = false \
                 WHERE customer_id = $1 AND id <> $2 AND is_default_shipping = true",
            )
            .bind(customer_id)
            .bind(address.id)
            .execute(&mut *tx)
            .await?;
        }
        if address.is_default_billing {
            sqlx::query(
                "UPDATE addresses SET is_default_billing = false \
                 WHERE customer_id = $1 AND id <> $2 AND is_default_billing = true",
            )
            .bind(customer_id)
            .bind(address.id)
            .execute(&mut *tx)
            .await?;
        }
        let updated = sqlx::query_as::<_, crate::models::Address>(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE addresses SET
                first_name = $1,
                last_name = $2,
                company = $3,
                phone = $4,
                address1 = $5,
                address2 = $6,
                city = $7,
                province = $8,
                country = $9,
                zip = $10,
                is_default_shipping = $11,
                is_default_billing = $12,
                updated_at = NOW()
            WHERE id = $13 AND customer_id = $14
            RETURNING {ADDRESS_COLUMNS}"#
        )))
        .bind(address.first_name)
        .bind(address.last_name)
        .bind(address.company)
        .bind(address.phone)
        .bind(address.address1)
        .bind(address.address2)
        .bind(address.city)
        .bind(address.state)
        .bind(address.country)
        .bind(address.zip)
        .bind(address.is_default_shipping)
        .bind(address.is_default_billing)
        .bind(address.id)
        .bind(customer_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(updated)
    }

    pub async fn delete_address(&self, customer_id: Uuid, address_id: Uuid) -> Result<bool> {
        let result = sqlx::query("DELETE FROM addresses WHERE id = $1 AND customer_id = $2")
            .bind(address_id)
            .bind(customer_id)
            .execute(self.db.pool())
            .await?;

        Ok(result.rows_affected() > 0)
    }
}

#[async_trait]
impl CustomerRepositoryTrait for PostgresCustomerRepository {
    async fn find_by_id(&self, id: Uuid) -> Result<Option<Customer>> {
        let customer = sqlx::query_as::<_, Customer>(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM customers WHERE id = $1",
            CUSTOMER_COLUMNS
        )))
        .bind(id)
        .fetch_optional(self.db.pool())
        .await?;

        Ok(customer)
    }

    async fn find_by_email(&self, email: &str) -> Result<Option<Customer>> {
        let customer = sqlx::query_as::<_, Customer>(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM customers WHERE email = $1",
            CUSTOMER_COLUMNS
        )))
        .bind(email)
        .fetch_optional(self.db.pool())
        .await?;

        Ok(customer)
    }

    async fn list(&self) -> Result<Vec<Customer>> {
        let customers = sqlx::query_as::<_, Customer>(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM customers ORDER BY created_at DESC",
            CUSTOMER_COLUMNS
        )))
        .fetch_all(self.db.pool())
        .await?;

        Ok(customers)
    }

    async fn create(&self, request: CreateCustomerRequest) -> Result<Customer> {
        let customer = sqlx::query_as::<_, Customer>(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO customers (email, first_name, last_name, phone, accepts_marketing, currency)
            VALUES ($1, $2, $3, $4, $5, $6)
            RETURNING {CUSTOMER_COLUMNS}"#
        )))
        .bind(request.email)
        .bind(request.first_name)
        .bind(request.last_name)
        .bind(request.phone)
        .bind(request.accepts_marketing)
        .bind(request.currency)
        .fetch_one(self.db.pool())
        .await
        .map_err(duplicate_email)?;

        Ok(customer)
    }

    async fn update(&self, id: Uuid, request: UpdateCustomerRequest) -> Result<Customer> {
        let mut sets = Vec::new();
        let mut param_count = 0;

        // Track which fields are present
        let has_email = request.email.is_some();
        let has_first_name = request.first_name.is_some();
        let has_last_name = request.last_name.is_some();

        if has_email {
            param_count += 1;
            sets.push(format!("email = ${}", param_count));
        }
        if has_first_name {
            param_count += 1;
            sets.push(format!("first_name = ${}", param_count));
        }
        if has_last_name {
            param_count += 1;
            sets.push(format!("last_name = ${}", param_count));
        }

        if sets.is_empty() {
            return Err(crate::Error::Validation("No fields to update".to_string()));
        }

        let id_idx = param_count + 1;
        let query = format!(
            "UPDATE customers SET {}, updated_at = NOW() WHERE id = ${} RETURNING {}",
            sets.join(", "),
            id_idx,
            CUSTOMER_COLUMNS
        );

        // Build query with explicit binds
        let mut query_builder = sqlx::query_as::<_, Customer>(sqlx::AssertSqlSafe(query.as_str()));

        if let Some(email) = request.email {
            query_builder = query_builder.bind(email);
        }
        if let Some(first_name) = request.first_name {
            query_builder = query_builder.bind(first_name);
        }
        if let Some(last_name) = request.last_name {
            query_builder = query_builder.bind(last_name);
        }
        query_builder = query_builder.bind(id);

        let customer = query_builder.fetch_one(self.db.pool()).await?;

        Ok(customer)
    }

    async fn delete(&self, id: Uuid) -> Result<bool> {
        let result = sqlx::query("DELETE FROM customers WHERE id = $1")
            .bind(id)
            .execute(self.db.pool())
            .await?;

        Ok(result.rows_affected() > 0)
    }
}

impl PostgresCustomerRepository {
    /// Update email verification status
    pub async fn update_email_verified(&self, id: Uuid, verified: bool) -> Result<()> {
        sqlx::query("UPDATE customers SET email_verified = $1, updated_at = NOW() WHERE id = $2")
            .bind(verified)
            .bind(id)
            .execute(self.db.pool())
            .await?;

        Ok(())
    }

    /// Transactional form for change/reset: the hash and stamp commit together
    /// with the session revocation, so a failure cannot leave a changed
    /// password with live old sessions. `password_changed_at` comes from the
    /// app's clock — the same clock that stamps token `iat` — and refresh
    /// refuses tokens issued at or before it.
    pub async fn update_password_hash_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        id: Uuid,
        password_hash: &str,
    ) -> Result<()> {
        self.write_password_hash(&mut **tx, id, password_hash, true)
            .await
    }

    /// Upgrade a legacy hash format (PHPass/bcrypt) at login. The password
    /// itself did not change, so NO `password_changed_at` stamp: the
    /// customer's other devices keep their sessions.
    pub async fn rehash_password(&self, id: Uuid, password_hash: &str) -> Result<()> {
        self.write_password_hash(self.db.pool(), id, password_hash, false)
            .await
    }

    async fn write_password_hash<'e, E>(
        &self,
        executor: E,
        id: Uuid,
        password_hash: &str,
        stamp_change: bool,
    ) -> Result<()>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        if stamp_change {
            let changed_at = chrono::Utc::now();
            sqlx::query(
                "UPDATE customers SET password_hash = $1, is_imported = false, \
                 password_changed_at = $2, updated_at = NOW() WHERE id = $3",
            )
            .bind(password_hash)
            .bind(changed_at)
            .bind(id)
            .execute(executor)
            .await?;
        } else {
            sqlx::query(
                "UPDATE customers SET password_hash = $1, is_imported = false, \
                 updated_at = NOW() WHERE id = $2",
            )
            .bind(password_hash)
            .bind(id)
            .execute(executor)
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod db_tests {
    use super::*;

    /// DB-backed tests: require PostgreSQL via TEST_DATABASE_URL; skipped
    /// without it locally, failed without it in CI (see `skip_db_test`).
    async fn test_pool() -> Option<sqlx::PgPool> {
        let url = std::env::var("TEST_DATABASE_URL")
            .unwrap_or_else(|_| "postgres://postgres@localhost:5432/rcommerce_scratch".to_string());
        let pool = match sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
        {
            Ok(pool) => pool,
            Err(e) => {
                crate::skip_db_test(format!("cannot connect to {url}: {e}"));
                return None;
            }
        };
        if let Err(e) = crate::ensure_test_migrations(&pool).await {
            crate::skip_db_test(format!("migration failed: {e}"));
            return None;
        }
        Some(pool)
    }

    fn request(email: &str) -> CreateCustomerRequest {
        CreateCustomerRequest {
            email: email.to_string(),
            first_name: "Twice".to_string(),
            last_name: "Registered".to_string(),
            phone: None,
            accepts_marketing: false,
            currency: crate::models::Currency::USD,
        }
    }

    /// The shared update writes every field it is given (phone, marketing,
    /// tax_exempt included — earlier code accepted and dropped them); an
    /// empty phone clears it. The self-service route never passes
    /// email/tax_exempt; admin callers may.
    #[tokio::test]
    async fn update_with_request_writes_all_fields_and_clears_empty_phone() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresCustomerRepository::new(crate::repository::Database::new(pool));
        let email = format!("upd-{}@example.com", Uuid::new_v4());
        let created = repo
            .create_with_request(request(&email))
            .await
            .expect("create");

        let updated = repo
            .update_with_request(
                created.id,
                UpdateCustomerRequest {
                    email: None,
                    first_name: Some("Renamed".to_string()),
                    last_name: None,
                    phone: Some("+32 470 00 00 00".to_string()),
                    accepts_marketing: Some(true),
                    tax_exempt: Some(true),
                },
            )
            .await
            .expect("update");
        assert_eq!(updated.first_name, "Renamed");
        assert_eq!(updated.last_name, created.last_name);
        assert_eq!(updated.phone.as_deref(), Some("+32 470 00 00 00"));
        assert!(updated.accepts_marketing);
        assert!(updated.tax_exempt);
        assert_eq!(updated.email, email);

        let cleared = repo
            .update_with_request(
                created.id,
                UpdateCustomerRequest {
                    email: None,
                    first_name: None,
                    last_name: None,
                    phone: Some(String::new()),
                    accepts_marketing: None,
                    tax_exempt: None,
                },
            )
            .await
            .expect("clear phone");
        assert!(cleared.phone.is_none(), "empty phone must clear, not store");
        assert!(cleared.tax_exempt, "untouched fields stay");

        let empty = repo
            .update_with_request(
                created.id,
                UpdateCustomerRequest {
                    email: None,
                    first_name: None,
                    last_name: None,
                    phone: None,
                    accepts_marketing: None,
                    tax_exempt: None,
                },
            )
            .await;
        assert!(empty.is_err(), "no fields to update is a validation error");
    }

    #[tokio::test]
    async fn a_second_account_for_an_email_is_a_validation_error() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresCustomerRepository::new(PostgresDb::new(pool.clone()));
        let email = format!("twice_{}@example.com", Uuid::new_v4());
        repo.create_with_password(request(&email), "hash".to_string())
            .await
            .unwrap();
        let again = repo
            .create_with_password(request(&email), "hash".to_string())
            .await
            .unwrap_err();
        assert!(
            matches!(&again, crate::Error::Validation(msg) if msg == "Email already exists"),
            "the same client error the service's existence check gives: {again:?}"
        );
        let again = repo.create_with_request(request(&email)).await.unwrap_err();
        assert!(
            matches!(&again, crate::Error::Validation(msg) if msg == "Email already exists"),
            "{again:?}"
        );
        let again = repo.create(request(&email)).await.unwrap_err();
        assert!(
            matches!(&again, crate::Error::Validation(msg) if msg == "Email already exists"),
            "{again:?}"
        );
        sqlx::query("DELETE FROM customers WHERE email = $1")
            .bind(&email)
            .execute(&pool)
            .await
            .unwrap();
    }

    /// A unique violation on a different constraint (here the primary key)
    /// must stay a database error — never be relabelled "Email already exists".
    #[tokio::test]
    async fn other_unique_violations_stay_database_errors() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let repo = PostgresCustomerRepository::new(PostgresDb::new(pool.clone()));
        let email = format!("pkcol_{}@example.com", Uuid::new_v4());
        let first = repo.create_with_request(request(&email)).await.unwrap();
        let other_email = format!("pkcol_{}@example.com", Uuid::new_v4());
        let err = sqlx::query(
            "INSERT INTO customers (id, email, first_name, last_name) VALUES ($1, $2, 'P', 'K')",
        )
        .bind(first.id)
        .bind(&other_email)
        .execute(&pool)
        .await
        .unwrap_err();
        assert!(
            matches!(duplicate_email(err), crate::Error::Database(_)),
            "a primary-key collision is not a duplicate e-mail"
        );
        sqlx::query("DELETE FROM customers WHERE email = $1")
            .bind(&email)
            .execute(&pool)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    /// Regression guard: the addresses table has a `province` column, not
    /// `state` (prod incident). The Rust field stays `state` via
    /// `#[sqlx(rename = "province")]` on `common::Address`; the INSERT and
    /// UPDATE here must reference the real column.
    #[test]
    fn test_address_sql_uses_province_column() {
        let src = include_str!("customer_repository.rs");
        assert!(
            src.contains("city, province, country, zip"),
            "INSERT must use the province column"
        );
        assert!(
            src.contains("province = $8"),
            "UPDATE must set the province column"
        );
        // The INSERT column list itself must not reference a state column
        // (scan only the SQL so this assertion literal cannot match itself).
        let insert_sql = src
            .split("INSERT INTO addresses")
            .nth(1)
            .and_then(|s| s.split("VALUES").next())
            .expect("INSERT INTO addresses SQL not found");
        assert!(
            !insert_sql.contains("state"),
            "INSERT column list must not reference a state column: {insert_sql}"
        );
    }

    #[test]
    fn test_address_field_renames_to_province() {
        // The struct field is `state` for the API/serde contract but must map
        // to the `province` column for sqlx FromRow / query_as.
        let src = include_str!("../../common.rs");
        assert!(
            src.contains("#[sqlx(rename = \"province\")]"),
            "Address.state must be renamed to the province column"
        );
    }
}
