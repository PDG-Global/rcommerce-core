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

//! #104: `list_orders` and `count_orders` must apply the SAME filter plan.
//! Count used to honour only customer_id and status while list honoured
//! payment/fulfillment/dates too, and `search` was dead in BOTH. These pins
//! assert count == list.len() == the expected subset for every filter field
//! alone and in combination, plus the search semantics: case-insensitive
//! substring on order_number OR customer_email, with LIKE metacharacters
//! (`%`, `_`, `\`) matched literally.
//!
//! Requires PostgreSQL via TEST_DATABASE_URL; skips gracefully without it
//! (fails in CI, see `rcommerce_core::skip_db_test`).

use chrono::{DateTime, Duration, Utc};
use rcommerce_core::{
    order::{FulfillmentStatus, OrderStatus, PaymentStatus},
    repository::{OrderFilter, OrderRepository, PostgresOrderRepository},
};
use sqlx::PgPool;
use uuid::Uuid;

fn test_db_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres@localhost:5432/rcommerce_scratch".to_string())
}

async fn pool() -> Option<PgPool> {
    let url = test_db_url();
    let pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            rcommerce_core::skip_db_test(format!(
                "order-filter tests: cannot connect to {url}: {e}"
            ));
            return None;
        }
    };
    if let Err(e) = rcommerce_core::ensure_test_migrations(&pool).await {
        rcommerce_core::skip_db_test(format!("order-filter tests: migration failed: {e}"));
        return None;
    }
    Some(pool)
}

/// A fresh customer per test, so filters scope to this run's rows even on a
/// reused scratch database.
async fn seed_customer(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO customers (id, email) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("ofc-{id}@example.com"))
        .execute(pool)
        .await
        .unwrap();
    id
}

#[allow(clippy::too_many_arguments)]
async fn seed_order(
    pool: &PgPool,
    customer: Uuid,
    number: &str,
    email: &str,
    status: &str,
    payment: &str,
    fulfillment: &str,
    created_at: DateTime<Utc>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, \
         status, payment_status, fulfillment_status, created_at) \
         VALUES ($1, $2, $3, $4, 'USD', 20, 20, $5::order_status, $6::payment_status, $7::fulfillment_status, $8)",
    )
    .bind(id)
    .bind(number)
    .bind(customer)
    .bind(email)
    .bind(status)
    .bind(payment)
    .bind(fulfillment)
    .bind(created_at)
    .execute(pool)
    .await
    .unwrap();
    id
}

fn repo(pool: &PgPool) -> PostgresOrderRepository {
    PostgresOrderRepository::new(pool.clone())
}

/// order_number is UNIQUE: a letters-only run tag keeps every seed unique on
/// a reused scratch DB without introducing digits, dashes or LIKE
/// metacharacters that could disturb the search assertions.
fn run_tag() -> String {
    Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .map(|c| match c {
            '0'..='9' => (b'a' + (c as u8 - b'0')) as char,
            _ => c,
        })
        .collect()
}

/// Assert the filter selects exactly `expected` in BOTH queries.
async fn assert_parity(pool: &PgPool, filter: &OrderFilter, expected: &[Uuid], label: &str) {
    let count = repo(pool).count_orders(filter).await.unwrap();
    let listed = repo(pool).list_orders(filter).await.unwrap();
    let mut ids: Vec<Uuid> = listed.iter().map(|o| o.id).collect();
    ids.sort_unstable();
    let mut want = expected.to_vec();
    want.sort_unstable();
    assert_eq!(count, expected.len() as i64, "count wrong for {label}");
    assert_eq!(ids, want, "list wrong for {label}");
}

/// Every filter field alone and in combination: count and list must agree
/// with each other and with the expected subset. The old count (customer +
/// status only) reddens every payment/fulfillment/date/search row.
#[tokio::test]
async fn count_matches_list_for_every_filter() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let base = Utc::now();
    let tag = run_tag();
    let d = |n: i64| base - Duration::days(n);

    let a = seed_order(
        &pool,
        customer,
        &format!("{tag}-FLT-A-100"),
        "alpha@flt.example",
        "confirmed",
        "paid",
        "pending",
        d(5),
    )
    .await;
    let b = seed_order(
        &pool,
        customer,
        &format!("{tag}-FLT-B-200"),
        "beta@flt.example",
        "on_hold",
        "authorized",
        "partial",
        d(3),
    )
    .await;
    let c = seed_order(
        &pool,
        customer,
        &format!("{tag}-FLT-C-300"),
        "gamma@flt.example",
        "cancelled",
        "refunded",
        "pending",
        d(1),
    )
    .await;
    let dd = seed_order(
        &pool,
        customer,
        &format!("{tag}-FLT-D-400"),
        "delta@flt.example",
        "confirmed",
        "paid",
        "processing",
        d(2),
    )
    .await;
    let e = seed_order(
        &pool,
        customer,
        &format!("{tag}-FLT-E-500"),
        "epsilon@flt.example",
        "pending",
        "pending",
        "pending",
        d(4),
    )
    .await;
    let f = seed_order(
        &pool,
        customer,
        &format!("{tag}-FLT-F-600"),
        "zeta@flt.example",
        "confirmed",
        "authorized",
        "partial",
        d(6),
    )
    .await;

    let with = |mut filter: OrderFilter| {
        filter.customer_id = Some(customer);
        filter
    };

    assert_parity(
        &pool,
        &with(OrderFilter::default()),
        &[a, b, c, dd, e, f],
        "customer only",
    )
    .await;
    assert_parity(
        &pool,
        &with(OrderFilter {
            status: Some(OrderStatus::Confirmed),
            ..Default::default()
        }),
        &[a, dd, f],
        "status",
    )
    .await;
    assert_parity(
        &pool,
        &with(OrderFilter {
            payment_status: Some(PaymentStatus::Paid),
            ..Default::default()
        }),
        &[a, dd],
        "payment",
    )
    .await;
    assert_parity(
        &pool,
        &with(OrderFilter {
            fulfillment_status: Some(FulfillmentStatus::Partial),
            ..Default::default()
        }),
        &[b, f],
        "fulfillment",
    )
    .await;
    assert_parity(
        &pool,
        &with(OrderFilter {
            date_from: Some(d(4) + Duration::hours(1)),
            ..Default::default()
        }),
        &[b, c, dd],
        "date_from",
    )
    .await;
    assert_parity(
        &pool,
        &with(OrderFilter {
            date_to: Some(d(2) - Duration::hours(1)),
            ..Default::default()
        }),
        &[a, b, e, f],
        "date_to",
    )
    .await;
    assert_parity(
        &pool,
        &with(OrderFilter {
            search: Some("-B-2".into()),
            ..Default::default()
        }),
        &[b],
        "search",
    )
    .await;
    assert_parity(
        &pool,
        &with(OrderFilter {
            status: Some(OrderStatus::Confirmed),
            payment_status: Some(PaymentStatus::Paid),
            ..Default::default()
        }),
        &[a, dd],
        "status+payment",
    )
    .await;
    assert_parity(
        &pool,
        &with(OrderFilter {
            payment_status: Some(PaymentStatus::Authorized),
            fulfillment_status: Some(FulfillmentStatus::Partial),
            ..Default::default()
        }),
        &[b, f],
        "payment+fulfillment",
    )
    .await;
    assert_parity(
        &pool,
        &with(OrderFilter {
            date_from: Some(d(4) + Duration::hours(1)),
            date_to: Some(d(1) - Duration::hours(1)),
            ..Default::default()
        }),
        &[b, dd],
        "date range",
    )
    .await;
    assert_parity(
        &pool,
        &with(OrderFilter {
            search: Some("nothing-matches-this".into()),
            ..Default::default()
        }),
        &[],
        "search no match",
    )
    .await;
    assert_parity(
        &pool,
        &with(OrderFilter {
            status: Some(OrderStatus::Confirmed),
            payment_status: Some(PaymentStatus::Paid),
            fulfillment_status: Some(FulfillmentStatus::Pending),
            date_from: Some(d(6) + Duration::hours(1)),
            date_to: Some(d(1) - Duration::hours(1)),
            search: Some("-A-1".into()),
            ..Default::default()
        }),
        &[a],
        "all fields",
    )
    .await;
}

/// Search is a case-insensitive substring on order_number OR customer_email.
#[tokio::test]
async fn search_is_case_insensitive_substring_on_number_or_email() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let base = Utc::now();
    let tag = run_tag();
    let a = seed_order(
        &pool,
        customer,
        &format!("{tag}-FLT-A-100"),
        "alpha@flt.example",
        "confirmed",
        "paid",
        "pending",
        base,
    )
    .await;
    let b = seed_order(
        &pool,
        customer,
        &format!("{tag}-FLT-B-200"),
        "beta@flt.example",
        "pending",
        "pending",
        "pending",
        base,
    )
    .await;

    let with = |search: &str| OrderFilter {
        customer_id: Some(customer),
        search: Some(search.into()),
        ..Default::default()
    };
    assert_parity(&pool, &with("-b-2"), &[b], "lowercase number").await;
    assert_parity(&pool, &with("-B-2"), &[b], "middle substring").await;
    assert_parity(&pool, &with("beta@"), &[b], "email fragment").await;
    assert_parity(&pool, &with("ALPHA@FLT"), &[a], "uppercase email").await;
    assert_parity(
        &pool,
        &with("flt.example"),
        &[a, b],
        "both via email domain",
    )
    .await;
}

/// LIKE metacharacters in the search term match literally: "100%" must not
/// match "PLAIN-100Z", and "_" must not match every order. With the escaping
/// removed these pins redden (unescaped % and _ act as wildcards).
#[tokio::test]
async fn search_metacharacters_are_literal() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let base = Utc::now();
    let tag = run_tag();
    let p = seed_order(
        &pool,
        customer,
        &format!("{tag}-PCT-100%-X"),
        "p@flt.example",
        "pending",
        "pending",
        "pending",
        base,
    )
    .await;
    let u = seed_order(
        &pool,
        customer,
        &format!("{tag}-UND_SCORE-Y"),
        "u@flt.example",
        "pending",
        "pending",
        "pending",
        base,
    )
    .await;
    let q = seed_order(
        &pool,
        customer,
        &format!("{tag}-PLAIN-100Z"),
        "q@flt.example",
        "pending",
        "pending",
        "pending",
        base,
    )
    .await;
    let s = seed_order(
        &pool,
        customer,
        &format!("{tag}-BSL-\\-Z"),
        "s@flt.example",
        "pending",
        "pending",
        "pending",
        base,
    )
    .await;

    let with = |search: &str| OrderFilter {
        customer_id: Some(customer),
        search: Some(search.into()),
        ..Default::default()
    };
    assert_parity(&pool, &with("100%"), &[p], "literal percent").await;
    assert_parity(&pool, &with("%"), &[p], "bare percent").await;
    assert_parity(&pool, &with("_"), &[u], "bare underscore").await;
    assert_parity(&pool, &with("_SCORE"), &[u], "underscore in term").await;
    assert_parity(&pool, &with("\\"), &[s], "literal backslash").await;
    assert_parity(&pool, &with("100"), &[p, q], "plain substring still works").await;
}

/// The date bounds are inclusive: an order created exactly at date_from or
/// date_to is included (>= and <=).
#[tokio::test]
async fn date_bounds_are_inclusive() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let t = Utc::now();
    let tag = run_tag();
    let o = seed_order(
        &pool,
        customer,
        &format!("{tag}-BND-1"),
        "bnd@flt.example",
        "pending",
        "pending",
        "pending",
        t,
    )
    .await;

    let from = OrderFilter {
        customer_id: Some(customer),
        date_from: Some(t),
        ..Default::default()
    };
    let to = OrderFilter {
        customer_id: Some(customer),
        date_to: Some(t),
        ..Default::default()
    };
    let both = OrderFilter {
        customer_id: Some(customer),
        date_from: Some(t),
        date_to: Some(t),
        ..Default::default()
    };
    let after = OrderFilter {
        customer_id: Some(customer),
        date_from: Some(t + Duration::seconds(1)),
        ..Default::default()
    };
    assert_parity(&pool, &from, &[o], "date_from exact").await;
    assert_parity(&pool, &to, &[o], "date_to exact").await;
    assert_parity(&pool, &both, &[o], "both exact").await;
    assert_parity(&pool, &after, &[], "date_from after").await;
}

/// Parity holds without a customer filter too: a run-unique search term
/// selects this test's rows in both queries even on a shared scratch DB.
#[tokio::test]
async fn search_parity_without_customer_filter() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let run = Uuid::new_v4();
    let base = Utc::now();
    let a = seed_order(
        &pool,
        customer,
        &format!("OFC-{run}-A"),
        "a@flt.example",
        "pending",
        "pending",
        "pending",
        base,
    )
    .await;
    let _b = seed_order(
        &pool,
        customer,
        &format!("OFC-{run}-B"),
        "b@flt.example",
        "pending",
        "pending",
        "pending",
        base,
    )
    .await;

    let filter = OrderFilter {
        search: Some(format!("OFC-{run}-A")),
        ..Default::default()
    };
    assert_parity(&pool, &filter, &[a], "unique search, no customer").await;
}

/// An empty search term is no filter, not a match-all "%%" pattern: it must
/// select exactly what `search: None` selects. Today both columns are NOT
/// NULL so "%%" would be equivalent — removing the normalization is an
/// equivalent mutant NOW, but the contract is pinned so a future nullable
/// column cannot quietly drop rows through an empty search box.
#[tokio::test]
async fn empty_search_is_no_filter() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let base = Utc::now();
    let tag = run_tag();
    let a = seed_order(
        &pool,
        customer,
        &format!("{tag}-A"),
        "a@flt.example",
        "confirmed",
        "paid",
        "pending",
        base,
    )
    .await;
    let b = seed_order(
        &pool,
        customer,
        &format!("{tag}-B"),
        "b@flt.example",
        "pending",
        "pending",
        "pending",
        base,
    )
    .await;

    let none = OrderFilter {
        customer_id: Some(customer),
        search: None,
        ..Default::default()
    };
    let empty = OrderFilter {
        customer_id: Some(customer),
        search: Some(String::new()),
        ..Default::default()
    };
    assert_parity(&pool, &none, &[a, b], "search None").await;
    assert_parity(&pool, &empty, &[a, b], "search empty").await;
}

/// A whitespace-only search term is no filter, like an empty one: it must
/// select exactly what `search: None` selects, not only rows containing
/// literal spaces. Removing the trim reddens this pin.
#[tokio::test]
async fn whitespace_only_search_is_no_filter() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let base = Utc::now();
    let tag = run_tag();
    let a = seed_order(
        &pool,
        customer,
        &format!("{tag}-A"),
        "a@flt.example",
        "confirmed",
        "paid",
        "pending",
        base,
    )
    .await;
    let b = seed_order(
        &pool,
        customer,
        &format!("{tag}-B"),
        "b@flt.example",
        "pending",
        "pending",
        "pending",
        base,
    )
    .await;

    let filter = OrderFilter {
        customer_id: Some(customer),
        search: Some("   ".into()),
        ..Default::default()
    };
    assert_parity(&pool, &filter, &[a, b], "search whitespace-only").await;
}

/// Search must work under standard_conforming_strings = off: an explicit
/// `ESCAPE '\'` clause is a syntax error there (the backslash escapes the
/// quote), failing EVERY search in both queries. Backslash is already the
/// LIKE/ILIKE default escape, so the plan omits the clause. This pin runs
/// the repository on a pool whose every connection sets the legacy mode;
/// restoring the explicit ESCAPE reddens it.
#[tokio::test]
async fn search_works_with_standard_conforming_strings_off() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let base = Utc::now();
    let tag = run_tag();
    let p = seed_order(
        &pool,
        customer,
        &format!("{tag}-SCS-100%-X"),
        "p@flt.example",
        "pending",
        "pending",
        "pending",
        base,
    )
    .await;
    let _q = seed_order(
        &pool,
        customer,
        &format!("{tag}-SCS-PLAIN"),
        "q@flt.example",
        "pending",
        "pending",
        "pending",
        base,
    )
    .await;

    let scs_off = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::query("SET standard_conforming_strings = off")
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&test_db_url())
        .await
        .unwrap();
    let filter = OrderFilter {
        customer_id: Some(customer),
        search: Some("100%".into()),
        ..Default::default()
    };
    let count = repo(&scs_off).count_orders(&filter).await.unwrap();
    let listed = repo(&scs_off).list_orders(&filter).await.unwrap();
    assert_eq!(count, 1, "count under standard_conforming_strings = off");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, p);
}

/// A NUL byte in the search term must not error: PostgreSQL text cannot
/// contain 0x00, so the bind would fail with `invalid byte sequence 0x00`
/// (a 500 for any HTTP caller). The plan strips NULs — the term searches
/// for its printable remainder in BOTH queries — and a term left empty
/// afterwards is no filter. Removing the strip reddens this pin.
#[tokio::test]
async fn nul_in_search_is_stripped_not_an_error() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let base = Utc::now();
    let tag = run_tag();
    let a = seed_order(
        &pool,
        customer,
        &format!("{tag}-NUL-ABC"),
        "a@flt.example",
        "confirmed",
        "paid",
        "pending",
        base,
    )
    .await;
    let _b = seed_order(
        &pool,
        customer,
        &format!("{tag}-NUL-OTHER"),
        "b@flt.example",
        "pending",
        "pending",
        "pending",
        base,
    )
    .await;

    // NUL inside the term: the printable remainder still matches.
    let filter = OrderFilter {
        customer_id: Some(customer),
        search: Some(format!("{tag}-NUL\0-ABC")),
        ..Default::default()
    };
    assert_parity(&pool, &filter, &[a], "search with embedded NUL").await;

    // NUL-only term: empty after stripping = no filter, like "" or None.
    let nul_only = OrderFilter {
        customer_id: Some(customer),
        search: Some("\0\0".into()),
        ..Default::default()
    };
    let none = OrderFilter {
        customer_id: Some(customer),
        ..Default::default()
    };
    assert_parity(&pool, &nul_only, &[a, _b], "search NUL-only").await;
    assert_parity(&pool, &none, &[a, _b], "search None (parity)").await;
}

/// Equal `created_at` rows must come back in a deterministic order:
/// `ORDER BY created_at DESC, id DESC`. Three rows share one timestamp and
/// are inserted in ASCENDING id order, so the physical (heap) order is the
/// reverse of the required output — dropping the id tie-break reddens this
/// pin on the first pass, and 20 consecutive runs must agree.
#[tokio::test]
async fn list_order_breaks_created_at_ties_by_id_desc() {
    let Some(pool) = pool().await else { return };
    let customer = seed_customer(&pool).await;
    let base = Utc::now();
    let tag = run_tag();

    // Draw three ids in strictly ascending order; insert in that order.
    let mut ids: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
    ids.sort();
    for (i, id) in ids.iter().enumerate() {
        sqlx::query(
            "INSERT INTO orders (id, order_number, customer_id, customer_email, currency, subtotal, total, \
             status, payment_status, fulfillment_status, created_at) \
             VALUES ($1, $2, $3, $4, 'USD', 20, 20, 'pending'::order_status, 'pending'::payment_status, \
             'pending'::fulfillment_status, $5)",
        )
        .bind(id)
        .bind(format!("{tag}-TIE-{i}"))
        .bind(customer)
        .bind(format!("tie{i}@flt.example"))
        .bind(base)
        .execute(&pool)
        .await
        .unwrap();
    }

    let filter = OrderFilter {
        customer_id: Some(customer),
        ..Default::default()
    };
    let mut expected = ids.clone();
    expected.reverse(); // id DESC
    let mut first: Option<Vec<Uuid>> = None;
    for run in 0..20 {
        let listed = repo(&pool).list_orders(&filter).await.unwrap();
        let got: Vec<Uuid> = listed.iter().map(|o| o.id).collect();
        assert_eq!(got, expected, "tie-break order on run {run}");
        if let Some(f) = &first {
            assert_eq!(&got, f, "order changed between runs {run}");
        } else {
            first = Some(got);
        }
    }
}
