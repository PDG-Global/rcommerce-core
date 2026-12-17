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

//! In-memory mock payment gateway for the legacy `PaymentGateway` trait.
//!
//! Compiled only for tests or with the `mock-gateway` cargo feature; it is not
//! part of a release build.

use super::*;

/// Mock payment gateway for testing
#[derive(Debug, Clone)]
pub struct MockPaymentGateway;

impl Default for MockPaymentGateway {
    fn default() -> Self {
        Self
    }
}

impl MockPaymentGateway {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl PaymentGateway for MockPaymentGateway {
    fn id(&self) -> &'static str {
        "mock"
    }

    fn name(&self) -> &'static str {
        "Mock Gateway"
    }

    async fn create_payment(&self, _request: CreatePaymentRequest) -> Result<PaymentSession> {
        Ok(PaymentSession {
            id: "mock_payment_123".to_string(),
            client_secret: "mock_secret".to_string(),
            status: PaymentSessionStatus::Open,
            amount: rust_decimal::Decimal::ONE,
            currency: "USD".to_string(),
            customer_id: None,
        })
    }

    async fn confirm_payment(&self, payment_id: &str) -> Result<Payment> {
        Ok(Payment {
            id: payment_id.to_string(),
            gateway: "mock".to_string(),
            amount: rust_decimal::Decimal::ONE,
            currency: "USD".to_string(),
            status: PaymentStatus::Succeeded,
            order_id: Uuid::new_v4(),
            customer_id: None,
            payment_method: "card".to_string(),
            transaction_id: "mock_txn_123".to_string(),
            client_secret: Some("mock_secret".to_string()),
            card_brand: Some("visa".to_string()),
            card_last_four: Some("4242".to_string()),
            captured_at: Some(chrono::Utc::now()),
            created_at: chrono::Utc::now(),
        })
    }

    async fn capture_payment(
        &self,
        payment_id: &str,
        _amount: Option<rust_decimal::Decimal>,
    ) -> Result<Payment> {
        self.confirm_payment(payment_id).await
    }

    async fn refund_payment(
        &self,
        _payment_id: &str,
        _amount: Option<rust_decimal::Decimal>,
        reason: &str,
    ) -> Result<Refund> {
        Ok(Refund {
            id: "mock_refund_123".to_string(),
            payment_id: "mock_payment_123".to_string(),
            amount: rust_decimal::Decimal::ONE,
            currency: "USD".to_string(),
            status: RefundStatus::Succeeded,
            reason: reason.to_string(),
            created_at: chrono::Utc::now(),
        })
    }

    async fn get_payment(&self, payment_id: &str) -> Result<Payment> {
        self.confirm_payment(payment_id).await
    }

    async fn handle_webhook(&self, _payload: &[u8], _signature: &str) -> Result<WebhookEvent> {
        Ok(WebhookEvent {
            event_type: WebhookEventType::PaymentSucceeded,
            payment_id: "mock_payment_123".to_string(),
            data: serde_json::json!({}),
        })
    }

    async fn create_customer(&self, email: &str, _name: &str) -> Result<String> {
        // Deterministic fake id derived from the email so tests are stable.
        let hash = email.bytes().map(u64::from).sum::<u64>();
        Ok(format!("mock_customer_{:016x}", hash))
    }

    async fn create_payment_consent(
        &self,
        gateway_customer_id: &str,
        _card: CardDetails,
        merchant_trigger_reason: &str,
    ) -> Result<ConsentCreation> {
        Ok(ConsentCreation {
            consent_id: format!("mock_consent_{}", gateway_customer_id),
            client_secret: format!("mock_consent_secret_{}", merchant_trigger_reason),
        })
    }
}
