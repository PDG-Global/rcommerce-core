# API Design Specification

## API Philosophy

R commerce follows an **API-first design** philosophy where every feature is accessible through programmatic interfaces. This enables complete headless operation and seamless integration with any frontend or external system.

## API Types

### 1. REST API (Primary)
- **Format**: JSON
- **Auth**: API Keys + Bearer Tokens
- **Versioning**: URL path (`/api/v1/`)
- **Standards**: JSON:API specification where applicable

### 2. GraphQL API (Secondary)
- **Endpoint**: `/graphql`
- **Auth**: Same as REST
- **Use Case**: Frontend data fetching with precise queries
- **Features**: Subscriptions for real-time updates

### 3. Webhooks (Event-Driven)
- **Format**: REST callbacks to configured URLs
- **Payload**: JSON with event type and data
- **Security**: HMAC-SHA256 signatures
- **Retry**: Exponential backoff with jitter

## Base URL & Versioning

```
Production: https://api.yourstore.com/v1
Staging: https://api.staging.yourstore.com/v1
Development: http://localhost:8080/v1
```

**Versioning Strategy:**
- URL-based versioning: `/api/v1/`, `/api/v2/`
- Minor updates: Non-breaking additions only
- Major updates: Breaking changes, new major version
- Deprecation: 6-month notice before endpoint removal

## Authentication & Authorization

R Commerce supports two authentication methods with a unified middleware approach using Axum's Extension pattern.

### Authentication Methods

#### 1. JWT Authentication (User Sessions)

For customer and admin user sessions. JWT tokens are short-lived (24 hours by default) and provide role-based permissions.

**Registration limits** (`POST /api/v1/auth/register`): the password must be 8–128 characters,
`first_name` and `last_name` at most 100 characters, `email` at most 255 and `phone` at most 50.
Longer values are rejected with `400 Validation error` before the password is hashed.

**Disposable e-mail domains**: registration, checkout (`customer_email`),
newsletter signup and the contact form refuse addresses on disposable /
temporary-inbox domains (and their subdomains) with `400` and the message
"Please use a permanent email address" (prefixed `Validation error: ` on
routes that answer with the standard error body). Not checked: login,
password reset and resend-verification (same generic answers as before), a
signed-in customer checking out with the address already on their account,
and admin callers. Configure under `[disposable_email]` in the config file.

**Login:**
```bash
POST /api/v1/auth/login
Content-Type: application/json

{
  "email": "user@example.com",
  "password": "securepassword123"
}
```

**Response:**
```json
{
  "access_token": "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9...",
  "refresh_token": "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9...",
  "token_type": "Bearer",
  "expires_in": 86400,
  "customer": {
    "id": "550e8400-e29b-41d4-a716-446655440000",
    "email": "user@example.com",
    "first_name": "John",
    "last_name": "Doe"
  }
}
```

**Using the token:**
```http
GET /api/v1/customers
Authorization: Bearer eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9...
```

**Token expiration:**
- Access token: 30 minutes by default (`security.jwt.expiry_minutes`); the legacy
  `security.jwt.expiry_hours`, when set, overrides it in whole hours. `expires_in`
  reports the configured lifetime in seconds.
- Refresh token: 7 days (`security.jwt.refresh_expiry_hours`), 30 days with
  `"remember_me": true`

**Sessions and refresh rotation:** each login opens a session (`auth_sessions`).
A refresh token works once: `POST /api/v1/auth/refresh` returns a new
`refresh_token` with the new access token, and the client must keep the new one.
Presenting a refresh token that was already used ends its session, so a copied
token and the original both stop working (`401`). Clients must therefore not
refresh twice in parallel with the same token; the storefront serialises
refreshes across tabs (Web Locks, with a localStorage-lease fallback). Rotation
does not extend the session: it ends at the time fixed at login.

```bash
POST /api/v1/auth/refresh
{ "refresh_token": "..." }
```
```json
{ "access_token": "...", "refresh_token": "...", "token_type": "Bearer", "expires_in": 1800 }
```

- `POST /api/v1/auth/logout` with `{ "refresh_token": "..." }` ends that session
  (`204`).
- `POST /api/v1/customers/me/password` (JWT) with
  `{ "current_password": "...", "new_password": "..." }` changes the password
  (8 to 128 bytes). A wrong current password is a validation error (not
  `401`), counted by the login throttle. Every session of the account ends and
  the response carries fresh tokens, in the refresh response's shape.
- A password reset (`POST /api/v1/auth/password-reset/confirm`) also ends every
  session and is single-use: a reset token issued at or before the last
  `password_changed_at` is refused (a reset requested in the same second as a
  password change is simply re-requested). Both change and reset stamp that field, so
  refresh refuses any token issued before it, **including legacy tokens that
  carry no session**. The password is capped at 128 bytes everywhere (login,
  registration, change, reset).
- Access tokens are not looked up per request: one already issued stays valid
  until it expires, even after logout or a password change. The 30-minute
  default bounds that window; apps refresh quietly in the background.
- Refresh tokens issued before sessions existed are exchanged exactly once
  (recorded in `legacy_refresh_used`) for a session that ends when the old token
  would have expired. A replay is refused; the session the first exchange opened
  keeps working, so every device upgrades without logging in again.
- Expired and revoked session rows are deleted at the customer's next login,
  plus a bounded global sweep (500 rows per login) for customers who never
  return; used-token records older than the longest refresh lifetime are
  deleted at the same point.
- Upgrading a legacy password hash (PHPass/bcrypt) at login is not a password
  change: it does not stamp `password_changed_at`, so other devices keep their
  sessions.

**Token types:** only access tokens authenticate API requests. Refresh tokens are
accepted by `POST /api/v1/auth/refresh` only, and password-reset and e-mail
verification tokens only by their own endpoints; sent as a Bearer token they get
`401 Unauthorized`.

#### 2. API Key Authentication (Service-to-Service)

For server-to-server authentication with fine-grained scope-based permissions. API keys are long-lived and designed for integrations.

```http
GET /api/v1/orders
Authorization: Bearer ak_1a2b3c4d.x9y8z7w6v5u4t3s2r1q0p9o8n7m6l5k4
```

**Creating API keys:**
```bash
rcommerce api-key create --name "Production Backend" --scopes "products:read,orders:write"
```

**API Key Features:**
- Prefix + secret format (e.g., `ak_1a2b3c4d.x9y8z7w6v5u4t3s2r1q0p9o8n7m6l5k4`)
- Fine-grained scopes: `resource:action` format (e.g., `products:read`, `orders:write`)
- Wildcard scopes: `read`, `write`, `admin`
- Optional expiration
- Revocable via CLI
- SHA-256 hashed secret storage

### Extension Pattern Authentication

All protected handlers use Axum's `Extension` extractor to receive pre-validated authentication context. The middleware validates tokens and adds the auth context to request extensions.

#### JwtAuth Context

```rust
pub struct JwtAuth {
    pub customer_id: Uuid,
    pub email: String,
    pub permissions: Vec<String>,
}

impl JwtAuth {
    /// Check if this JWT has permission for a specific resource and action
    pub fn can(&self, resource: Resource, action: Action) -> bool;
    
    /// Check if this JWT has read access
    pub fn can_read(&self, resource: Resource) -> bool;
    
    /// Check if this JWT has write access
    pub fn can_write(&self, resource: Resource) -> bool;
    
    /// Check if this JWT has admin access
    pub fn is_admin(&self) -> bool;
}
```

**Example Handler:**
```rust
use axum::{extract::Extension, Json};
use crate::middleware::JwtAuth;

pub async fn get_customer_cart(
    State(state): State<AppState>,
    Extension(jwt_auth): Extension<JwtAuth>,  // Extracted by middleware
) -> Result<Json<CartWithItems>, Error> {
    // jwt_auth.customer_id contains the authenticated customer
    let cart = state
        .cart_service
        .get_or_create_cart(CartIdentifier::Customer(jwt_auth.customer_id), "USD")
        .await?;
    
    Ok(Json(cart))
}
```

#### ApiKeyAuth Context

```rust
pub struct ApiKeyAuth {
    pub key_id: Uuid,
    pub customer_id: Option<Uuid>,
    pub scopes: Vec<String>,
    pub name: String,
}

impl ApiKeyAuth {
    /// Check if this API key has permission
    pub fn can(&self, resource: Resource, action: Action) -> bool;
    
    /// Check read/write/admin access
    pub fn can_read(&self, resource: Resource) -> bool;
    pub fn can_write(&self, resource: Resource) -> bool;
    pub fn is_admin(&self) -> bool;
}
```

### Permission Scopes

#### JWT Token Permissions

JWT tokens inherit permissions from the user's role:

| Role | Permissions |
|------|-------------|
| `customer` | `["read", "write"]` - Can read own data and create orders |
| `admin` | `["read", "write", "admin"]` - Full system access |

#### API Key Scopes

API keys use hierarchical scope-based permissions:

**Resource-Specific Scopes:**
- `products:read` - Read access to products
- `products:write` - Create/update products
- `products:admin` - Full product management (including delete)
- `orders:read`, `orders:write`, `orders:admin`
- `customers:read`, `customers:write`, `customers:admin`
- `carts:read`, `carts:write`, `carts:admin`

**Wildcard Scopes:**
- `read` - Read access to all resources
- `write` - Read and write access to all resources
- `admin` - Full admin access to all resources

**Permission Hierarchy:**
```
admin > write > read
```

### Protected vs Public Routes

**Public or optional JWT:**
| Method | Path | Description |
|--------|------|-------------|
| POST | `/api/v1/auth/login` | User login |
| POST | `/api/v1/auth/register` | User registration |
| POST | `/api/v1/auth/refresh` | Refresh access token (rotates the refresh token) |
| POST | `/api/v1/auth/logout` | End the session of a refresh token |
| POST | `/api/v1/carts/guest` | Create guest cart |
| * | `/api/v1/carts/:id` and item/coupon subroutes | Guest UUID access, or matching owner JWT for customer carts |
| POST | `/api/v1/checkout/*` | Guest or matching cart-owner JWT |
| POST | `/api/v1/webhooks/:gateway_id` | Payment webhooks (signature verified) |

For customer-owned carts, missing or foreign tokens return `404` on every cart
and checkout operation. Guest cart UUIDs are bearer capabilities.

**Protected:**
| Method | Path | Auth Type | Description |
|--------|------|-----------|-------------|
| GET | `/api/v1/carts/me` | JWT | Get customer cart |
| POST | `/api/v1/customers/me/password` | JWT | Change password; ends every session |
| POST | `/api/v1/carts/merge` | JWT | Merge guest cart |
| GET | `/api/v1/customers` | JWT | List customers |
| GET | `/api/v1/orders` | JWT | List orders (orders are created through checkout) |
| POST | `/api/v1/orders/:id/fulfillments` | Admin JWT | Manually fulfill an entire order |
| GET | `/api/v1/payments/:id` | JWT | Payment status (own orders only) |
| POST | `/api/v1/payments/:id/refund` | Admin JWT | Refund a payment |
| GET | `/api/v1/products` | API Key | List products |
| POST | `/api/v1/products` | API Key | Create product |

### Middleware Implementation

#### Combined Authentication Middleware

The combined auth middleware tries API key auth first, then JWT:

```rust
pub async fn combined_auth_middleware(
    Extension(repo): Extension<Arc<PostgresApiKeyRepository>>,
    Extension(auth_service): Extension<Arc<AuthService>>,
    mut request: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    // 1. Try API key authentication (format: prefix.secret)
    if let Some(api_key) = extract_api_key(auth_header) {
        if let Ok(Some(record)) = repo.verify_key(&api_key).await {
            request.extensions_mut().insert(ApiKeyAuth { ... });
            return Ok(next.run(request).await);
        }
    }
    
    // 2. Try JWT authentication (format: Bearer <jwt>)
    if let Some(token) = AuthService::extract_bearer_token(auth_header) {
        if let Ok(claims) = auth_service.verify_token(token) {
            request.extensions_mut().insert(JwtAuth { ... });
            return Ok(next.run(request).await);
        }
    }
    
    Err(StatusCode::UNAUTHORIZED)
}
```

#### Auth Middleware Setup

```rust
// Protected routes with JWT auth
let protected_routes = Router::new()
    .merge(customer_router())
    .merge(order_router())
    .merge(cart_protected_router())
    .merge(checkout_router())
    .route_layer(middleware::from_fn_with_state(
        app_state.clone(),
        auth_middleware,
    ));

// Admin routes with admin middleware
let admin_routes = Router::new()
    .nest("/admin", admin_router())
    .route_layer(middleware::from_fn_with_state(app_state, admin_middleware));
```

## Common Response Formats

### Success Response

```json
{
  "data": {
    "id": "ord_123456",
    "status": "processing",
    ...
  },
  "meta": {
    "request_id": "req_abc123",
    "timestamp": "2024-01-23T14:13:35Z"
  }
}
```

### List Response (Paginated)

```json
{
  "data": [
    { "id": "ord_123", ... },
    { "id": "ord_124", ... }
  ],
  "meta": {
    "request_id": "req_abc123",
    "timestamp": "2024-01-23T14:13:35Z",
    "pagination": {
      "total": 150,
      "per_page": 20,
      "current_page": 1,
      "total_pages": 8,
      "has_next": true,
      "has_prev": false
    }
  }
}
```

### Error Response

```json
{
  "error": {
    "code": "order_not_found",
    "message": "Order with ID 'ord_999' was not found",
    "details": {
      "order_id": "ord_999",
      "request_id": "req_xyz789"
    },
    "documentation": "https://docs.rcommerce.app/errors/order_not_found"
  },
  "meta": {
    "request_id": "req_xyz789",
    "timestamp": "2024-01-23T14:13:35Z"
  }
}
```

**Error Codes:**
- `400` - Bad Request (validation errors)
- `401` - Unauthorized (invalid API key)
- `403` - Forbidden (insufficient permissions)
- `404` - Not Found (resource doesn't exist)
- `409` - Conflict (resource state conflict)
- `422` - Unprocessable Entity (business rule violation)
- `429` - Too Many Requests (rate limit exceeded)
- `500` - Internal Server Error
- `502` - Bad Gateway (external service error)
- `503` - Service Unavailable

## Core API Endpoints

### Products

```
GET    /v1/products                 # List products (paginated)
GET    /v1/products/:id             # Get product by ID
POST   /v1/products                 # Create product
PUT    /v1/products/:id             # Update product
PATCH  /v1/products/:id             # Partial update
DELETE /v1/products/:id             # Delete product

GET    /v1/products/:id/variants    # List product variants
GET    /v1/products/:id/images      # List product images

GET    /v1/categories               # List categories
GET    /v1/categories/:id           # Get category
```

**Query Parameters:**
- `status` - Filter by status (active, draft, archived)
- `category_id` - Filter by category
- `ids` - Comma-separated list of IDs
- `created_after`, `created_before` - Date filters
- `sort` - Sort field and direction (e.g., `price:desc`, `created_at:asc`)
- `q` - Search query
- `page`, `per_page` - Pagination

**Drafts and missing items:** `GET /v1/products/:id` (id or slug) and
`GET /v1/categories/:slug` answer `404 Not Found` with the standard error body when
the item does not exist. Inactive (draft) products are only returned to admins:
other callers get `404`, category pages list active products only, and drafts
cannot be added to a cart.

### Orders

```
GET    /v1/orders                   # List orders
GET    /v1/orders/:id               # Get order
POST   /v1/orders                   # Create order directly (customer/admin)
PUT    /v1/orders/:id               # Update order
PATCH  /v1/orders/:id               # Partial update
DELETE /v1/orders/:id               # Delete order (with constraints)

POST   /v1/orders/:id/payments      # Process payment
POST   /v1/orders/:id/fulfillments  # Manually fulfill entire order (admin)
POST   /v1/orders/:id/cancel        # Cancel order
POST   /v1/orders/:id/refund        # Process refund

GET    /v1/orders/:id/notes         # List order notes
POST   /v1/orders/:id/notes         # Add note
```

For direct creation, non-admin orders always belong to the authenticated
caller. Admins may create on behalf of a customer or omit `customer_id` for a
guest order. The configured store currency is propagated to the order, tax
calculation, and shipping-rate request without FX conversion. Customers can
read only their own orders and payments; refunds require admin.

**Order Statuses:**
pending, confirmed, processing, on_hold, completed, cancelled, refunded, fraud_review

**Query Parameters:**
- `status` - Filter by status
- `customer_id` - Filter by customer
- `payment_status` - Filter by payment status
- `fulfillment_status` - Filter by fulfillment status
- `created_after`, `created_before` - Date filters
- `total_min`, `total_max` - Total amount filters

### Customers

```
GET    /v1/customers                # List customers
GET    /v1/customers/:id            # Get customer
POST   /v1/customers                # Create customer
PUT    /v1/customers/:id            # Update customer
PATCH  /v1/customers/:id            # Partial update
DELETE /v1/customers/:id            # Delete customer (GDPR)

GET    /v1/customers/:id/orders     # Customer order history
GET    /v1/customers/:id/addresses  # Customer addresses
POST   /v1/customers/:id/addresses  # Add address
```

### Cart & Checkout ✅ Fully Implemented

```
POST   /v1/carts/guest              # Create guest cart
GET    /v1/carts/me                 # Get or create customer cart
GET    /v1/carts/:id                # Get cart by ID
PUT    /v1/carts/:id                # Update cart
DELETE /v1/carts/:id                # Delete cart

POST   /v1/carts/:id/items         # Add item to cart
PUT    /v1/carts/:id/items/:item_id # Update cart item
DELETE /v1/carts/:id/items/:item_id # Remove item from cart
DELETE /v1/carts/:id/items          # Clear all items

POST   /v1/carts/:id/coupon        # Apply coupon to cart
DELETE /v1/carts/:id/coupon         # Remove coupon from cart

POST   /v1/carts/merge              # Merge guest cart to customer cart
```

### Payments (v1) ✅ Fully Implemented

Payments are provider-agnostic and processed server-side, and they are created
only by the checkout flow (`/v1/checkout/initiate` → `shipping` → `confirm` →
`complete`). There is no endpoint that initiates a payment directly or accepts
raw card data outside checkout, and no saved-card endpoints.

```
GET    /v1/payments/:id             # Get payment status (owner or admin)
POST   /v1/payments/:id/refund      # Process refund (admin only)

POST   /v1/webhooks/:gateway       # Receive webhooks from payment providers
```

Payment endpoints require JWT; customers can access only payments on their own
orders, and refunds require admin. `:id` is the local payment UUID or
`<gateway>:<provider_payment_id>`; a bare provider identifier that matches more
than one gateway is rejected. Refunds and status refreshes use the gateway
stored on the payment, with no fallback. Airwallex amounts use major currency
units.

Checkout's default gateway is strictly `mock`, `stripe`, or `airwallex`. Mock is
compiled only with the `mock-gateway` cargo feature (development and test
tooling) and registered only with `payment.test_mode = true`; a release build
refuses both. A real selection must be enabled with credentials. Invalid selections fail at startup without fallback,
and production uses `test_mode = false`.

**Supported Payment Gateways:**
- Stripe (Full support)
- Airwallex (Full support - Demo/Production ready)
- WeChat Pay (Basic support)
- Alipay (Basic support)

### Webhook Management ✅ Fully Implemented

Manage outgoing webhooks for event notifications to external systems.
Admin only; `/v1/webhooks/:gateway` stays the endpoint that receives payment
provider webhooks.

```
GET    /v1/admin/webhooks                 # List all webhooks
POST   /v1/admin/webhooks                 # Create new webhook
GET    /v1/admin/webhooks/:id             # Get webhook details
PUT    /v1/admin/webhooks/:id             # Update webhook
DELETE /v1/admin/webhooks/:id             # Delete webhook
POST   /v1/admin/webhooks/:id/test        # Test webhook delivery
GET    /v1/admin/webhooks/:id/deliveries  # Get delivery history
```

Webhook URLs pass the same SSRF gate at create and update time, so an
internal target can never be stored for a future dispatcher. Test
deliveries are SSRF-hardened: https only (http only when
`payment.test_mode` is on), internal addresses (loopback, private,
link-local, CGNAT, ULA, deprecated site-local `fec0::/10`, discard-only
`100::/64`, multicast, unspecified, reserved 240/4,
192.0.0/24, 198.18/15, 192.88.99/24, documentation ranges, IPv4-mapped,
and transition mechanisms — NAT64, 6to4, Teredo — judged by their
embedded IPv4) are refused before connecting, the connection is pinned
to the checked address, no redirects are followed, and the answer
carries only the status code and latency — never the response body.

### Digital Downloads

```
GET    /v1/downloads/:token                                # Download the file (the token is the credential)
GET    /v1/downloads/:token/info                           # Count, limit and expiry of a download
GET    /v1/orders/:id/downloads                            # An order's downloads (its customer, or an admin)
POST   /v1/admin/orders/:id/items/:item_id/downloads       # New download link for an order item (admin)
```

The customer-facing list requires a paid, unrefunded order owned by the
caller; anything else answers 404. The download count is incremented
atomically, so parallel requests cannot exceed the product's download
limit; expired and exhausted links answer 400. The count is consumed even
if reading the file afterwards fails (for example an admin misconfigured
the product's file path). The streamed file is confined to the storage
upload directory: a product `file_url` that traverses outside it (parent
path, absolute path, or symlink) is refused with 400. The
`Content-Disposition` filename is sanitized (ASCII, no quotes or control
characters) and the full product title is carried percent-encoded as
`filename*=UTF-8''…`.

**Webhook Events:**
- `order.created` - New order placed
- `order.paid` - Order payment received
- `order.shipped` - Order fulfillment started
- `order.delivered` - Order delivered
- `order.cancelled` - Order cancelled
- `customer.created` - New customer registered
- `payment.succeeded` - Payment successful
- `payment.failed` - Payment failed
- `subscription.created` - New subscription
- `subscription.renewed` - Subscription renewed
- `subscription.cancelled` - Subscription cancelled

**Security:**
- HMAC-SHA256 signature verification
- Secret key generated automatically
- Test mode for development

**Example Webhook Payload:**
```json
{
  "event": "order.paid",
  "timestamp": "2024-01-23T14:13:35Z",
  "data": {
    "order_id": "ord_123456",
    "order_number": "ORD-2024-001",
    "customer_id": "cus_789",
    "total": "99.99",
    "currency": "USD"
  }
}
```

**Headers:**
```
Content-Type: application/json
X-Webhook-Signature: sha256=abc123...
X-Webhook-Test: true (for test deliveries)
```

### Shipping

```
POST   /v1/shipping/rates           # Calculate shipping rates
GET    /v1/shipping/zones           # List shipping zones
POST   /v1/shipping/labels          # Generate shipping label
GET    /v1/shipping/tracking/:id    # Get tracking info
```

### Webhooks

```
GET    /v1/webhooks                 # List webhook endpoints
GET    /v1/webhooks/:id             # Get webhook endpoint
POST   /v1/webhooks                 # Create webhook endpoint
PUT    /v1/webhooks/:id             # Update webhook
PATCH  /v1/webhooks/:id             # Partial update
DELETE /v1/webhooks/:id             # Delete webhook

GET    /v1/webhooks/:id/deliveries  # List delivery attempts
POST   /v1/webhooks/:id/test        # Send test webhook
```

## Webhook Events

### Order Events
- `order.created` - New order placed
- `order.updated` - Order information changed
- `order.cancelled` - Order cancelled
- `order.completed` - Order fulfilled and completed
- `order.payment_failed` - Payment attempt failed
- `order.fraud_detected` - Fraud rule triggered

### Payment Events
- `payment.created` - Payment initiated
- `payment.succeeded` - Payment successful
- `payment.failed` - Payment failed
- `payment.refunded` - Payment refunded
- `payment.dispute.created` - Chargeback/dispute opened

### Fulfillment Events
- `fulfillment.created` - Fulfillment created
- `fulfillment.tracking_updated` - Tracking number added
- `fulfillment.delivered` - Order marked delivered

### Customer Events
- `customer.created` - New customer registered
- `customer.updated` - Customer info updated

### Product Events
- `product.created` - New product added
- `product.updated` - Product information changed
- `product.deleted` - Product removed
- `product.inventory_changed` - Stock quantity changed
- `product.back_in_stock` - Item back in stock

## GraphQL API Example

### Query

```graphql
query GetOrder($id: ID!) {
  order(id: $id) {
    id
    orderNumber
    status
    total {
      amount
      currency
    }
    customer {
      id
      email
      firstName
      lastName
    }
    lineItems {
      id
      quantity
      product {
        name
        sku
      }
      total
    }
    fulfillments {
      id
      status
      trackingNumber
      trackingUrl
    }
  }
}
```

### Mutation

```graphql
mutation CreateOrder($input: OrderInput!) {
  createOrder(input: $input) {
    order {
      id
      status
      total
    }
    errors {
      field
      message
    }
  }
}
```

### Subscription

```graphql
subscription OrderUpdates($orderId: ID!) {
  orderUpdated(orderId: $orderId) {
    id
    status
    updatedAt
  }
}
```

## Rate Limiting

**Limits:**
- Public endpoints: 100 requests/minute
- Authenticated endpoints: 1000 requests/minute
- Admin endpoints: 5000 requests/minute
- Webhook deliveries: 10 attempts with exponential backoff

**Headers:**
```
X-RateLimit-Limit: 1000
X-RateLimit-Remaining: 999
X-RateLimit-Reset: 1706014415
```

## Error Handling Best Practices

### Client-Side
```javascript
// Example error handling
try {
  const response = await fetch('/v1/orders', {
    headers: { 'Authorization': 'Bearer sk_xxx' }
  });
  
  if (!response.ok) {
    const error = await response.json();
    
    if (response.status === 429) {
      // Retry with exponential backoff
      await sleep(Math.pow(2, attempt) * 1000);
      return retry();
    }
    
    if (response.status === 409) {
      // Handle conflict (e.g., inventory changed)
      throw new OrderConflictError(error);
    }
    
    throw new APIError(error);
  }
  
  return await response.json();
} catch (error) {
  // Log request_id for support
  console.error('Request failed:', error.request_id);
}
```

## SDK Examples

### Rust SDK
```rust
use rcommerce::Client;

let client = Client::new("sk_live_xxx");
let order = client.orders().create(&CreateOrder {
    customer_id: "cus_123".to_string(),
    line_items: vec![LineItem {
        product_id: "prod_456".to_string(),
        quantity: 2,
        ..Default::default()
    }],
    ..Default::default()
}).await?;
```

### JavaScript SDK
```javascript
import { RCommerce } from '@rcommerce/sdk';

const client = new RCommerce('sk_live_xxx');

const order = await client.orders.create({
  customer_id: 'cus_123',
  line_items: [{
    product_id: 'prod_456',
    quantity: 2
  }]
});
```

## OpenAPI Specification

Full OpenAPI 3.0 specification available at:
- JSON: `https://api.rcommerce.app/v1/openapi.json`
- YAML: `https://api.rcommerce.app/v1/openapi.yaml`

Interactive documentation (Swagger UI) available at:
- `https://api.rcommerce.app/docs`

## Pagination

All list endpoints support pagination:

**Request:**
```http
GET /v1/orders?page=2&per_page=50
```

**Default Values:**
- `page`: 1
- `per_page`: 20 (min: 1, max: 100) — except the customer order list
  (`GET /v1/orders`), which defaults to 10 and caps at 50; invalid values
  are refused there with 400

**Response Meta:**
```json
{
  "meta": {
    "pagination": {
      "total": 153,
      "per_page": 50,
      "current_page": 2,
      "total_pages": 4,
      "has_next": true,
      "has_prev": true
    }
  }
}
```

## Request IDs

Every request returns a unique request ID for debugging:

**Header:**
```
X-Request-ID: req_abc123xyz
```

**Include in support requests** to help trace issues through logs.

---

Next: [02-error-codes.md](02-error-codes.md) - Complete error code reference
