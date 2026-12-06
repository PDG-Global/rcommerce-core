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
