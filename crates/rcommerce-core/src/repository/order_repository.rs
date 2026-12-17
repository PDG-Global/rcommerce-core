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

//! Order Repository
//!
//! Database repository for order-related operations following the repository pattern.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::{
    order::{FulfillmentStatus, Order, OrderItem, OrderStatus, PaymentStatus},
    Error, Result,
};

/// Order repository trait - database agnostic
#[async_trait]
pub trait OrderRepository: Send + Sync + 'static {
    /// Find order by ID
    async fn find_by_id(&self, id: Uuid) -> Result<Option<Order>>;

    /// Find order by order number
    async fn find_by_order_number(&self, order_number: &str) -> Result<Option<Order>>;

    /// List orders with filtering
    async fn list_orders(&self, filter: &OrderFilter) -> Result<Vec<Order>>;

    /// Count orders by filter
    async fn count_orders(&self, filter: &OrderFilter) -> Result<i64>;

    /// Create a new order
    async fn create_order(&self, order: &Order) -> Result<Order>;

    /// Update an order
    async fn update_order(&self, order: &Order) -> Result<Order>;

    /// Update order status
    async fn update_status(&self, id: Uuid, status: OrderStatus) -> Result<Order>;

    /// Update payment status
    async fn update_payment_status(&self, id: Uuid, status: PaymentStatus) -> Result<()>;

    /// Update fulfillment status
    async fn update_fulfillment_status(&self, id: Uuid, status: FulfillmentStatus) -> Result<()>;

    /// Delete an order
    async fn delete_order(&self, id: Uuid) -> Result<bool>;

    /// Get order items
    async fn get_order_items(&self, order_id: Uuid) -> Result<Vec<OrderItem>>;

    /// Create order item
    async fn create_order_item(&self, item: &OrderItem) -> Result<OrderItem>;

    /// Update order item
    async fn update_order_item(&self, item: &OrderItem) -> Result<OrderItem>;

    /// Get customer orders
    async fn get_customer_orders(
        &self,
        customer_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Order>>;

    /// Generate order number
    async fn generate_order_number(&self) -> Result<String>;
}

/// Filter parameters for listing orders
#[derive(Debug, Clone, Default)]
pub struct OrderFilter {
    pub customer_id: Option<Uuid>,
    pub status: Option<OrderStatus>,
    pub payment_status: Option<PaymentStatus>,
    pub fulfillment_status: Option<FulfillmentStatus>,
    pub date_from: Option<DateTime<Utc>>,
    pub date_to: Option<DateTime<Utc>>,
    /// Case-insensitive substring match on `order_number` OR
    /// `customer_email`. `%`, `_` and `\` in the term are matched literally
    /// (ILIKE with backslash escaping), so a search for "100%" finds order
    /// numbers containing "100%", not every order. An empty or
    /// whitespace-only string is treated as no filter (not as a match-all
    /// pattern), so it cannot drop rows if either column ever becomes
    /// nullable; surrounding whitespace in a non-empty term stays literal.
    /// NUL bytes are stripped (they cannot exist in a PostgreSQL text value
    /// and would fail the bind); a term left empty afterwards is no filter.
    /// Non-ASCII case-insensitivity follows the database collation: under
    /// `en_US.UTF-8` or ICU, `ÉMILE@` matches `émile@`; under `LC_CTYPE=C`
    /// it does not.
    pub search: Option<String>,
}

/// One bound filter value, in clause order. [`filter_plan`] produces the
/// clause text and this bind plan together, and both `list_orders` and
/// `count_orders` apply the same plan through [`bind_filter!`], so a filter
/// can never apply to one query and not the other (#104: count used to
/// honour only customer_id and status while list honoured six fields).
enum FilterBind {
    Customer(Uuid),
    Status(OrderStatus),
    Payment(PaymentStatus),
    Fulfillment(FulfillmentStatus),
    DateFrom(DateTime<Utc>),
    DateTo(DateTime<Utc>),
    Search(String),
}

/// Build the shared WHERE suffix (leading " AND ..." clauses, numbered
/// placeholders) and its bind plan for an order filter. One fixed field
/// order; the placeholder numbers and the plan are produced in the same
/// pass, so they cannot drift apart.
fn filter_plan(filter: &OrderFilter) -> (String, Vec<FilterBind>) {
    let mut sql = String::new();
    let mut binds = Vec::new();
    let mut idx = 0;
    if let Some(customer_id) = filter.customer_id {
        idx += 1;
        sql.push_str(&format!(" AND customer_id = ${idx}"));
        binds.push(FilterBind::Customer(customer_id));
    }
    if let Some(status) = &filter.status {
        idx += 1;
        sql.push_str(&format!(" AND status = ${idx}"));
        binds.push(FilterBind::Status(*status));
    }
    if let Some(payment_status) = &filter.payment_status {
        idx += 1;
        sql.push_str(&format!(" AND payment_status = ${idx}"));
        binds.push(FilterBind::Payment(*payment_status));
    }
    if let Some(fulfillment_status) = &filter.fulfillment_status {
        idx += 1;
        sql.push_str(&format!(" AND fulfillment_status = ${idx}"));
        binds.push(FilterBind::Fulfillment(*fulfillment_status));
    }
    if let Some(date_from) = filter.date_from {
        idx += 1;
        sql.push_str(&format!(" AND created_at >= ${idx}"));
        binds.push(FilterBind::DateFrom(date_from));
    }
    if let Some(date_to) = filter.date_to {
        idx += 1;
        sql.push_str(&format!(" AND created_at <= ${idx}"));
        binds.push(FilterBind::DateTo(date_to));
    }
    // Empty or whitespace-only term = no filter, not a match-all "%%"
    // pattern (which would silently drop rows with a NULL number/email if
    // those ever became nullable). NUL bytes are stripped first: they cannot
    // exist in a PostgreSQL text value, and binding one fails with `invalid
    // byte sequence 0x00` (a 500 for any HTTP caller); a term left empty
    // afterwards is no filter, like any empty term.
    let search_nul_free = filter.search.as_deref().map(|s| s.replace('\0', ""));
    if let Some(search) = search_nul_free.as_deref().filter(|s| !s.trim().is_empty()) {
        idx += 1;
        // Escape the LIKE metacharacters so the term matches literally, then
        // wrap it in % for a substring match. One placeholder reused for both
        // columns. No explicit ESCAPE clause: backslash is already the
        // LIKE/ILIKE default, and an ESCAPE '\' literal is a syntax error
        // under standard_conforming_strings = off.
        let escaped = search
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        sql.push_str(&format!(
            " AND (order_number ILIKE ${idx} OR customer_email ILIKE ${idx})"
        ));
        binds.push(FilterBind::Search(format!("%{escaped}%")));
    }
    (sql, binds)
}

/// Apply a [`filter_plan`] bind plan to a sqlx query. Works for both the
/// `query_as` (list) and `query_scalar` (count) shapes: every arm binds one
/// value and returns the same query type.
macro_rules! bind_filter {
    ($query:expr, $binds:expr) => {{
        let mut query = $query;
        for bind in $binds {
            query = match bind {
                FilterBind::Customer(v) => query.bind(v),
                FilterBind::Status(v) => query.bind(v),
                FilterBind::Payment(v) => query.bind(v),
                FilterBind::Fulfillment(v) => query.bind(v),
                FilterBind::DateFrom(v) => query.bind(v),
                FilterBind::DateTo(v) => query.bind(v),
                FilterBind::Search(v) => query.bind(v),
            };
        }
        query
    }};
}

/// PostgreSQL implementation of OrderRepository
pub struct PostgresOrderRepository {
    db: sqlx::PgPool,
}

impl PostgresOrderRepository {
    /// Create a new PostgreSQL order repository
    pub fn new(db: sqlx::PgPool) -> Self {
        Self { db }
    }
}

#[async_trait]
impl OrderRepository for PostgresOrderRepository {
    async fn find_by_id(&self, id: Uuid) -> Result<Option<Order>> {
        let order = sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.db)
            .await
            .map_err(|e| Error::Other(format!("Failed to fetch order: {}", e)))?;

        Ok(order)
    }

    async fn find_by_order_number(&self, order_number: &str) -> Result<Option<Order>> {
        let order = sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE order_number = $1")
            .bind(order_number)
            .fetch_optional(&self.db)
            .await
            .map_err(|e| Error::Other(format!("Failed to fetch order: {}", e)))?;

        Ok(order)
    }

    async fn list_orders(&self, filter: &OrderFilter) -> Result<Vec<Order>> {
        let (clauses, binds) = filter_plan(filter);
        // id DESC breaks created_at ties deterministically (the API route
        // already does this); without it, equal-timestamp rows come back in
        // unstable physical order across runs.
        let sql =
            format!("SELECT * FROM orders WHERE 1=1{clauses} ORDER BY created_at DESC, id DESC");
        let query = sqlx::query_as::<_, Order>(sqlx::AssertSqlSafe(sql.as_str()));
        let orders = bind_filter!(query, binds)
            .fetch_all(&self.db)
            .await
            .map_err(|e| Error::Other(format!("Failed to fetch orders: {}", e)))?;
        Ok(orders)
    }

    async fn count_orders(&self, filter: &OrderFilter) -> Result<i64> {
        let (clauses, binds) = filter_plan(filter);
        let sql = format!("SELECT COUNT(*) FROM orders WHERE 1=1{clauses}");
        let query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql.as_str()));
        let count = bind_filter!(query, binds)
            .fetch_one(&self.db)
            .await
            .map_err(|e| Error::Other(format!("Failed to count orders: {}", e)))?;
        Ok(count)
    }

    async fn create_order(&self, order: &Order) -> Result<Order> {
        let order = sqlx::query_as::<_, Order>(
            r#"
            INSERT INTO orders (
                id, order_number, customer_id, customer_email,
                billing_address_id, shipping_address_id,
                status, fulfillment_status, payment_status,
                currency, subtotal, tax_total, shipping_total, discount_total, total,
                notes, tags, metadata
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)
            RETURNING *
            "#,
        )
        .bind(order.id)
        .bind(&order.order_number)
        .bind(order.customer_id)
        .bind(&order.customer_email)
        .bind(order.billing_address_id)
        .bind(order.shipping_address_id)
        .bind(order.status)
        .bind(order.fulfillment_status)
        .bind(order.payment_status)
        .bind(&order.currency)
        .bind(order.subtotal)
        .bind(order.tax_total)
        .bind(order.shipping_total)
        .bind(order.discount_total)
        .bind(order.total)
        .bind(order.notes.as_ref())
        .bind(order.tags.clone().unwrap_or_default())
        .bind(&order.metadata)
        .fetch_one(&self.db)
        .await
        .map_err(|e| Error::Other(format!("Failed to create order: {}", e)))?;

        Ok(order)
    }

    async fn update_order(&self, order: &Order) -> Result<Order> {
        let order = sqlx::query_as::<_, Order>(
            r#"
            UPDATE orders 
            SET customer_email = $1,
                billing_address_id = $2,
                shipping_address_id = $3,
                status = $4,
                fulfillment_status = $5,
                payment_status = $6,
                subtotal = $7,
                tax_total = $8,
                shipping_total = $9,
                discount_total = $10,
                total = $11,
                notes = $12,
                tags = $13,
                metadata = $14,
                updated_at = NOW()
            WHERE id = $15
            RETURNING *
            "#,
        )
        .bind(&order.customer_email)
        .bind(order.billing_address_id)
        .bind(order.shipping_address_id)
        .bind(order.status)
        .bind(order.fulfillment_status)
        .bind(order.payment_status)
        .bind(order.subtotal)
        .bind(order.tax_total)
        .bind(order.shipping_total)
        .bind(order.discount_total)
        .bind(order.total)
        .bind(order.notes.as_ref())
        .bind(order.tags.clone().unwrap_or_default())
        .bind(&order.metadata)
        .bind(order.id)
        .fetch_one(&self.db)
        .await
        .map_err(|e| Error::Other(format!("Failed to update order: {}", e)))?;

        Ok(order)
    }

    async fn update_status(&self, id: Uuid, status: OrderStatus) -> Result<Order> {
        let order = sqlx::query_as::<_, Order>(
            "UPDATE orders SET status = $1::order_status, updated_at = NOW() WHERE id = $2 RETURNING *",
        )
        .bind(status)
        .bind(id)
        .fetch_one(&self.db)
        .await
        .map_err(|e| Error::Other(format!("Failed to update order status: {}", e)))?;

        Ok(order)
    }

    async fn update_payment_status(&self, id: Uuid, status: PaymentStatus) -> Result<()> {
        sqlx::query("UPDATE orders SET payment_status = $1, updated_at = NOW() WHERE id = $2")
            .bind(status)
            .bind(id)
            .execute(&self.db)
            .await
            .map_err(|e| Error::Other(format!("Failed to update payment status: {}", e)))?;

        Ok(())
    }

    async fn update_fulfillment_status(&self, id: Uuid, status: FulfillmentStatus) -> Result<()> {
        sqlx::query("UPDATE orders SET fulfillment_status = $1, updated_at = NOW() WHERE id = $2")
            .bind(status)
            .bind(id)
            .execute(&self.db)
            .await
            .map_err(|e| Error::Other(format!("Failed to update fulfillment status: {}", e)))?;

        Ok(())
    }

    async fn delete_order(&self, id: Uuid) -> Result<bool> {
        let result = sqlx::query("DELETE FROM orders WHERE id = $1")
            .bind(id)
            .execute(&self.db)
            .await
            .map_err(|e| Error::Other(format!("Failed to delete order: {}", e)))?;

        Ok(result.rows_affected() > 0)
    }

    async fn get_order_items(&self, order_id: Uuid) -> Result<Vec<OrderItem>> {
        let items = sqlx::query_as::<_, OrderItem>(
            "SELECT * FROM order_items WHERE order_id = $1 ORDER BY created_at",
        )
        .bind(order_id)
        .fetch_all(&self.db)
        .await
        .map_err(|e| Error::Other(format!("Failed to fetch order items: {}", e)))?;

        Ok(items)
    }

    async fn create_order_item(&self, item: &OrderItem) -> Result<OrderItem> {
        let item = sqlx::query_as::<_, OrderItem>(
            r#"
            INSERT INTO order_items (
                id, order_id, product_id, variant_id,
                quantity, price, subtotal, tax_amount, total,
                sku, name, variant_name, weight, metadata
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
            RETURNING *
            "#,
        )
        .bind(item.id)
        .bind(item.order_id)
        .bind(item.product_id)
        .bind(item.variant_id)
        .bind(item.quantity)
        .bind(item.price)
        .bind(item.subtotal)
        .bind(item.tax_amount)
        .bind(item.total)
        .bind(item.sku.as_ref())
        .bind(&item.name)
        .bind(item.variant_name.as_ref())
        .bind(item.weight)
        .bind(&item.metadata)
        .fetch_one(&self.db)
        .await
        .map_err(|e| Error::Other(format!("Failed to create order item: {}", e)))?;

        Ok(item)
    }

    async fn update_order_item(&self, item: &OrderItem) -> Result<OrderItem> {
        let item = sqlx::query_as::<_, OrderItem>(
            r#"
            UPDATE order_items 
            SET quantity = $1,
                price = $2,
                subtotal = $3,
                tax_amount = $4,
                total = $5,
                metadata = $6,
                updated_at = NOW()
            WHERE id = $7
            RETURNING *
            "#,
        )
        .bind(item.quantity)
        .bind(item.price)
        .bind(item.subtotal)
        .bind(item.tax_amount)
        .bind(item.total)
        .bind(&item.metadata)
        .bind(item.id)
        .fetch_one(&self.db)
        .await
        .map_err(|e| Error::Other(format!("Failed to update order item: {}", e)))?;

        Ok(item)
    }

    async fn get_customer_orders(
        &self,
        customer_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Order>> {
        let orders = sqlx::query_as::<_, Order>(
            "SELECT * FROM orders WHERE customer_id = $1 ORDER BY created_at DESC LIMIT $2 OFFSET $3"
        )
        .bind(customer_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.db)
        .await
        .map_err(|e| Error::Other(format!("Failed to fetch customer orders: {}", e)))?;

        Ok(orders)
    }

    async fn generate_order_number(&self) -> Result<String> {
        let prefix = "ORD";
        let timestamp = chrono::Utc::now().format("%Y%m%d");
        let random: u32 = rand::random();

        Ok(format!("{}-{}-{}", prefix, timestamp, random))
    }
}
