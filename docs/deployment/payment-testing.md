# Payment Gateway Testing Guide

This guide covers testing the payment gateway integrations for the provider-agnostic payment system.

## Overview

R Commerce supports multiple payment gateways through a unified, server-side processing API:
- **Stripe** - Global card payments and digital wallets
- **Airwallex** - Multi-currency global payments
- **WeChat Pay** - China's leading mobile payment
- **AliPay** - Alibaba's global payment platform
- **Mock Gateway** - For development and testing

## Architecture Overview

The new agnostic payment system processes all payments server-side:

```
Frontend → R Commerce API → Payment Gateway → Provider API
                ↑
         Unified Interface
    (AgnosticPaymentGateway trait)
```

This provides:
- **Better security**: No API keys in JavaScript
- **Unified interface**: Same code works for all gateways
- **Simpler frontend**: No provider SDKs required

## Prerequisites

### Test API Keys

#### Stripe Test Credentials
1. Create a Stripe account at https://stripe.com
2. Go to Developers → API Keys
3. Copy your **Test Secret Key** (starts with `sk_test_`)
4. Set up a **Webhook Endpoint** and copy the signing secret (starts with `whsec_`)

```bash
export STRIPE_TEST_SECRET_KEY="sk_test_..."
export STRIPE_TEST_WEBHOOK_SECRET="whsec_..."
```

**Note:** You only need the **Secret Key**, not the Publishable Key, since all processing happens server-side.

#### Airwallex Test Credentials
1. Create an Airwallex account at https://www.airwallex.com
2. Go to Developer → API Keys
3. Create a new API key pair
4. Copy your **Client ID** and **API Key**
5. Set up a **Webhook Endpoint** and copy the webhook secret

```bash
export AIRWALLEX_TEST_CLIENT_ID="your_client_id"
export AIRWALLEX_TEST_API_KEY="your_api_key"
export AIRWALLEX_TEST_WEBHOOK_SECRET="your_webhook_secret"
```

## Running Tests

### Quick Test (Mock Gateway)

```bash
cd /path/to/rcommerce
cargo test -p rcommerce-core --lib payment::gateways::tests
```

### Stripe Integration Tests

```bash
export STRIPE_TEST_SECRET_KEY="sk_test_..."
export STRIPE_TEST_WEBHOOK_SECRET="whsec_..."

cargo test -p rcommerce-core --lib payment::gateways::integration_tests::stripe_tests -- --test-threads=1
```

### Airwallex Integration Tests

```bash
export AIRWALLEX_TEST_CLIENT_ID="..."
export AIRWALLEX_TEST_API_KEY="..."
export AIRWALLEX_TEST_WEBHOOK_SECRET="..."

cargo test -p rcommerce-core --lib payment::gateways::integration_tests::airwallex_tests -- --test-threads=1
```

### All Payment Tests

```bash
cargo test -p rcommerce-core --lib payment::gateways -- --test-threads=1
```

## Test Scenarios

Payments are created by the checkout flow (`POST /api/v1/checkout/initiate`,
`/shipping`, `/confirm`, `/complete`); there is no endpoint that initiates a
payment or accepts card data outside checkout. The payment routes below cover
what happens after checkout has taken payment. `pay_xxx` is the local payment
UUID or `<gateway>:<provider_payment_id>`.

### 1. Get Payment Status

Tests retrieving payment status for a payment on one of the caller's orders.

**Request:**
```http
GET /api/v1/payments/pay_xxx
Authorization: Bearer <customer_jwt>
```

**Expected Result:**
- Payment details including status
- Transaction ID
- Amount and currency
- A payment on another customer's order is reported as not found

### 2. Refund Payment

Tests refunding a captured payment through the gateway stored on the payment.
Refunds require an admin JWT; a customer JWT receives `403`.

**Request:**
```http
POST /api/v1/payments/pay_xxx/refund
Content-Type: application/json
Authorization: Bearer <admin_jwt>

{
  "amount": "99.99",
  "reason": "requested_by_customer"
}
```

**Expected Result:**
- Refund ID returned
- Refund status
- Original payment updated with refund info

### 3. Provider Webhooks

Tests that `POST /api/v1/webhooks/:gateway` only acts on payments recorded for
that gateway, and that refund webhooks reconcile cumulative settled amounts.
See the automated coverage in
`crates/rcommerce-api/tests/payment_authorization.rs`.

## Manual Testing with cURL

### Get Payment Status

```bash
curl http://localhost:8080/api/v1/payments/pay_xxx \
  -H "Authorization: Bearer YOUR_CUSTOMER_JWT"
```

### Refund Payment

```bash
curl -X POST http://localhost:8080/api/v1/payments/pay_xxx/refund \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer YOUR_ADMIN_JWT" \
  -d '{
    "amount": "99.99",
    "reason": "requested_by_customer"
  }'
```

## Configuration

Add to your `config.toml`:

```toml
[payment]
default_gateway = "mock"  # use "stripe" or "airwallex" to test those checkout flows
test_mode = true          # required to register mock; use false in production

[payment.stripe]
enabled = true
secret_key = "${STRIPE_SECRET_KEY}"
webhook_secret = "${STRIPE_WEBHOOK_SECRET}"

[payment.airwallex]
enabled = true
client_id = "${AIRWALLEX_CLIENT_ID}"
api_key = "${AIRWALLEX_API_KEY}"
webhook_secret = "${AIRWALLEX_WEBHOOK_SECRET}"
```

The mock gateway is compiled only with the `mock-gateway` cargo feature
(`cargo run -p rcommerce-cli --features rcommerce-api/mock-gateway`); the test
suites enable it automatically. A release build with default features does not
contain it and refuses to start with `test_mode = true` or
`default_gateway = "mock"`. Mock is not registered when `test_mode = false`.
Checkout accepts only `mock`, `stripe`, or `airwallex` as its default. A selected real gateway must be enabled
with credentials; startup fails rather than falling back to another gateway.
Payment and refund amounts are major-unit decimals, including for Airwallex.

## Webhook Testing

### Local Webhook Testing with Stripe CLI

```bash
# Install Stripe CLI
brew install stripe/stripe-cli/stripe

# Login
stripe login

# Forward webhooks to local server
stripe listen --forward-to localhost:8080/api/v1/webhooks/stripe
```

### Trigger Test Events

```bash
# Trigger payment success
stripe trigger payment_intent.succeeded

# Trigger payment failure
stripe trigger payment_intent.payment_failed
```

## Test Cards

### Stripe Test Cards

| Card Number | Scenario |
|-------------|----------|
| `4242424242424242` | Success |
| `4000000000000002` | Card declined |
| `4000000000009995` | Insufficient funds |
| `4000002500003155` | Requires 3D Secure |
| `4000000000003220` | 3D Secure 2 frictionless |
| `4000008400001629` | 3D Secure 2 challenge |
| `4000000000000127` | Incorrect CVC |
| `4000000000000069` | Expired card |

## Frontend Testing Example

Drive the checkout flow from the storefront (`storefront/`) against a server
configured for the gateway under test; checkout is the only path that creates a
payment. Use the test cards above at the gateway's payment step.

## Troubleshooting

### Common Issues

**Authentication Errors:**
- Verify API keys are correct
- Check that you're using test keys (not production)
- Ensure environment variables are set

**Network Errors:**
- Check internet connectivity
- Verify firewall settings
- Some corporate networks block payment APIs

**Webhook Errors:**
- Verify webhook secret is correct
- Check payload is not modified
- Ensure correct signature algorithm

**3D Secure Issues:**
- Ensure `return_url` is provided in payment request
- Check that redirect URL is properly handled
- Verify completion endpoint is called after redirect

### Debug Logging

Enable debug logging:

```bash
RUST_LOG=debug cargo test -p rcommerce-core --lib payment::gateways
```

For API debugging:

```bash
RUST_LOG=rcommerce_api=debug,sqlx=warn cargo run
```

## Production Checklist

Before going live:

- [ ] Set `payment.test_mode = false`
- [ ] Switch to production API keys and enable the selected real gateway with its required credentials
- [ ] Configure production webhook endpoints
- [ ] Enable 3D Secure for card payments
- [ ] Set up webhook signature verification
- [ ] Configure fraud rules
- [ ] Test all payment flows end-to-end
- [ ] Test 3D Secure flow with real cards
- [ ] Test refund flow with an admin JWT
- [ ] Set up monitoring and alerts
- [ ] Configure any additional gateway explicitly; there is no automatic fallback
- [ ] Test webhook handling in production
- [ ] Verify PCI compliance requirements

## Security Notes

1. **Never commit API keys** - Use environment variables
2. **Verify webhooks** - Always verify signatures
3. **Use HTTPS** - Never send payment data over HTTP
4. **PCI Compliance** - Don't store raw card data (R Commerce handles this)
5. **Rate limiting** - Implement rate limits on payment endpoints
6. **Idempotency** - Use idempotency keys for retries
7. **Authorization** - Payment endpoints require JWT; customers are restricted to their own orders/payments and refunds are admin-only
8. **No direct card endpoints** - Card data enters only through checkout; there are no payment-initiation or saved-card routes

## Additional Resources

- [Stripe Testing Documentation](https://stripe.com/docs/testing)
- [Stripe Test Card Numbers](https://stripe.com/docs/testing#cards)
- [Airwallex API Documentation](https://www.airwallex.com/docs/api)
- [WeChat Pay Documentation](https://pay.weixin.qq.com/wiki/doc/apiv3/index.shtml)
- [Alipay Documentation](https://opendocs.alipay.com/)
