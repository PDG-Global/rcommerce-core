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

//! Order Service
//!
//! Manages order lifecycle with integrated tax calculation, inventory management,
//! and payment processing. Coordinates with TaxService for accurate tax computation.

use std::sync::Arc;

use rust_decimal::Decimal;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::inventory::InventoryService;
use crate::models::Address;
use crate::order::lifecycle::OrderEventDispatcher;
use crate::order::{
    CreateOrderItem, CreateOrderRequest, Order, OrderItem, OrderStatus, PaymentStatus,
};
use crate::payment::PaymentGateway;
use crate::repository::postgres::customer_repository::ADDRESS_COLUMNS;
use crate::repository::Database;
use crate::tax::{
    CustomerTaxInfo, TaxAddress, TaxCalculation, TaxContext, TaxService, TaxableItem,
    TransactionType, VatId,
};
use crate::{Error, Result};

/// Product details needed when building an order item snapshot.
struct ProductOrderDetails {
    title: String,
    variant_title: Option<String>,
    sku: Option<String>,
}

pub type PaymentGatewayResolver =
    Arc<dyn Fn(&str) -> Option<Arc<dyn PaymentGateway>> + Send + Sync>;

/// Order service with integrated tax calculation
pub struct OrderService {
    db: Database,
    payment_gateway: Box<dyn PaymentGateway>,
    payment_gateway_resolver: Option<PaymentGatewayResolver>,
    inventory_service: InventoryService,
    event_dispatcher: OrderEventDispatcher,
    tax_service: Option<Arc<dyn TaxService>>,
    /// Store code ([accounting].store_code) used to mint store-prefixed
    /// invoice numbers like "88-1024". None disables minting.
    store_code: Option<String>,
}

impl OrderService {
    /// Create a new order service
    pub fn new(
        db: Database,
        payment_gateway: Box<dyn PaymentGateway>,
        inventory_service: InventoryService,
        event_dispatcher: OrderEventDispatcher,
    ) -> Self {
        Self {
            db,
            payment_gateway,
            payment_gateway_resolver: None,
            inventory_service,
            event_dispatcher,
            tax_service: None,
            store_code: None,
        }
    }

    pub fn with_payment_gateway_resolver(mut self, resolver: PaymentGatewayResolver) -> Self {
        self.payment_gateway_resolver = Some(resolver);
        self
    }

    /// Set the store code used for store-prefixed invoice numbers
    /// (e.g. "88" produces "88-1024" via the order_invoice_seq sequence).
    pub fn with_store_code(mut self, store_code: Option<String>) -> Self {
        self.store_code = store_code.filter(|s| !s.is_empty());
        self
    }

    /// Add tax service for tax calculation
    pub fn with_tax_service(mut self, tax_service: Arc<dyn TaxService>) -> Self {
        self.tax_service = Some(tax_service);
        self
    }

    /// Create a new order with tax calculation
    pub async fn create_order(&self, request: CreateOrderRequest) -> Result<Order> {
        // Holds this call created but has not yet attached to an order.
        // They are released again if creation fails before the attach: a
        // reservation with no order is unreachable by every cancel path
        // and would otherwise hold its units until it expires (and an
        // expired hold that nothing sweeps still counts as held).
        let mut holds: Vec<(uuid::Uuid, i32)> = Vec::new();
        let result = self.create_order_inner(request, &mut holds).await;
        if result.is_err() {
            for (reservation_id, units) in &holds {
                if let Err(e) = self
                    .inventory_service
                    .release_reservation(*reservation_id, *units)
                    .await
                {
                    warn!(
                        "Failed to release orphaned hold {} after order creation failed: {}",
                        reservation_id, e
                    );
                }
            }
        }
        result
    }

    async fn create_order_inner(
        &self,
        request: CreateOrderRequest,
        holds: &mut Vec<(uuid::Uuid, i32)>,
    ) -> Result<Order> {
        info!("Creating order for customer {:?}", request.customer_id);
        // Validate customer if provided
        if let Some(customer_id) = request.customer_id {
            self.validate_customer(customer_id).await?;
        }

        // Validate addresses if provided
        if let Some(billing_id) = request.billing_address_id {
            self.validate_address(billing_id).await?;
        }

        if let Some(shipping_id) = request.shipping_address_id {
            self.validate_address(shipping_id).await?;
        }

        // Calculate taxes if tax service is available
        let tax_calculation = if let Some(ref _tax_service) = self.tax_service {
            // Try to get address info from metadata or use defaults
            let shipping_address = self.get_shipping_address_from_request(&request).await?;
            let billing_address = self.get_billing_address_from_request(&request).await?;
            let vat_id = request.metadata.get("vat_id").and_then(|v| v.as_str());

            match self
                .calculate_order_tax(
                    &request.items,
                    &shipping_address,
                    billing_address.as_ref(),
                    vat_id,
                    request.customer_id,
                )
                .await
            {
                Ok(calc) => Some(calc),
                Err(e) => {
                    warn!("Tax calculation failed, using provided tax_total: {}", e);
                    None
                }
            }
        } else {
            None
        };

        // Use calculated tax or fall back to provided values
        let tax_total = tax_calculation
            .as_ref()
            .map(|c| c.total_tax)
            .unwrap_or(request.tax_total);

        // Validate and reserve inventory for items
        let mut order_items = Vec::new();
        let mut subtotal = Decimal::ZERO;
        let mut total_item_tax = Decimal::ZERO;

        for item in request.items.iter() {
            // Fetch product/variant details and validate the product is active
            let details = self
                .get_product_order_details(item.product_id, item.variant_id)
                .await?;

            // Reserve inventory unless explicitly skipped (e.g. bundle parent lines).
            // Quantity counts PACKS; inventory is in UNITS, so reserve
            // quantity * pack_size with checked arithmetic (issue #49).
            let reservation_id = if item.skip_inventory_reservation {
                None
            } else {
                let units = i64::from(item.quantity)
                    .checked_mul(i64::from(item.pack_size))
                    .and_then(|u| i32::try_from(u).ok())
                    .ok_or_else(|| Error::validation("Quantity is too large"))?;
                let reservation = self
                    .inventory_service
                    .reserve_stock(crate::inventory::StockReservation::new(
                        item.product_id,
                        item.variant_id,
                        self.get_default_location_id().await?, // Support first active location
                        None, // Will be updated after order creation
                        units,
                        chrono::Utc::now() + chrono::Duration::minutes(30),
                    ))
                    .await?;
                holds.push((reservation.id, units));
                Some(reservation.id)
            };

            // Calculate item totals
            let item_subtotal = item.price * Decimal::from(item.quantity);

            // Use calculated tax for this item if available
            let item_tax = tax_calculation
                .as_ref()
                .and_then(|calc| {
                    calc.line_items
                        .iter()
                        .find(|li| li.item_id == item.product_id) // Match by product_id
                        .map(|li| li.tax_amount)
                })
                .unwrap_or(item.tax_amount);

            let item_total = item_subtotal + item_tax;

            subtotal += item_subtotal;
            total_item_tax += item_tax;

            // Create order item
            let order_item = OrderItem {
                id: Uuid::new_v4(),
                order_id: Uuid::nil(), // Will be updated
                product_id: item.product_id,
                variant_id: item.variant_id,
                quantity: item.quantity,
                price: item.price,
                subtotal: item_subtotal,
                tax_amount: item_tax,
                total: item_total,
                sku: details.sku,
                name: details.title,
                variant_name: details.variant_title,
                weight: None, // TODO: Fetch from product
                weight_unit: None,
                is_bundle_component: None,
                pack_size: item.pack_size,
                metadata: if let Some(reservation_id) = reservation_id {
                    serde_json::json!({
                        "reservation_id": reservation_id,
                    })
                } else {
                    serde_json::json!({})
                },
                created_at: chrono::Utc::now(),
            };

            order_items.push(order_item);
        }

        // Map product ids to the real order item ids for tax reporting
        // (first occurrence wins for duplicate products). Built before the
        // order_items vec is consumed below.
        let mut tax_item_id_map: Vec<(Uuid, Uuid)> = Vec::new();
        for oi in &order_items {
            if !tax_item_id_map.iter().any(|(pid, _)| *pid == oi.product_id) {
                tax_item_id_map.push((oi.product_id, oi.id));
            }
        }

        // Calculate shipping tax
        let _shipping_tax = tax_calculation
            .as_ref()
            .map(|c| c.shipping_tax)
            .unwrap_or_default();

        // Total includes: subtotal + item tax + shipping + shipping tax - discount
        let total = subtotal + tax_total + request.shipping_total - request.discount_total;

        // Generate order number
        let order_number = self.generate_order_number().await?;

        // Create order
        let order_id = Uuid::new_v4();
        let order = sqlx::query_as::<_, Order>(
            r#"
            INSERT INTO orders (
                id, order_number, customer_id, customer_email,
                billing_address_id, shipping_address_id,
                billing_address, shipping_address,
                status, fulfillment_status, payment_status,
                currency, subtotal, tax_total, shipping_total, discount_total, total,
                notes, tags, metadata,
                coupon_code, coupon_id,
                invoice_number, test
            )
            VALUES (
                $1, $2, $3, $4,
                $5, $6,
                $7, $8,
                'pending', 'pending', 'pending',
                $9, $10, $11, $12, $13, $14,
                $15, $16, $17,
                $20, $21,
                CASE WHEN $18 = '' THEN NULL
                     ELSE $18 || '-' || nextval('order_invoice_seq') END,
                $19
            )
            RETURNING *
            "#,
        )
        .bind(order_id)
        .bind(order_number)
        .bind(request.customer_id)
        .bind(request.customer_email)
        .bind(request.billing_address_id)
        .bind(request.shipping_address_id)
        .bind(&request.billing_address)
        .bind(&request.shipping_address)
        .bind(request.currency)
        .bind(subtotal)
        .bind(tax_total)
        .bind(request.shipping_total)
        .bind(request.discount_total)
        .bind(total)
        .bind(request.notes)
        .bind(request.tags.unwrap_or_default())
        .bind(request.metadata)
        .bind(self.store_code.clone().unwrap_or_default())
        .bind(request.test)
        .bind(request.coupon_code)
        .bind(request.coupon_id)
        .fetch_one(self.db.pool())
        .await?;

        // Create order items
        for mut item in order_items {
            item.order_id = order_id;

            // Check for reservation before moving metadata
            let reservation_id: Option<Uuid> =
                if let serde_json::Value::Object(ref map) = &item.metadata {
                    map.get("reservation_id")
                        .and_then(|v| v.as_str())
                        .and_then(|s| Uuid::parse_str(s).ok())
                } else {
                    None
                };

            sqlx::query(
                r#"
                INSERT INTO order_items (
                    id, order_id, product_id, variant_id,
                    title, variant_title, sku,
                    quantity, price, subtotal, tax_amount, total,
                    weight, metadata, pack_size
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
                "#,
            )
            .bind(item.id)
            .bind(item.order_id)
            .bind(item.product_id)
            .bind(item.variant_id)
            .bind(&item.name)
            .bind(&item.variant_name)
            .bind(&item.sku)
            .bind(item.quantity)
            .bind(item.price)
            .bind(item.subtotal)
            .bind(item.tax_amount)
            .bind(item.total)
            .bind(item.weight)
            .bind(&item.metadata)
            .bind(item.pack_size)
            .execute(self.db.pool())
            .await?;

            // Update reservation reference if found
            if let Some(reservation_id) = reservation_id {
                sqlx::query("UPDATE stock_reservations SET order_id = $1 WHERE id = $2")
                    .bind(order_id)
                    .bind(reservation_id)
                    .execute(self.db.pool())
                    .await?;
                // The order can now release it through the normal cancel
                // path; it must not be released by the failure cleanup.
                holds.retain(|(id, _)| *id != reservation_id);
            }
        }

        // Record tax transaction for reporting if tax was calculated
        if let (Some(tax_service), Some(calculation)) = (&self.tax_service, tax_calculation) {
            if let Err(e) = tax_service
                .record_tax_transaction(order_id, &calculation, &tax_item_id_map)
                .await
            {
                warn!("Failed to record tax transaction: {}", e);
                // Don't fail order creation if tax recording fails
            }
        }

        // Dispatch order created event
        self.event_dispatcher.order_created(&order).await?;

        info!(
            "Order created: id={}, number={}, total={}",
            order_id, order.order_number, total
        );

        Ok(order)
    }

    /// Calculate tax for order items
    async fn calculate_order_tax(
        &self,
        items: &[CreateOrderItem],
        shipping_address: &Address,
        billing_address: Option<&Address>,
        vat_id: Option<&str>,
        customer_id: Option<Uuid>,
    ) -> Result<TaxCalculation> {
        let tax_service = self
            .tax_service
            .as_ref()
            .ok_or_else(|| Error::not_implemented("Tax service not configured"))?;

        // Convert order items to taxable items, resolving the real product/variant names
        let mut taxable_items = Vec::with_capacity(items.len());
        for item in items {
            let details = self
                .get_product_order_details(item.product_id, item.variant_id)
                .await?;

            taxable_items.push(TaxableItem {
                id: item.product_id, // Use product_id as item id for matching
                product_id: item.product_id,
                quantity: item.quantity,
                unit_price: item.price,
                total_price: item.price * Decimal::from(item.quantity),
                tax_category_id: None, // TODO: Get from product
                is_digital: false,     // TODO: Get from product
                title: details.title,
                sku: details.sku,
            });
        }

        // Build tax context
        let tax_context = TaxContext {
            customer: CustomerTaxInfo {
                customer_id,
                is_tax_exempt: false, // TODO: Check customer exemptions
                vat_id: vat_id.and_then(|v| VatId::parse(v).ok()),
                exemptions: vec![],
            },
            shipping_address: address_to_tax_address(shipping_address),
            billing_address: billing_address
                .map(address_to_tax_address)
                .unwrap_or_else(|| address_to_tax_address(shipping_address)),
            currency: crate::models::Currency::USD, // TODO: Get from request
            transaction_type: if vat_id.is_some() {
                TransactionType::B2B
            } else {
                TransactionType::B2C
            },
        };

        // Calculate tax
        let calculation = tax_service
            .calculate_tax(&taxable_items, &tax_context)
            .await?;

        debug!(
            "Order tax calculated: total_tax={}, items={}",
            calculation.total_tax,
            calculation.line_items.len()
        );

        Ok(calculation)
    }

    /// Get shipping address from request (from metadata or database)
    async fn get_shipping_address_from_request(
        &self,
        request: &CreateOrderRequest,
    ) -> Result<Address> {
        if let Some(address_id) = request.shipping_address_id {
            let address = sqlx::query_as::<_, Address>(sqlx::AssertSqlSafe(format!(
                "SELECT {ADDRESS_COLUMNS} FROM addresses WHERE id = $1"
            )))
            .bind(address_id)
            .fetch_optional(self.db.pool())
            .await?;

            if let Some(addr) = address {
                return Ok(addr);
            }
        }

        // Return a default address if none found
        Ok(create_default_address())
    }

    /// Get billing address from request
    async fn get_billing_address_from_request(
        &self,
        request: &CreateOrderRequest,
    ) -> Result<Option<Address>> {
        if let Some(address_id) = request.billing_address_id {
            let address = sqlx::query_as::<_, Address>(sqlx::AssertSqlSafe(format!(
                "SELECT {ADDRESS_COLUMNS} FROM addresses WHERE id = $1"
            )))
            .bind(address_id)
            .fetch_optional(self.db.pool())
            .await?;

            return Ok(address);
        }

        Ok(None)
    }

    /// Get order by ID
    pub async fn get_order(&self, order_id: Uuid) -> Result<Option<OrderDetail>> {
        let order = sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = $1")
            .bind(order_id)
            .fetch_optional(self.db.pool())
            .await?;

        let order = match order {
            Some(o) => o,
            None => return Ok(None),
        };

        let items = self.get_order_items(order_id).await?;

        Ok(Some(OrderDetail {
            order: order.clone(),
            items,
        }))
    }

    /// The most recent order created for a cart. Checkout writes the cart id
    /// into `orders.metadata->>'cart_id'`; used to make checkout idempotent
    /// per cart so a client retry cannot mint a second order/payment.
    pub async fn find_latest_by_cart_id(&self, cart_id: Uuid) -> Result<Option<Order>> {
        let order = sqlx::query_as::<_, Order>(
            "SELECT * FROM orders WHERE metadata->>'cart_id' = $1 \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(cart_id.to_string())
        .fetch_optional(self.db.pool())
        .await?;

        Ok(order)
    }

    /// Gateway payment id (intent id) of the most recently recorded payment
    /// for an order, used to re-query the gateway on checkout replays.
    pub async fn latest_payment_gateway_id(&self, order_id: Uuid) -> Result<Option<String>> {
        let id: Option<String> = sqlx::query_scalar(
            "SELECT gateway_payment_id FROM payments WHERE order_id = $1 \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(order_id)
        .fetch_optional(self.db.pool())
        .await?;

        Ok(id)
    }

    /// List orders with filtering
    pub async fn list_orders(&self, filter: super::OrderFilter) -> Result<Vec<Order>> {
        // Delegate to the repository: the hand-rolled query here used to
        // honour only customer_id and status, silently dropping
        // payment_status, fulfillment_status, the date range and
        // order_number (#132, sibling of #104). The repository's filter
        // plan is shared with count_orders and pinned against a real
        // database in tests/order_filter_count.rs.
        //
        // Field mapping: created_after/before -> date_from/to.
        // order_number goes through the repository's `search`
        // (case-insensitive substring on order_number OR customer_email):
        // a substring rather than exact match, chosen so partial order
        // numbers work the way the admin UI's search box does.
        let repo = crate::repository::order_repository::PostgresOrderRepository::new(
            self.db.pool().clone(),
        );
        let repo_filter = crate::repository::order_repository::OrderFilter {
            customer_id: filter.customer_id,
            status: filter.status,
            payment_status: filter.payment_status,
            fulfillment_status: filter.fulfillment_status,
            date_from: filter.created_after,
            date_to: filter.created_before,
            search: filter.order_number,
        };
        crate::repository::order_repository::OrderRepository::list_orders(&repo, &repo_filter).await
    }

    /// Update order status
    pub async fn update_order_status(
        &self,
        order_id: Uuid,
        new_status: OrderStatus,
    ) -> Result<Order> {
        // Get current order
        let order = self
            .get_order(order_id)
            .await?
            .ok_or_else(|| Error::not_found("Order not found"))?;

        // Validate transition
        if !Self::is_valid_status_transition(order.order.status, new_status) {
            return Err(Error::validation(format!(
                "Invalid status transition from {:?} to {:?}",
                order.order.status, new_status
            )));
        }

        // Update status
        let updated_order = sqlx::query_as::<_, Order>(
            "UPDATE orders SET status = $1::order_status, updated_at = NOW() WHERE id = $2 RETURNING *",
        )
        .bind(new_status)
        .bind(order_id)
        .fetch_one(self.db.pool())
        .await?;

        // Dispatch status change event
        self.event_dispatcher
            .order_status_changed(&updated_order, order.order.status)
            .await?;

        Ok(updated_order)
    }

    /// Process payment for an order
    pub async fn process_payment(
        &self,
        order_id: Uuid,
        payment_method: crate::payment::CreatePaymentRequest,
    ) -> Result<crate::payment::Payment> {
        // Get order
        let order = self
            .get_order(order_id)
            .await?
            .ok_or_else(|| Error::not_found("Order not found"))?;

        // Check if already paid
        if order.order.payment_status == PaymentStatus::Paid {
            return Err(Error::validation("Order already paid"));
        }

        // Create payment via gateway
        let payment = self.payment_gateway.create_payment(payment_method).await?;

        // Confirm payment
        let confirmed_payment = self.payment_gateway.confirm_payment(&payment.id).await?;

        // Update order payment status
        let new_payment_status = match confirmed_payment.status {
            crate::payment::PaymentStatus::Succeeded => PaymentStatus::Paid,
            crate::payment::PaymentStatus::Failed => PaymentStatus::Failed,
            _ => PaymentStatus::Pending,
        };

        sqlx::query("UPDATE orders SET payment_status = $1, updated_at = NOW() WHERE id = $2")
            .bind(new_payment_status)
            .bind(order_id)
            .execute(self.db.pool())
            .await?;

        // If payment succeeded, update order status
        if new_payment_status == PaymentStatus::Paid {
            self.update_order_status(order_id, OrderStatus::Confirmed)
                .await?;
        }

        // Commit inventory reservations
        self.commit_inventory_reservations(order_id).await?;

        Ok(confirmed_payment)
    }

    /// Mark an order as paid after a successful external payment and commit inventory.
    pub async fn confirm_order_after_payment(&self, order_id: Uuid) -> Result<OrderDetail> {
        self.confirm_order_after_payment_transition(order_id)
            .await
            .map(|(detail, _)| detail)
    }

    pub async fn confirm_order_after_payment_transition(
        &self,
        order_id: Uuid,
    ) -> Result<(OrderDetail, bool)> {
        let updated = sqlx::query_as::<_, Order>(
            r#"
            UPDATE orders
            SET status = 'confirmed',
                payment_status = 'paid',
                updated_at = NOW()
            WHERE id = $1 AND status = 'pending'
            RETURNING *
            "#,
        )
        .bind(order_id)
        .fetch_optional(self.db.pool())
        .await?;
        let transitioned = updated.is_some();
        let order = match updated {
            Some(order) => order,
            None => {
                sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = $1")
                    .bind(order_id)
                    .fetch_one(self.db.pool())
                    .await?
            }
        };

        if let Err(e) = self.record_coupon_usage(&order).await {
            warn!(
                "Failed to record coupon usage for order {}: {}",
                order_id, e
            );
        }

        self.commit_inventory_reservations(order_id).await?;
        let items = self.get_order_items(order_id).await?;

        Ok((OrderDetail { order, items }, transitioned))
    }
    ///
    /// Record coupon usage for a newly confirmed order (idempotent).
    ///
    /// Runs at payment confirmation — not at order creation — so abandoned
    /// orders never burn single-use codes. Safe to call from racing paths
    /// (the Airwallex webhook vs the confirm endpoint): the INSERT is guarded
    /// by NOT EXISTS on the order_id, so exactly one usage row is written and
    /// usage_count increments once. Failures are logged, never propagated.
    async fn record_coupon_usage(&self, order: &Order) -> Result<()> {
        use rust_decimal::Decimal;

        if order.discount_total <= Decimal::ZERO {
            return Ok(());
        }

        // Resolve the coupon: prefer the id persisted on the order, then the
        // code, then (for orders created before the coupon was persisted on
        // the order row) the cart's coupon code via the order's cart_id
        // metadata, backfilling the order row defensively.
        let mut coupon_id = order.coupon_id;
        let mut coupon_code = order.coupon_code.clone();

        if coupon_code.is_none() {
            if let Some(code) = self.cart_coupon_code_for_order(order).await? {
                sqlx::query(
                    "UPDATE orders SET coupon_code = $1, updated_at = NOW() \
                     WHERE id = $2 AND coupon_code IS NULL",
                )
                .bind(&code)
                .bind(order.id)
                .execute(self.db.pool())
                .await?;
                coupon_code = Some(code);
            }
        }

        if coupon_id.is_none() {
            if let Some(ref code) = coupon_code {
                coupon_id =
                    sqlx::query_scalar::<_, uuid::Uuid>("SELECT id FROM coupons WHERE code = $1")
                        .bind(code)
                        .fetch_optional(self.db.pool())
                        .await?;
            }
        }

        let Some(coupon_id) = coupon_id else {
            if coupon_code.is_some() {
                warn!(
                    "Order {} has discount {} and coupon code {:?} but no matching coupon; \
                     usage not recorded",
                    order.id, order.discount_total, coupon_code
                );
            }
            return Ok(());
        };

        let inserted = sqlx::query(
            r#"
            INSERT INTO coupon_usages (id, coupon_id, customer_id, order_id, discount_amount, used_at)
            SELECT $1, $2, $3, $4, $5, NOW()
            WHERE NOT EXISTS (SELECT 1 FROM coupon_usages WHERE order_id = $4)
            "#,
        )
        .bind(uuid::Uuid::new_v4())
        .bind(coupon_id)
        .bind(order.customer_id)
        .bind(order.id)
        .bind(order.discount_total)
        .execute(self.db.pool())
        .await?;

        if inserted.rows_affected() > 0 {
            sqlx::query(
                "UPDATE coupons SET usage_count = usage_count + 1, updated_at = NOW() WHERE id = $1",
            )
            .bind(coupon_id)
            .execute(self.db.pool())
            .await?;
            info!(
                "Recorded coupon usage: coupon={} order={} amount={}",
                coupon_id, order.id, order.discount_total
            );
        }

        Ok(())
    }

    /// Coupon code of the cart this order was checked out from, if any.
    async fn cart_coupon_code_for_order(&self, order: &Order) -> Result<Option<String>> {
        let cart_id = order
            .metadata
            .get("cart_id")
            .and_then(|v| v.as_str())
            .and_then(|s| uuid::Uuid::parse_str(s).ok());
        let Some(cart_id) = cart_id else {
            return Ok(None);
        };
        let code: Option<String> =
            sqlx::query_scalar("SELECT coupon_code FROM carts WHERE id = $1")
                .bind(cart_id)
                .fetch_optional(self.db.pool())
                .await?;
        Ok(code)
    }

    /// Cancel orders that stayed `pending` with an unfinished payment for
    /// longer than the given cutoff, releasing their inventory via the normal
    /// cancellation path. Returns the cancelled order IDs; per-order failures
    /// are logged and skipped.
    pub async fn cancel_abandoned_orders(&self, older_than_minutes: u64) -> Result<Vec<Uuid>> {
        // Enum columns need explicit casts; make_interval's `mins` argument
        // is integer, so clamp to i32 range.
        const ABANDONED_ORDERS_SQL: &str = "SELECT id FROM orders \
             WHERE draft = false AND status = 'pending'::order_status \
               AND payment_status IN ('pending'::payment_status, 'failed'::payment_status) \
               AND created_at < NOW() - make_interval(mins => $1)";

        let candidates: Vec<Uuid> = sqlx::query_scalar(ABANDONED_ORDERS_SQL)
            .bind(older_than_minutes.min(i32::MAX as u64) as i32)
            .fetch_all(self.db.pool())
            .await?;

        let mut cancelled = Vec::new();
        for id in candidates {
            match self
                .cancel_order(id, "Abandoned: payment not completed".to_string())
                .await
            {
                Ok(_) => {
                    info!("Auto-cancelled abandoned order {}", id);
                    cancelled.push(id);
                }
                Err(e) => {
                    warn!("Failed to auto-cancel abandoned order {}: {}", id, e);
                }
            }
        }
        Ok(cancelled)
    }

    /// Cancel an order: release its stock, refund or void its payment, and
    /// mark it canceled
    ///
    /// Cancellations of one order (customer, payment gateway, abandoned-order
    /// sweep) never overlap: a call made while another is in progress fails
    /// validation at once, and one made after it finds the order canceled, so
    /// the stock is released and the payment refunded once. The guard is a
    /// transaction-level advisory lock on its own connection, taken without
    /// waiting (a waiting call would hold a pooled connection the running one
    /// may need), and not a row lock, since the cancellation itself updates the
    /// order through the pool.
    pub async fn cancel_order(&self, order_id: Uuid, reason: String) -> Result<Order> {
        self.cancel_order_with_outcome(order_id, reason)
            .await
            .map(|outcome| outcome.order)
    }

    /// [`cancel_order`](Self::cancel_order), also reporting the refund (or
    /// void) the cancellation issued, if any, so callers can say money moved
    pub async fn cancel_order_with_outcome(
        &self,
        order_id: Uuid,
        reason: String,
    ) -> Result<CancelOutcome> {
        let mut guard = self.db.pool().begin().await?;
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtext($1))")
            .bind(format!("rcommerce:cancel_order:{}", order_id))
            .fetch_one(&mut *guard)
            .await?;
        if !acquired {
            return Err(Error::validation(
                "A cancellation of this order is already in progress",
            ));
        }
        let result = self.cancel_order_locked(order_id, reason).await;
        // Nothing was written through this transaction; ending it frees the lock
        guard.rollback().await?;
        result
    }

    /// The cancellation itself; callers hold the order's cancel lock
    async fn cancel_order_locked(&self, order_id: Uuid, reason: String) -> Result<CancelOutcome> {
        // Get order
        let order = self
            .get_order(order_id)
            .await?
            .ok_or_else(|| Error::not_found("Order not found"))?;

        // Check if can be canceled
        if !self.can_cancel_order(&order.order) {
            return Err(Error::validation(
                "Order cannot be canceled in current status",
            ));
        }

        // Release inventory reservations
        self.release_inventory_reservations(order_id).await?;

        // Update cancellation reason in metadata first (before reason is consumed)
        sqlx::query("UPDATE orders SET metadata = jsonb_set(metadata, '{cancellation_reason}', $1) WHERE id = $2")
            .bind(serde_json::json!(&reason))
            .bind(order_id)
            .execute(self.db.pool())
            .await?;

        // Process refund if payment was captured
        let mut refund = None;
        if order.order.payment_status == PaymentStatus::Paid {
            // Refund what is left through the same locked path the refund
            // routes use: the remainder is read under the payment's FOR
            // UPDATE lock, so a cancel cannot race a refund into asking the
            // gateway twice for the same money.
            match self
                .process_refund_locked(order_id, None, reason.clone())
                .await?
            {
                RefundLockedOutcome::Refunded {
                    refund: r,
                    fully_refunded: true,
                } => {
                    refund = Some(r);
                    // The payment row already reads refunded; the order's
                    // label must follow. Targeted update only: status,
                    // stock and the restock walk belong to the cancel flow.
                    sqlx::query(
                        "UPDATE orders SET payment_status = 'refunded', updated_at = NOW() WHERE id = $1",
                    )
                    .bind(order_id)
                    .execute(self.db.pool())
                    .await?;
                }
                RefundLockedOutcome::Refunded {
                    refund: r,
                    fully_refunded: false,
                } => refund = Some(r),
                RefundLockedOutcome::NothingLeft => info!(
                    "Order {} already fully refunded; cancel issues no refund",
                    order_id
                ),
            }
        } else if order.order.payment_status == PaymentStatus::Authorized {
            // Attempt to void/cancel the authorized (uncaptured) payment via the
            // gateway. The legacy gateway trait has no dedicated void operation, so
            // a refund request is used; a failure here must not block cancellation.
            match self.process_refund(order_id, None, reason.clone()).await {
                Ok(voided) => {
                    info!("Voided authorized payment for canceled order {}", order_id);
                    refund = Some(voided);
                }
                Err(e) => warn!(
                    "Failed to void authorized payment for order {}: {}",
                    order_id, e
                ),
            }
        } else if order.order.payment_status == PaymentStatus::Pending {
            // Money is still in flight (the customer may be mid-3-D Secure):
            // cancel the live intent at the gateway so it cannot complete
            // after the order is gone. A failure here must not block
            // cancellation — the late-completion path refunds any payment
            // that lands on a cancelled order.
            match self.cancel_inflight_payment(order_id).await {
                Ok(true) => info!(
                    "Cancelled in-flight payment intent for canceled order {}",
                    order_id
                ),
                Ok(false) => {}
                Err(e) => warn!(
                    "Failed to cancel in-flight payment for order {}: {}",
                    order_id, e
                ),
            }
        }

        // Update order status
        let canceled_order = self
            .update_order_status(order_id, OrderStatus::Canceled)
            .await?;

        Ok(CancelOutcome {
            order: canceled_order,
            refund,
        })
    }

    /// Refund a paid (or authorized) order through the payment gateway.
    /// Only a fully settled refund restocks items and marks the order refunded.
    pub async fn refund_order(
        &self,
        order_id: Uuid,
        amount: Option<Decimal>,
        reason: String,
    ) -> Result<Order> {
        self.refund_order_with_outcome(order_id, amount, reason)
            .await
            .map(RefundOutcome::into_order)
    }

    /// [`refund_order`](Self::refund_order), also reporting whether this call
    /// issued a refund or found the order already refunded (no gateway call)
    pub async fn refund_order_with_outcome(
        &self,
        order_id: Uuid,
        amount: Option<Decimal>,
        reason: String,
    ) -> Result<RefundOutcome> {
        let detail = self
            .get_order(order_id)
            .await?
            .ok_or_else(|| Error::not_found("Order not found"))?;

        if detail.order.payment_status == PaymentStatus::Refunded {
            return Ok(RefundOutcome::AlreadyRefunded(detail.order));
        }
        let payment_already_refunded = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM payments WHERE order_id = $1 AND status = 'refunded')",
        )
        .bind(order_id)
        .fetch_one(self.db.pool())
        .await?;
        if payment_already_refunded {
            self.reconcile_order_refund(order_id).await?;
            return self
                .get_order(order_id)
                .await?
                .map(|detail| RefundOutcome::AlreadyRefunded(detail.order))
                .ok_or_else(|| Error::not_found("Order not found"));
        }

        // Only orders with captured or authorized funds can be refunded
        match detail.order.payment_status {
            PaymentStatus::Paid | PaymentStatus::Authorized => {}
            _ => {
                return Err(Error::validation(
                    "Order payment is not in a refundable state",
                ));
            }
        }

        // The remainder check, the gateway call and the refund record run
        // under one FOR UPDATE lock; see process_refund_locked.
        let refund = match self
            .process_refund_locked(order_id, amount, reason.clone())
            .await?
        {
            RefundLockedOutcome::Refunded { refund, .. } => refund,
            RefundLockedOutcome::NothingLeft => {
                return Err(Error::validation("Nothing left to refund"));
            }
        };
        let fully_refunded = self.reconcile_order_refund(order_id).await?;
        let refunded_order = self
            .get_order(order_id)
            .await?
            .map(|detail| detail.order)
            .ok_or_else(|| Error::not_found("Order not found"))?;

        info!(
            "Refund processed: order={}, amount={}, refund_id={}, fully_refunded={}",
            order_id, refund.amount, refund.id, fully_refunded
        );
        if fully_refunded {
            self.event_dispatcher
                .order_refunded(&refunded_order, refund.id.clone(), refund.amount, reason)
                .await?;
        }

        Ok(RefundOutcome::Refunded {
            order: refunded_order,
            refund,
        })
    }

    pub async fn reconcile_order_refund(&self, order_id: Uuid) -> Result<bool> {
        let fully_refunded = sqlx::query_scalar::<_, bool>(
            r#"
            SELECT p.status = 'refunded'
               AND COALESCE((
                   SELECT SUM(r.amount) FROM refunds r
                   WHERE r.payment_id = p.id AND r.status = 'refunded'
               ), 0) >= p.amount
            FROM payments p
            WHERE p.order_id = $1
            ORDER BY p.created_at DESC
            LIMIT 1
            "#,
        )
        .bind(order_id)
        .fetch_optional(self.db.pool())
        .await?
        .unwrap_or(false);
        if !fully_refunded {
            return Ok(false);
        }

        let location_id = self.get_default_location_id().await?;
        let items = self.get_order_items(order_id).await?;
        let mut transaction = self.db.pool().begin().await?;
        let claimed = sqlx::query_scalar::<_, Uuid>(
            "UPDATE orders SET status = 'refunded', payment_status = 'refunded', updated_at = NOW() \
             WHERE id = $1 AND status NOT IN ('refunded', 'cancelled') RETURNING id",
        )
        .bind(order_id)
        .fetch_optional(&mut *transaction)
        .await?;
        if claimed.is_none() {
            // Already refunded: nothing to do. Cancelled: the walk must stay
            // out (cancel owns status and stock), but the label still catches
            // up — a refund pending at cancel that settles now lands here.
            sqlx::query(
                "UPDATE orders SET payment_status = 'refunded', updated_at = NOW()                  WHERE id = $1 AND status = 'cancelled' AND payment_status <> 'refunded'",
            )
            .bind(order_id)
            .execute(self.db.pool())
            .await?;
            return Ok(false);
        }

        // Release every committed OR ACTIVE reservation for the order once,
        // each with its own quantity (an order can have several lines for the
        // same product and variant). ACTIVE holds are released too (#128): the
        // walk only runs for a fully-refunded order, so a remaining hold must
        // not survive the refund — and releasing it under the walk's row lock
        // closes the commit-during-refund race (a commit racing the refund
        // either precedes the snapshot, so the release restocks it, or follows
        // the flip to released, so commit's status='active' guard no-ops).
        // The products bump and the stock movement are recorded HERE, per
        // released reservation, so they stay consistent with the levels
        // restock even when two lines share a product and only one carries a
        // reservation. Track which product/variant keys have any reservation row.
        let order_reservations = sqlx::query_as::<_, crate::inventory::StockReservation>(
            "SELECT * FROM stock_reservations WHERE order_id = $1 ORDER BY product_id, variant_id, location_id, id",
        )
        .bind(order_id)
        .fetch_all(&mut *transaction)
        .await?;
        // #124: lock every product this refund will touch BEFORE any
        // reservation/level write, in sorted order so two refunds sharing
        // products cannot deadlock each other. The refund then takes
        // product→(reservation→)level like every other writer; without this
        // the restock took level→product and could deadlock an admin stock
        // edit or an import holding the product lock. A product deleted
        // mid-refund (permanent DELETE) has no row to lock: skip it, matching
        // the per-item product_type lookups below (its level and reservation
        // rows cascade-deleted with it).
        let mut lock_ids: Vec<Uuid> = items
            .iter()
            .map(|i| i.product_id)
            .chain(order_reservations.iter().map(|r| r.product_id))
            .collect();
        lock_ids.sort_unstable();
        lock_ids.dedup();
        for product_id in lock_ids {
            sqlx::query("SELECT id FROM products WHERE id = $1 FOR NO KEY UPDATE")
                .bind(product_id)
                .fetch_optional(&mut *transaction)
                .await?;
        }
        let mut reserved_keys = std::collections::HashSet::new();
        for res in &order_reservations {
            reserved_keys.insert((res.product_id, res.variant_id));
        }

        // ONE sorted pass over every level key this refund writes (#124
        // review): reservation releases and legacy-fallback restocks used to
        // run as two separate loops, so a refund with a reservation on one
        // product and a legacy line on another took level rows in two phases
        // and could still oppose a fulfilment's single sorted pass (40P01).
        // Sort both action kinds by the level key — product, variant (NULLs
        // last, matching the reservation SELECTs' ORDER BY), location — so
        // every level lock this transaction takes follows one global order.
        enum RestockAction {
            Release(crate::inventory::StockReservation),
            Legacy(crate::order::OrderItem),
        }
        // Level-key grouping key: product, variant (NULLs last, matching the
        // reservation SELECTs' ORDER BY), location — the first four components
        // of the sort key below.
        fn group_key(
            product_id: Uuid,
            variant_id: Option<Uuid>,
            location_id: Uuid,
        ) -> (Uuid, bool, Uuid, Uuid) {
            (
                product_id,
                variant_id.is_none(),
                variant_id.unwrap_or_default(),
                location_id,
            )
        }
        let mut actions: Vec<RestockAction> = order_reservations
            .into_iter()
            .filter(|r| {
                matches!(
                    r.status,
                    crate::inventory::ReservationStatus::Committed
                        | crate::inventory::ReservationStatus::Active
                )
            })
            .map(RestockAction::Release)
            .chain(items.into_iter().map(RestockAction::Legacy))
            .collect();
        actions.sort_unstable_by_key(|a| match a {
            RestockAction::Release(r) => (
                group_key(r.product_id, r.variant_id, r.location_id),
                0u8,
                r.id,
            ),
            RestockAction::Legacy(i) => (
                group_key(i.product_id, i.variant_id, location_id),
                1u8,
                i.id,
            ),
        });
        // #128 review: lock each level-key group's reservation rows (id order)
        // BEFORE the group's first level write. The walk holds its level locks
        // to the end of the transaction, so acquiring a later reservation row
        // while holding an earlier restock's level row cycles with a commit or
        // expiry release that holds that reservation and wants the level
        // (refund holds L from R1's restock and waits for R2; commit holds R2
        // and waits for L -> 40P01). Pre-locking the group makes those writers
        // queue on a reservation row before holding anything the walk wants.
        // The rows stay locked for the per-item re-reads below (same
        // transaction), so no status can change between pre-lock and release.
        let action_key = |a: &RestockAction| match a {
            RestockAction::Release(r) => group_key(r.product_id, r.variant_id, r.location_id),
            RestockAction::Legacy(i) => group_key(i.product_id, i.variant_id, location_id),
        };
        let mut prelocks: Vec<Option<Vec<Uuid>>> = vec![None; actions.len()];
        let mut g = 0;
        while g < actions.len() {
            let key = action_key(&actions[g]);
            let mut ids = Vec::new();
            let mut h = g;
            while h < actions.len() && action_key(&actions[h]) == key {
                if let RestockAction::Release(r) = &actions[h] {
                    ids.push(r.id);
                }
                h += 1;
            }
            if !ids.is_empty() {
                prelocks[g] = Some(ids);
            }
            g = h;
        }
        for (idx, action) in actions.into_iter().enumerate() {
            if let Some(ids) = &prelocks[idx] {
                sqlx::query(
                    "SELECT id FROM stock_reservations WHERE id = ANY($1) ORDER BY id FOR UPDATE",
                )
                .bind(ids)
                .fetch_all(&mut *transaction)
                .await?;
            }
            let res = match action {
                RestockAction::Release(res) => res,
                RestockAction::Legacy(item) => {
                    // order_items.product_id is ON DELETE SET NULL: a deleted product
                    // leaves NULL here. Skip the item instead of failing the refund.
                    let product_type: Option<String> =
                        sqlx::query_scalar("SELECT product_type::text FROM products WHERE id = $1")
                            .bind(item.product_id)
                            .fetch_optional(&mut *transaction)
                            .await?;
                    let Some(product_type) = product_type else {
                        continue;
                    };
                    if product_type == "bundle" {
                        continue;
                    }
                    // Restock from the order item's pack_size SNAPSHOT, not current
                    // product values: editing the pack size after the order must not
                    // change how many units a refund returns (issue #49).
                    let units = i64::from(item.quantity)
                        .checked_mul(i64::from(item.pack_size))
                        .and_then(|u| i32::try_from(u).ok())
                        .ok_or_else(|| Error::validation("Refund quantity is too large"))?;

                    // LEGACY FALLBACK — remove in the single-source step: only an item
                    // with no reservation row in ANY status (legacy/admin-created orders)
                    // restocks here. Reservation-backed items were handled in the release
                    // arm; an already released/fulfilled claim restocks nothing, so
                    // a refund after a cancel or fulfillment cannot restock twice.
                    let key = (item.product_id, item.variant_id);
                    if reserved_keys.contains(&key) {
                        continue;
                    }
                    // One upsert: the NULL-safe unique index (migration 028) turns a
                    // concurrent first restock into an add on the existing row instead
                    // of a second level row. The conflict target must match the index
                    // expression exactly.
                    sqlx::query(
                "INSERT INTO inventory_levels (id, product_id, variant_id, location_id, available_quantity, incoming_quantity) \
                 VALUES ($1, $2, $3, $4, $5, 0) \
                 ON CONFLICT (product_id, COALESCE(variant_id, '00000000-0000-0000-0000-000000000000'), location_id) \
                 DO UPDATE SET available_quantity = inventory_levels.available_quantity + EXCLUDED.available_quantity, \
                               updated_at = NOW()",
            )
            .bind(Uuid::new_v4())
            .bind(item.product_id)
            .bind(item.variant_id)
            .bind(location_id)
            .bind(units)
            .execute(&mut *transaction)
            .await?;
                    sqlx::query(
                "UPDATE products SET inventory_quantity = inventory_quantity + $1, updated_at = NOW() WHERE id = $2",
            )
            .bind(units)
            .bind(item.product_id)
            .execute(&mut *transaction)
            .await?;
                    sqlx::query(
                "INSERT INTO stock_movements (id, product_id, variant_id, location_id, quantity, movement_type, reference) \
                 VALUES ($1, $2, $3, $4, $5, 'in', 'order_refund')",
            )
            .bind(Uuid::new_v4())
            .bind(item.product_id)
            .bind(item.variant_id)
            .bind(location_id)
            .bind(units)
            .execute(&mut *transaction)
            .await?;
                    continue;
                }
            };
            let released = self
                .inventory_service
                .release_reservation_on(res.id, res.quantity, &mut transaction)
                .await?;
            // Mirror exactly the units the release moved under its row lock
            // (the requested quantity clamped to the claim's remainder), not
            // the snapshot read before the lock.
            if released.units_moved == 0 {
                continue;
            }
            // The product may have been deleted (permanent DELETE): skip the
            // products bump and movement rather than failing the whole refund.
            let product_type: Option<String> =
                sqlx::query_scalar("SELECT product_type::text FROM products WHERE id = $1")
                    .bind(res.product_id)
                    .fetch_optional(&mut *transaction)
                    .await?;
            let Some(product_type) = product_type else {
                continue;
            };
            if product_type == "bundle" {
                continue;
            }
            sqlx::query(
                "UPDATE products SET inventory_quantity = inventory_quantity + $1, updated_at = NOW() WHERE id = $2",
            )
            .bind(released.units_moved)
            .bind(res.product_id)
            .execute(&mut *transaction)
            .await?;
            sqlx::query(
                "INSERT INTO stock_movements (id, product_id, variant_id, location_id, quantity, movement_type, reference) \
                 VALUES ($1, $2, $3, $4, $5, 'in', 'order_refund')",
            )
            .bind(Uuid::new_v4())
            .bind(res.product_id)
            .bind(res.variant_id)
            .bind(res.location_id)
            .bind(released.units_moved)
            .execute(&mut *transaction)
            .await?;
        }

        transaction.commit().await?;
        Ok(true)
    }

    /// Fulfill an order
    pub async fn fulfill_order(&self, order_id: Uuid) -> Result<crate::order::Fulfillment> {
        // Get order
        let order = self
            .get_order(order_id)
            .await?
            .ok_or_else(|| Error::not_found("Order not found"))?;

        // Check if can be fulfilled
        if order.order.status != OrderStatus::Confirmed {
            return Err(Error::validation(
                "Order must be confirmed before fulfillment",
            ));
        }

        // Create fulfillment record
        let fulfillment_id = Uuid::new_v4();
        let fulfillment = sqlx::query_as::<_, crate::order::Fulfillment>(
            r#"
            INSERT INTO fulfillments (id, order_id, status, tracking_number, tracking_url, tracking_company)
            VALUES ($1, $2, 'processing', NULL, NULL, NULL)
            RETURNING *
            "#
        )
        .bind(fulfillment_id)
        .bind(order_id)
        .fetch_one(self.db.pool())
        .await?;

        // Update order fulfillment status
        sqlx::query("UPDATE orders SET fulfillment_status = 'processing' WHERE id = $1")
            .bind(order_id)
            .execute(self.db.pool())
            .await?;

        // Fulfillment ends the committed reservations' claim on stock: the
        // goods leave, so reserved_quantity drops (available unchanged) and
        // the reservations become 'fulfilled'.
        self.fulfill_inventory_reservations(order_id).await?;

        // Dispatch fulfillment created event
        self.event_dispatcher
            .fulfillment_created(&fulfillment)
            .await?;

        Ok(fulfillment)
    }

    // Helper methods

    async fn validate_customer(&self, customer_id: Uuid) -> Result<()> {
        sqlx::query("SELECT 1 FROM customers WHERE id = $1")
            .bind(customer_id)
            .fetch_optional(self.db.pool())
            .await?
            .ok_or_else(|| Error::not_found("Customer not found"))?;

        Ok(())
    }

    async fn validate_address(&self, address_id: Uuid) -> Result<()> {
        sqlx::query("SELECT 1 FROM addresses WHERE id = $1")
            .bind(address_id)
            .fetch_optional(self.db.pool())
            .await?
            .ok_or_else(|| Error::not_found("Address not found"))?;

        Ok(())
    }

    async fn get_product_order_details(
        &self,
        product_id: Uuid,
        variant_id: Option<Uuid>,
    ) -> Result<ProductOrderDetails> {
        if let Some(variant_id) = variant_id {
            let row = sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
                r#"
                SELECT p.title, v.title, v.sku
                FROM products p
                JOIN product_variants v ON p.id = v.product_id
                WHERE p.id = $1 AND p.is_active = true AND v.id = $2
                "#,
            )
            .bind(product_id)
            .bind(variant_id)
            .fetch_optional(self.db.pool())
            .await?
            .ok_or_else(|| Error::not_found("Product or variant not found"))?;

            Ok(ProductOrderDetails {
                title: row.0,
                variant_title: row.1,
                sku: row.2,
            })
        } else {
            let row = sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT title, sku FROM products WHERE id = $1 AND is_active = true",
            )
            .bind(product_id)
            .fetch_optional(self.db.pool())
            .await?
            .ok_or_else(|| Error::not_found("Product not found or inactive"))?;

            Ok(ProductOrderDetails {
                title: row.0,
                variant_title: None,
                sku: row.1,
            })
        }
    }

    async fn get_order_items(&self, order_id: Uuid) -> Result<Vec<crate::order::OrderItem>> {
        let items = sqlx::query_as::<_, crate::order::OrderItem>(
            "SELECT * FROM order_items WHERE order_id = $1 ORDER BY created_at",
        )
        .bind(order_id)
        .fetch_all(self.db.pool())
        .await?;

        Ok(items)
    }

    /// Whether a gateway payment id was recorded for this order (at checkout)
    pub async fn payment_belongs_to_order(
        &self,
        order_id: Uuid,
        gateway_payment_id: &str,
    ) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM payments WHERE order_id = $1 AND gateway_payment_id = $2)",
        )
        .bind(order_id)
        .bind(gateway_payment_id)
        .fetch_one(self.db.pool())
        .await?)
    }

    /// Record a payment for an order (idempotent on gateway + transaction id)
    pub async fn record_payment(
        &self,
        order_id: Uuid,
        payment: &crate::payment::Payment,
    ) -> Result<()> {
        use crate::payment::PaymentStatus;

        let status = match payment.status {
            PaymentStatus::Succeeded => "paid",
            PaymentStatus::Pending | PaymentStatus::Processing => "pending",
            PaymentStatus::Failed => "failed",
            PaymentStatus::Canceled => "cancelled",
            PaymentStatus::Refunded => "refunded",
            PaymentStatus::Disputed => "pending",
        };

        sqlx::query(
            r#"
            INSERT INTO payments (
                order_id, amount, currency, status, gateway,
                gateway_payment_id, payment_method, card_last_four, card_brand, processed_at, test
            )
            SELECT $1, $2, UPPER($3)::currency, $4::payment_status, $5, $6, 'credit_card', $7, $8, NOW(),
                   (SELECT test FROM orders WHERE id = $1)
            WHERE NOT EXISTS (
                SELECT 1 FROM payments WHERE gateway = $5 AND gateway_payment_id = $6
            )
            "#,
        )
        .bind(order_id)
        .bind(payment.amount)
        .bind(&payment.currency)
        .bind(status)
        .bind(&payment.gateway)
        .bind(&payment.transaction_id)
        .bind(&payment.card_last_four)
        .bind(&payment.card_brand)
        .execute(self.db.pool())
        .await?;

        Ok(())
    }

    fn is_valid_status_transition(from: OrderStatus, to: OrderStatus) -> bool {
        use OrderStatus::*;

        match (from, to) {
            // Can go from pending to confirmed (payment received)
            (Pending, Confirmed) => true,
            // Can go from confirmed to processing (being prepared)
            (Confirmed, Processing) => true,
            // Can go from processing to shipped (sent to customer)
            (Processing, Shipped) => true,
            // Processing can be put on hold and resumed — the lifecycle
            // table (lifecycle::can_transition_to) and the admin dropdown
            // both allow it; this table used to lack any path into
            // OnHold, so the admin action always failed validation
            // (#143). OnHold -> Canceled is covered by the wildcard
            // below, as in the lifecycle table.
            (Processing, OnHold) => true,
            (OnHold, Processing) => true,
            // Can go from shipped to delivered (customer received)
            (Shipped, Delivered) => true,
            // Can go from delivered to completed (all done)
            (Delivered, Completed) => true,
            // Can cancel from most states
            (_, Canceled) => true,
            // Can refund from paid states
            (_, Refunded) => true,
            // Otherwise invalid
            _ => false,
        }
    }

    fn can_cancel_order(&self, order: &Order) -> bool {
        use OrderStatus::*;

        matches!(order.status, Pending | Confirmed | Processing)
    }

    async fn generate_order_number(&self) -> Result<String> {
        // Simple incrementing order number
        // In production, use a more sophisticated system
        let prefix = "ORD";
        let timestamp = chrono::Utc::now().format("%Y%m%d");
        let random: u32 = rand::random();

        Ok(format!("{}-{}-{}", prefix, timestamp, random))
    }

    async fn get_default_location_id(&self) -> Result<Uuid> {
        // Use the first active inventory location as the default fulfillment location.
        let existing = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM inventory_locations WHERE is_active = true ORDER BY created_at LIMIT 1",
        )
        .fetch_optional(self.db.pool())
        .await?;

        if let Some(id) = existing {
            return Ok(id);
        }

        // No location exists (e.g. legacy DB that pre-dates the default
        // warehouse migration) — create one rather than failing order
        // creation, mirroring the checkout service's behaviour.
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO inventory_locations (id, name, code) VALUES ($1, 'Default Warehouse', $2)",
        )
        .bind(id)
        .bind(format!("MAIN-{}", &id.to_string()[..8]))
        .execute(self.db.pool())
        .await?;
        Ok(id)
    }

    async fn commit_inventory_reservations(&self, order_id: Uuid) -> Result<()> {
        let reservations = sqlx::query_as::<_, crate::inventory::StockReservation>(
            "SELECT * FROM stock_reservations WHERE order_id = $1 AND status = 'active' ORDER BY product_id, variant_id, location_id, id",
        )
        .bind(order_id)
        .fetch_all(self.db.pool())
        .await?;

        for reservation in reservations {
            self.inventory_service
                .commit_reservation(reservation.id)
                .await?;
        }

        Ok(())
    }

    async fn release_inventory_reservations(&self, order_id: Uuid) -> Result<()> {
        let reservations = sqlx::query_as::<_, crate::inventory::StockReservation>(
            "SELECT * FROM stock_reservations WHERE order_id = $1 AND status IN ('active', 'committed') ORDER BY product_id, variant_id, location_id, id"
        )
        .bind(order_id)
        .fetch_all(self.db.pool())
        .await?;

        for reservation in reservations {
            self.inventory_service
                .release_reservation(reservation.id, reservation.quantity)
                .await?;
        }

        Ok(())
    }

    /// End the committed reservations' claim on stock when the order is
    /// fulfilled: reserved_quantity drops by the fulfilled units (available
    /// unchanged) and the reservations become 'fulfilled'.
    async fn fulfill_inventory_reservations(&self, order_id: Uuid) -> Result<()> {
        let reservations = sqlx::query_as::<_, crate::inventory::StockReservation>(
            "SELECT * FROM stock_reservations WHERE order_id = $1 AND status = 'committed' ORDER BY product_id, variant_id, location_id, id",
        )
        .bind(order_id)
        .fetch_all(self.db.pool())
        .await?;

        for reservation in reservations {
            self.inventory_service
                .fulfill_reservation(reservation.id, reservation.quantity)
                .await?;
        }

        Ok(())
    }

    /// Issue a refund against an order's latest refundable payment under
    /// that payment's FOR UPDATE lock: the remainder check, the gateway
    /// call and the refund record happen in one transaction, so concurrent
    /// refunders (either refund route, or a cancel) cannot both pass the
    /// check and both reach the gateway. `amount` None means "everything
    /// left". Shared by the order-refund route and order cancellation.
    async fn process_refund_locked(
        &self,
        order_id: Uuid,
        amount: Option<Decimal>,
        reason: String,
    ) -> Result<RefundLockedOutcome> {
        // The remainder check, the gateway call and the refund record run
        // inside ONE transaction that holds a FOR UPDATE lock on the
        // payment row: two concurrent refunds cannot both pass the check
        // and both reach the gateway (up to twice the payment before this).
        // The row lock also serialises against the webhook's
        // reconcile_refund, which locks the same row. Never ask the gateway
        // for more than is left: a lenient gateway would let real money
        // out, and the audit row and refund e-mail are written from what
        // was asked. An unbounded ("full") refund means everything left,
        // mirroring the cancel path.
        let mut tx = self.db.pool().begin().await?;
        let payment = sqlx::query_as::<_, RefundablePaymentRow>(
            r#"
            SELECT id, gateway, gateway_payment_id, currency::text AS currency_text
            FROM payments
            WHERE order_id = $1
              AND gateway_payment_id IS NOT NULL
              AND status IN ('paid', 'authorized')
            ORDER BY created_at DESC
            LIMIT 1
            FOR UPDATE
            "#,
        )
        .bind(order_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Error::validation("No refundable payment found for order"))?;

        if let Some(a) = amount {
            if a <= Decimal::ZERO {
                return Err(Error::validation("Refund amount must be positive"));
            }
        }
        let remaining =
            crate::payment::refundable_remainder_for_payment(&mut *tx, payment.id).await?;
        let amount = match (remaining, amount) {
            (Some(remaining), Some(a)) if a > remaining => {
                return Err(Error::validation(
                    "Refund amount exceeds the refundable remainder",
                ));
            }
            (Some(_), Some(a)) => a,
            (Some(remaining), None) if remaining <= Decimal::ZERO => {
                return Ok(RefundLockedOutcome::NothingLeft);
            }
            (Some(remaining), None) => remaining,
            // Unreachable: the FOR UPDATE select above found the payment.
            (None, _) => return Err(Error::validation("No refundable payment found for order")),
        };

        let gateway_payment_id = payment.gateway_payment_id.clone();
        info!(
            "Refunding payment {} (gateway: {}) for order {}: {}",
            gateway_payment_id, payment.gateway, order_id, reason
        );
        let refund = if let Some(resolve) = &self.payment_gateway_resolver {
            let gateway = resolve(&payment.gateway).ok_or_else(|| {
                Error::payment_error(format!(
                    "Stored payment gateway '{}' is not configured",
                    payment.gateway
                ))
            })?;
            gateway
                .refund_payment(&gateway_payment_id, Some(amount), &reason)
                .await?
        } else {
            self.payment_gateway
                .refund_payment(&gateway_payment_id, Some(amount), &reason)
                .await?
        };

        // Record the refund; skip if a row with the same gateway refund id
        // exists (e.g. a webhook raced us to it).
        let refund_status = match refund.status {
            crate::payment::RefundStatus::Succeeded => "refunded",
            crate::payment::RefundStatus::Failed => "failed",
            _ => "pending",
        };
        let settled_at = match refund.status {
            crate::payment::RefundStatus::Succeeded => Some(refund.created_at),
            _ => None,
        };
        sqlx::query(
            r#"
            INSERT INTO refunds (id, payment_id, order_id, amount, currency, reason, status,
                                 gateway_refund_id, settled_at, created_at, updated_at)
            SELECT $1, $2, $3, $4, UPPER($5)::currency, $6, $7::payment_status, $8, $9, NOW(), NOW()
            WHERE NOT EXISTS (SELECT 1 FROM refunds WHERE gateway_refund_id = $8)
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(payment.id)
        .bind(order_id)
        .bind(refund.amount)
        .bind(&refund.currency)
        .bind(&reason)
        .bind(refund_status)
        .bind(&refund.id)
        .bind(settled_at)
        .execute(&mut *tx)
        .await?;

        let settled: Decimal = sqlx::query_scalar(
            "SELECT COALESCE(SUM(amount), 0) FROM refunds WHERE payment_id = $1 AND status = 'refunded'",
        )
        .bind(payment.id)
        .fetch_one(&mut *tx)
        .await?;
        let payment_amount: Decimal =
            sqlx::query_scalar("SELECT amount FROM payments WHERE id = $1")
                .bind(payment.id)
                .fetch_one(&mut *tx)
                .await?;
        let fully_refunded = settled >= payment_amount;
        if fully_refunded {
            sqlx::query(
                "UPDATE payments SET status = 'refunded', updated_at = NOW() WHERE id = $1",
            )
            .bind(payment.id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(RefundLockedOutcome::Refunded {
            refund,
            fully_refunded,
        })
    }

    /// Cancel the order's in-flight payment intent at the gateway. Used when
    /// an order is cancelled while its money is still moving (e.g. the
    /// customer is mid-3-D Secure): the intent must not complete after the
    /// order is gone. Returns whether an intent was found and cancelled.
    async fn cancel_inflight_payment(&self, order_id: Uuid) -> Result<bool> {
        let payment = sqlx::query_as::<_, RefundablePaymentRow>(
            r#"
            SELECT id, gateway, gateway_payment_id, currency::text AS currency_text
            FROM payments
            WHERE order_id = $1
              AND gateway_payment_id IS NOT NULL
              AND status IN ('pending', 'authorized')
            ORDER BY created_at DESC
            LIMIT 1
            "#,
        )
        .bind(order_id)
        .fetch_optional(self.db.pool())
        .await?;
        let Some(payment) = payment else {
            return Ok(false);
        };
        if let Some(resolve) = &self.payment_gateway_resolver {
            let gateway = resolve(&payment.gateway).ok_or_else(|| {
                Error::payment_error(format!(
                    "Stored payment gateway '{}' is not configured",
                    payment.gateway
                ))
            })?;
            gateway.cancel_payment(&payment.gateway_payment_id).await?;
        } else {
            self.payment_gateway
                .cancel_payment(&payment.gateway_payment_id)
                .await?;
        }
        // The intent is gone: the row must not read as a live charge.
        sqlx::query("UPDATE payments SET status = 'cancelled', updated_at = NOW() WHERE id = $1")
            .bind(payment.id)
            .execute(self.db.pool())
            .await?;
        Ok(true)
    }

    /// Refund (or void) the most recent paid/authorized payment recorded for an
    /// order, using the gateway transaction id stored on the payment record.
    async fn process_refund(
        &self,
        order_id: Uuid,
        amount: Option<Decimal>,
        reason: String,
    ) -> Result<crate::payment::Refund> {
        // Find the latest refundable payment record for this order
        let payment = sqlx::query_as::<_, RefundablePaymentRow>(
            r#"
            SELECT id, gateway, gateway_payment_id, currency::text AS currency_text
            FROM payments
            WHERE order_id = $1
              AND gateway_payment_id IS NOT NULL
              AND status IN ('paid', 'authorized')
            ORDER BY created_at DESC
            LIMIT 1
            "#,
        )
        .bind(order_id)
        .fetch_optional(self.db.pool())
        .await?
        .ok_or_else(|| Error::validation("No refundable payment found for order"))?;

        let gateway_payment_id = payment.gateway_payment_id.clone();

        info!(
            "Refunding payment {} (gateway: {}) for order {}: {}",
            gateway_payment_id, payment.gateway, order_id, reason
        );

        let refund = if let Some(resolve) = &self.payment_gateway_resolver {
            let gateway = resolve(&payment.gateway).ok_or_else(|| {
                Error::payment_error(format!(
                    "Stored payment gateway '{}' is not configured",
                    payment.gateway
                ))
            })?;
            gateway
                .refund_payment(&gateway_payment_id, amount, &reason)
                .await?
        } else {
            self.payment_gateway
                .refund_payment(&gateway_payment_id, amount, &reason)
                .await?
        };

        // Record the refund so order detail APIs and accounting exports can
        // report it; skip if a row with the same gateway refund id exists
        // (e.g. a webhook raced us to it).
        let refund_status = match refund.status {
            crate::payment::RefundStatus::Succeeded => "refunded",
            crate::payment::RefundStatus::Failed => "failed",
            _ => "pending",
        };
        let settled_at = match refund.status {
            crate::payment::RefundStatus::Succeeded => Some(refund.created_at),
            _ => None,
        };
        sqlx::query(
            r#"
            INSERT INTO refunds (id, payment_id, order_id, amount, currency, reason, status,
                                 gateway_refund_id, settled_at, created_at, updated_at)
            SELECT $1, $2, $3, $4, UPPER($5)::currency, $6, $7::payment_status, $8, $9, NOW(), NOW()
            WHERE NOT EXISTS (SELECT 1 FROM refunds WHERE gateway_refund_id = $8)
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(payment.id)
        .bind(order_id)
        .bind(refund.amount)
        .bind(&refund.currency)
        .bind(&reason)
        .bind(refund_status)
        .bind(&refund.id)
        .bind(settled_at)
        .execute(self.db.pool())
        .await?;

        let settled: Decimal = sqlx::query_scalar(
            "SELECT COALESCE(SUM(amount), 0) FROM refunds WHERE payment_id = $1 AND status = 'refunded'",
        )
        .bind(payment.id)
        .fetch_one(self.db.pool())
        .await?;
        let payment_amount: Decimal =
            sqlx::query_scalar("SELECT amount FROM payments WHERE id = $1")
                .bind(payment.id)
                .fetch_one(self.db.pool())
                .await?;
        if settled >= payment_amount {
            sqlx::query(
                "UPDATE payments SET status = 'refunded', updated_at = NOW() WHERE id = $1",
            )
            .bind(payment.id)
            .execute(self.db.pool())
            .await?;
        }

        Ok(refund)
    }
}

/// What [`OrderService::process_refund_locked`] did.
#[derive(Debug)]
enum RefundLockedOutcome {
    /// The gateway refund went through and is recorded; `fully_refunded` is
    /// the helper's own settled-vs-amount test, so callers need not recompute
    Refunded {
        refund: crate::payment::Refund,
        fully_refunded: bool,
    },
    /// Refunded + pending refunds already cover the payment; nothing was asked
    NothingLeft,
}

/// What [`OrderService::cancel_order_with_outcome`] did
#[derive(Debug, Clone)]
pub struct CancelOutcome {
    /// The order after cancellation
    pub order: Order,
    /// Refund (paid orders) or void (authorized orders) issued through the
    /// gateway by this cancellation; None when no money moved
    pub refund: Option<crate::payment::Refund>,
}

/// What [`OrderService::refund_order_with_outcome`] did
#[derive(Debug, Clone)]
pub enum RefundOutcome {
    /// This call issued a refund through the gateway
    Refunded {
        order: Order,
        refund: crate::payment::Refund,
    },
    /// The order or its payment was already refunded; no gateway call was
    /// made (the order status may have been reconciled)
    AlreadyRefunded(Order),
}

impl RefundOutcome {
    /// The order after the call
    pub fn into_order(self) -> Order {
        match self {
            RefundOutcome::Refunded { order, .. } | RefundOutcome::AlreadyRefunded(order) => order,
        }
    }
}

/// Payment row eligible for refund via the order refund path.
#[derive(Debug, sqlx::FromRow)]
struct RefundablePaymentRow {
    id: Uuid,
    gateway: String,
    gateway_payment_id: String,
    currency_text: String,
}

#[async_trait::async_trait]
impl crate::services::Service for OrderService {
    async fn health_check(&self) -> Result<()> {
        // Check database connectivity
        let _ = sqlx::query("SELECT 1").fetch_one(self.db.pool()).await?;
        Ok(())
    }
}

/// Order detail with related data
#[derive(Debug, Clone)]
pub struct OrderDetail {
    pub order: Order,
    pub items: Vec<OrderItem>,
}

/// Convert Address to TaxAddress
fn address_to_tax_address(address: &Address) -> TaxAddress {
    TaxAddress {
        country_code: address.country.clone(),
        region_code: address.state.clone(),
        postal_code: Some(address.zip.clone()),
        city: Some(address.city.clone()),
    }
}

/// Create a default address for tax calculation fallback
fn create_default_address() -> Address {
    Address {
        id: Uuid::nil(),
        customer_id: Uuid::nil(),
        first_name: "Default".to_string(),
        last_name: "Address".to_string(),
        company: None,
        phone: None,
        address1: "123 Default St".to_string(),
        address2: None,
        city: "Los Angeles".to_string(),
        state: Some("CA".to_string()),
        country: "US".to_string(),
        zip: "90210".to_string(),
        is_default_shipping: false,
        is_default_billing: false,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_abandoned_orders_sql_uses_enum_casts() {
        // The sweeper query must cast string literals against the enum
        // columns; plain string binds against order_status/payment_status
        // fail at runtime (see the earlier enum-cast fixes).
        let src = include_str!("service.rs");
        let query = src
            .split("ABANDONED_ORDERS_SQL")
            .nth(1)
            .expect("sweeper SQL not found");
        assert!(
            query.contains("'pending'::order_status"),
            "status cast missing"
        );
        assert!(
            query.contains("'pending'::payment_status")
                && query.contains("'failed'::payment_status"),
            "payment_status casts missing"
        );
    }

    use super::*;

    #[test]
    fn test_service_transition_table_on_hold() {
        // #143: the service table must agree with the lifecycle table on
        // the OnHold paths or the admin's on_hold action always fails
        // validation.
        use OrderStatus::*;
        assert!(OrderService::is_valid_status_transition(Processing, OnHold));
        assert!(OrderService::is_valid_status_transition(OnHold, Processing));
        assert!(OrderService::is_valid_status_transition(OnHold, Canceled));
        // And it must NOT have widened: no skipping Pending -> Shipped.
        assert!(!OrderService::is_valid_status_transition(Pending, Shipped));
        assert!(!OrderService::is_valid_status_transition(OnHold, Shipped));
    }

    #[test]
    fn test_is_valid_status_transition() {
        // Test the OrderStatus transitions directly without needing a database
        use OrderStatus::*;

        assert!(Pending.can_transition_to(Confirmed));
        assert!(Confirmed.can_transition_to(Processing));
        assert!(Processing.can_transition_to(Shipped));
        assert!(!Pending.can_transition_to(Shipped));
        assert!(Pending.can_transition_to(Canceled));
        assert!(Shipped.can_transition_to(Delivered));
        assert!(Delivered.can_transition_to(Completed));
        assert!(!Completed.can_transition_to(Canceled));
    }

    #[test]
    fn test_address_conversion() {
        let address = Address {
            id: Uuid::new_v4(),
            customer_id: Uuid::new_v4(),
            first_name: "John".to_string(),
            last_name: "Doe".to_string(),
            company: None,
            phone: None,
            address1: "123 Main St".to_string(),
            address2: None,
            city: "Berlin".to_string(),
            state: Some("BE".to_string()),
            country: "DE".to_string(),
            zip: "10115".to_string(),
            is_default_shipping: true,
            is_default_billing: true,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };

        let tax_addr = address_to_tax_address(&address);
        assert_eq!(tax_addr.country_code, "DE");
        assert_eq!(tax_addr.region_code, Some("BE".to_string()));
        assert_eq!(tax_addr.postal_code, Some("10115".to_string()));
    }
}
