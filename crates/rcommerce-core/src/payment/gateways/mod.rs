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

//! Payment gateway implementations

pub mod airwallex;
pub mod airwallex_agnostic;
pub mod alipay;
pub mod alipay_agnostic;
pub mod stripe;
pub mod stripe_agnostic;
pub mod wechatpay;
pub mod wechatpay_agnostic;

use serde::{Deserialize, Serialize};

#[cfg(any(test, feature = "mock-gateway"))]
mod mock;
#[cfg(any(test, feature = "mock-gateway"))]
pub use mock::MockPaymentGateway;

/// Legacy payment response structure (kept for backward compatibility)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentResponse {
    pub success: bool,
    pub transaction_id: Option<String>,
    pub amount: rust_decimal::Decimal,
    pub currency: String,
    pub error_message: Option<String>,
    pub metadata: std::collections::HashMap<String, String>,
}

#[cfg(test)]
mod integration_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payment::{
        CreatePaymentRequest, PaymentGateway, PaymentSessionStatus, PaymentStatus, RefundStatus,
    };
    use rust_decimal::Decimal;
    use uuid::Uuid;

    #[tokio::test]
    async fn test_mock_gateway_create_payment() {
        let gateway = MockPaymentGateway::new();
        let request = CreatePaymentRequest {
            amount: Decimal::new(5000, 2),
            currency: "USD".to_string(),
            order_id: Uuid::new_v4(),
            customer_id: None,
            customer_email: "test@example.com".to_string(),
            payment_method: crate::payment::PaymentMethod::Card(crate::payment::CardDetails {
                number: "4242424242424242".to_string(),
                exp_month: 12,
                exp_year: 2025,
                cvc: "123".to_string(),
                name: "Test User".to_string(),
            }),
            billing_address: None,
            payment_consent_id: None,
            merchant_initiated: None,
            metadata: serde_json::json!({}),
        };

        let result = gateway.create_payment(request).await.unwrap();
        assert_eq!(result.amount, Decimal::new(5000, 2));
        assert_eq!(result.currency, "USD");
        assert_eq!(result.status, PaymentSessionStatus::Open);
    }

    #[tokio::test]
    async fn test_mock_gateway_confirm_payment() {
        let gateway = MockPaymentGateway::new();
        let result = gateway.confirm_payment("mock_pay_123").await.unwrap();

        assert_eq!(result.status, PaymentStatus::Succeeded);
        assert_eq!(result.gateway, "mock");
    }

    #[tokio::test]
    async fn test_mock_gateway_refund() {
        let gateway = MockPaymentGateway::new();
        let result = PaymentGateway::refund_payment(
            &gateway,
            "mock_pay_123",
            Some(Decimal::new(2500, 2)),
            "customer_request",
        )
        .await
        .unwrap();

        assert_eq!(result.status, RefundStatus::Succeeded);
        assert_eq!(result.amount, Decimal::new(2500, 2));
    }
}
