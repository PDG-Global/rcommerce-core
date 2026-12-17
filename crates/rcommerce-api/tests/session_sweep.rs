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

//! Session-sweep bound test, in its OWN test binary. Cargo runs test
//! binaries sequentially, and every login in the other suites triggers the
//! global sweep (`auth_session::sweep_expired`), so the exact bound can only
//! be observed where no other login runs concurrently.

use rcommerce_core::models::{CreateCustomerRequest, Currency};
use rcommerce_core::repository::{CustomerRepository, CustomerRepositoryTrait, Database};
use rcommerce_core::services::auth_session::SWEEP_LIMIT;
use sqlx::postgres::PgPoolOptions;
use sqlx::{Pool, Postgres};
use uuid::Uuid;

fn database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://rcommerce:password@localhost:5432/rcommerce_test".into())
}

/// Same reset as integration_tests::reset_and_migrate: drop everything, then
/// run the real migrations, so the schema never drifts.
async fn reset_and_migrate(pool: &Pool<Postgres>) -> anyhow::Result<()> {
    let cleanup_sql = r#"
        DO $$
        DECLARE
            r RECORD;
        BEGIN
            FOR r IN (SELECT tablename FROM pg_tables WHERE schemaname = 'public') LOOP
                EXECUTE 'DROP TABLE IF EXISTS public.' || quote_ident(r.tablename) || ' CASCADE';
            END LOOP;
            FOR r IN (
                SELECT typname FROM pg_type t
                JOIN pg_namespace n ON t.typnamespace = n.oid
                WHERE n.nspname = 'public' AND t.typtype = 'e'
            ) LOOP
                EXECUTE 'DROP TYPE IF EXISTS public.' || quote_ident(r.typname) || ' CASCADE';
            END LOOP;
            FOR r IN (
                SELECT proname, pg_get_function_identity_arguments(p.oid) as args
                FROM pg_proc p
                JOIN pg_namespace n ON p.pronamespace = n.oid
                WHERE n.nspname = 'public'
                AND NOT EXISTS (
                    SELECT 1 FROM pg_depend d
                    WHERE d.classid = 'pg_proc'::regclass
                    AND d.objid = p.oid
                    AND d.deptype = 'e'
                )
            ) LOOP
                EXECUTE 'DROP FUNCTION IF EXISTS public.' || quote_ident(r.proname) || '(' || r.args || ') CASCADE';
            END LOOP;
        END $$;
    "#;
    sqlx::query(cleanup_sql)
        .execute(pool)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to reset test schema: {e}"))?;
    rcommerce_core::Migrator::new(pool.clone())
        .migrate()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to run migrations: {e}"))?;
    Ok(())
}

/// The sweep deletes at most `limit` rows per call and never touches live
/// sessions — asserted exactly, not as a bound that would also pass for an
/// unbounded sweep.
#[tokio::test]
#[ignore = "Requires PostgreSQL database with proper permissions"]
async fn sweep_is_bounded_and_spares_live_sessions() {
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&database_url())
        .await
        .expect("connect test database");
    reset_and_migrate(&pool).await.expect("reset + migrate");

    let repo = CustomerRepository::new(Database::new(pool.clone()));
    let absent = repo
        .create(CreateCustomerRequest {
            email: format!("sweep_{}@example.com", Uuid::new_v4()),
            first_name: "Sweep".into(),
            last_name: "Absent".into(),
            phone: None,
            accepts_marketing: false,
            currency: Currency::USD,
        })
        .await
        .expect("create customer");

    // SWEEP_LIMIT + 100 expired rows + 1 live row for a customer who will
    // not log in again. Derived from SWEEP_LIMIT so changing the constant
    // keeps the test meaningful instead of passing by accident.
    sqlx::query(
        "INSERT INTO auth_sessions (id, customer_id, current_token_id, expires_at) \
         SELECT gen_random_uuid(), $1, gen_random_uuid(), NOW() - interval '1 day' \
         FROM generate_series(1, $2)",
    )
    .bind(absent.id)
    .bind(SWEEP_LIMIT + 100)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_sessions (id, customer_id, current_token_id, expires_at) \
         VALUES ($1, $2, $3, NOW() + interval '1 day')",
    )
    .bind(Uuid::new_v4())
    .bind(absent.id)
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await
    .unwrap();

    // One sweep deletes exactly SWEEP_LIMIT of the SWEEP_LIMIT + 100
    // expired rows.
    let swept = rcommerce_core::services::auth_session::sweep_expired(&pool, SWEEP_LIMIT)
        .await
        .expect("sweep");
    assert_eq!(
        swept, SWEEP_LIMIT as u64,
        "a sweep must be bounded at the limit"
    );

    let expired_left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_sessions WHERE customer_id = $1 AND expires_at < NOW()",
    )
    .bind(absent.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        expired_left, 100,
        "exactly 100 of SWEEP_LIMIT + 100 must remain"
    );

    let live_left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_sessions WHERE customer_id = $1 AND expires_at >= NOW()",
    )
    .bind(absent.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(live_left, 1, "live sessions are never swept");

    // A second sweep clears the rest; accumulated runs converge, they do not
    // stall and they do not overshoot.
    let swept2 = rcommerce_core::services::auth_session::sweep_expired(&pool, SWEEP_LIMIT)
        .await
        .expect("second sweep");
    assert_eq!(swept2, 100);
    let expired_left2: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_sessions WHERE customer_id = $1 AND expires_at < NOW()",
    )
    .bind(absent.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(expired_left2, 0);
    assert_eq!(live_left, 1);
}
