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

//! Deleting a coupon must not 500: `get_usage_count` read SUM() (bigint)
//! into an i32, so every DELETE /coupons/:id failed with a decode error.
//! These tests pin both the unused and the used delete paths.

use std::sync::Arc;

use rcommerce_core::repository::{PgCartRepository, PgCouponRepository};
use rcommerce_core::services::CouponService;
use sqlx::PgPool;
use uuid::Uuid;

fn test_db_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres@localhost:5432/rcommerce_scratch".to_string())
}

async fn setup() -> Option<(PgPool, CouponService)> {
    let url = test_db_url();
    let pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
    {
        Ok(pool) => pool,
        Err(error) => {
            eprintln!("Skipping coupon delete tests: cannot connect to {url}: {error}");
            return None;
        }
    };
    if let Err(error) = rcommerce_core::ensure_test_migrations(&pool).await {
        eprintln!("Skipping coupon delete tests: migration failed: {error}");
        return None;
    }
    let service = CouponService::new(
        Arc::new(PgCouponRepository::new(pool.clone())),
        Arc::new(PgCartRepository::new(pool.clone())),
    );
    Some((pool, service))
}

async fn insert_coupon(pool: &PgPool, usage_count: i32) -> Uuid {
    let id = Uuid::new_v4();
    let code = format!("DEL-{}", &id.simple().to_string()[..8]);
    sqlx::query(
        "INSERT INTO coupons (id, code, discount_type, discount_value, usage_count) \
         VALUES ($1, $2, 'percentage', 10, $3)",
    )
    .bind(id)
    .bind(code)
    .bind(usage_count)
    .execute(pool)
    .await
    .expect("insert coupon");
    id
}

async fn coupon_exists(pool: &PgPool, id: Uuid) -> bool {
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM coupons WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("count coupon");
    count.0 == 1
}

#[tokio::test]
async fn deleting_an_unused_coupon_works() {
    let Some((pool, service)) = setup().await else {
        return;
    };
    let id = insert_coupon(&pool, 0).await;

    service
        .delete_coupon(id)
        .await
        .expect("deleting an unused coupon must succeed");

    assert!(!coupon_exists(&pool, id).await, "the row is gone");
}

#[tokio::test]
async fn deleting_a_used_coupon_is_a_validation_error_not_a_500() {
    let Some((pool, service)) = setup().await else {
        return;
    };
    let id = insert_coupon(&pool, 1).await;

    let result = service.delete_coupon(id).await;
    let err = result.expect_err("deleting a used coupon must be refused");
    assert!(
        err.to_string().contains("has been used"),
        "as the validation refusal, not a decode 500: {err}"
    );
    assert!(
        coupon_exists(&pool, id).await,
        "a refused delete leaves the row in place"
    );
}
