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

pub mod agnostic;
pub mod dunning;
pub mod gateways;

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "mock-gateway"))]
mod mock;
#[cfg(any(test, feature = "mock-gateway"))]
pub use mock::MockPaymentGateway;

use async_trait::async_trait;
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::models::Address;
use crate::Error;
use crate::Result;
use serde::{Deserialize, Serialize};

/// Payment gateway trait
#[async_trait]
pub trait PaymentGateway: Send + Sync {
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;

    /// Create a payment intent/session
    async fn create_payment(&self, request: CreatePaymentRequest) -> Result<PaymentSession>;

    /// Confirm a payment
    async fn confirm_payment(&self, payment_id: &str) -> Result<Payment>;

    /// Capture a payment
    async fn capture_payment(&self, payment_id: &str, amount: Option<Decimal>) -> Result<Payment>;

    /// Refund a payment
    async fn refund_payment(
        &self,
        payment_id: &str,
        amount: Option<Decimal>,
        reason: &str,
    ) -> Result<Refund>;

    /// Cancel a payment that has not completed (an in-flight intent). Used
    /// when an order is cancelled while its money is still moving: without
    /// it the intent can still complete afterwards and leave a charge for
    /// goods the shop no longer owes. Gateways without a cancel say so.
    async fn cancel_payment(&self, _payment_id: &str) -> Result<()> {
        Err(Error::payment_error(
            "cancel_payment not supported by this gateway",
        ))
    }

    /// Get payment details
    async fn get_payment(&self, payment_id: &str) -> Result<Payment>;

    /// Handle webhook
    async fn handle_webhook(&self, payload: &[u8], signature: &str) -> Result<WebhookEvent>;

    /// Create a customer at the gateway (e.g. an Airwallex customer to hold
    /// stored-card consents). Returns the gateway's customer id.
    async fn create_customer(&self, _email: &str, _name: &str) -> Result<String> {
        Err(Error::payment_error(
            "create_customer not supported by this gateway",
        ))
    }

    /// Create a stored-card payment consent for merchant-initiated charges.
    async fn create_payment_consent(
        &self,
        _gateway_customer_id: &str,
        _card: CardDetails,
        _merchant_trigger_reason: &str,
    ) -> Result<ConsentCreation> {
        Err(Error::payment_error(
            "create_payment_consent not supported by this gateway",
        ))
    }
}

/// Result of creating a stored-card payment consent
#[derive(Debug, Clone)]
pub struct ConsentCreation {
    pub consent_id: String,
    pub client_secret: String,
}

/// Create payment request
#[derive(Debug, Clone)]
pub struct CreatePaymentRequest {
    pub amount: Decimal,
    pub currency: String,
    pub order_id: Uuid,
    pub customer_id: Option<Uuid>,
    pub customer_email: String,
    pub payment_method: PaymentMethod,
    pub billing_address: Option<Address>,
    /// Stored-card consent id (Airwallex payment_consent) for merchant-
    /// initiated charges such as subscription renewals.
    pub payment_consent_id: Option<String>,
    /// True when the charge is merchant-initiated on a stored consent
    /// (skips customer-present authentication at the gateway).
    pub merchant_initiated: Option<bool>,
    pub metadata: serde_json::Value,
}

#[derive(Debug, Clone)]
pub enum PaymentMethod {
    Card(CardDetails),
    StripeElements,
    GooglePay,
    ApplePay,
    WeChatPay,
    AliPay,
    BankTransfer,
    CashOnDelivery,
    /// Charge a previously saved payment method (stored-card consent); the
    /// consent id travels in `CreatePaymentRequest::payment_consent_id`.
    SavedCard,
}

#[derive(Debug, Clone)]
pub struct CardDetails {
    pub number: String,
    pub exp_month: u32,
    pub exp_year: u32,
    pub cvc: String,
    pub name: String,
}
/// Payment session (for client-side checkout)
#[derive(Debug, Clone)]
pub struct PaymentSession {
    pub id: String,
    pub client_secret: String,
    pub status: PaymentSessionStatus,
    pub amount: Decimal,
    pub currency: String,
    pub customer_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PaymentSessionStatus {
    Open,
    Complete,
    Expired,
}

/// Payment record
#[derive(Debug, Clone)]
pub struct Payment {
    pub id: String,
    pub gateway: String,
    pub amount: Decimal,
    pub currency: String,
    pub status: PaymentStatus,
    pub order_id: Uuid,
    pub customer_id: Option<Uuid>,
    pub payment_method: String,
    pub transaction_id: String,
    /// Gateway client secret for resuming client-side confirmation
    /// (Stripe/Airwallex), when the retrieve response carries one.
    pub client_secret: Option<String>,
    pub card_brand: Option<String>,
    pub card_last_four: Option<String>,
    pub captured_at: Option<chrono::DateTime<chrono::Utc>>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PaymentStatus {
    Pending,
    Processing,
    Succeeded,
    Failed,
    Canceled,
    Disputed,
    Refunded,
}

/// Refund record
#[derive(Debug, Clone)]
pub struct Refund {
    pub id: String,
    pub payment_id: String,
    pub amount: Decimal,
    pub currency: String,
    pub status: RefundStatus,
    pub reason: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RefundStatus {
    Pending,
    Succeeded,
    Failed,
    Canceled,
}

/// Webhook event
#[derive(Debug, Clone)]
pub struct WebhookEvent {
    pub event_type: WebhookEventType,
    pub payment_id: String,
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WebhookEventType {
    PaymentSucceeded,
    PaymentFailed,
    PaymentCanceled,
    RefundSucceeded,
    DisputeCreated,
    /// A stored-card consent was verified by the gateway (log-only; consent
    /// verification primarily happens synchronously at checkout).
    PaymentConsentVerified,
}

/// SHA-256 (hex) of a provider token or consent id: the only form of a
/// stored-card identifier kept locally (see the saved-payment-method
/// ownership table). Raw provider tokens are never stored.
pub fn payment_token_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

/// What is left to refund on an order's latest refundable payment: the
/// payment amount minus every refund already `refunded` or `pending`
/// against it. `None` means there is no refundable payment row (no
/// captured/authorized payment with a gateway id), which callers report in
/// their own words. The check must happen before any gateway call: the
/// gateway may refuse an over-refund, but the audit row and the refund
/// e-mail are written from what was asked, and a lenient gateway would let
/// real money out.
pub async fn refundable_remainder_for_order<'e, E>(
    executor: E,
    order_id: Uuid,
) -> Result<Option<Decimal>>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let remaining = sqlx::query_scalar::<_, Decimal>(
        r#"
        SELECT p.amount - COALESCE((
            SELECT SUM(r.amount) FROM refunds r
            WHERE r.payment_id = p.id AND r.status IN ('refunded', 'pending')
        ), 0)
        FROM payments p
        WHERE p.order_id = $1
          AND p.gateway_payment_id IS NOT NULL
          AND p.status IN ('paid', 'authorized')
        ORDER BY p.created_at DESC
        LIMIT 1
        "#,
    )
    .bind(order_id)
    .fetch_optional(executor)
    .await?;
    Ok(remaining)
}

/// Same remainder for one payment row (the `POST /payments/{id}/refund`
/// path). `None` means the payment is not in a refundable state.
pub async fn refundable_remainder_for_payment<'e, E>(
    executor: E,
    payment_id: Uuid,
) -> Result<Option<Decimal>>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let remaining = sqlx::query_scalar::<_, Decimal>(
        r#"
        SELECT p.amount - COALESCE((
            SELECT SUM(r.amount) FROM refunds r
            WHERE r.payment_id = p.id AND r.status IN ('refunded', 'pending')
        ), 0)
        FROM payments p
        WHERE p.id = $1
          AND p.gateway_payment_id IS NOT NULL
          AND p.status IN ('paid', 'authorized')
        "#,
    )
    .bind(payment_id)
    .fetch_optional(executor)
    .await?;
    Ok(remaining)
}
