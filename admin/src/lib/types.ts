// Shapes mirror crates/rcommerce-api/src/routes/order.rs and customer.rs.
// rust_decimal values may arrive as strings, so money fields accept both.
export type Money = string | number;

export interface OrderItem {
  id: string;
  product_id: string;
  name: string;
  sku: string | null;
  quantity: number;
  price: Money;
  total: Money;
}

export interface OrderRefund {
  id: string;
  amount: Money;
  currency: string;
  status: string;
  reason: string | null;
  created_at: string;
}

export interface OrderPayment {
  id: string;
  amount: Money;
  currency: string;
  status: string;
  gateway: string;
  card_brand: string | null;
  card_last_four: string | null;
  processed_at: string | null;
  refunds: OrderRefund[];
}

export interface Address {
  name?: string;
  first_name?: string;
  last_name?: string;
  address1?: string;
  address2?: string | null;
  city?: string;
  state?: string;
  zip?: string;
  country?: string;
}

export interface OrderSummary {
  id: string;
  order_number: string;
  customer_id: string | null;
  customer_email: string;
  status: string;
  payment_status: string;
  fulfillment_status: string;
  currency: string;
  total: Money;
  item_count: number;
  created_at: string;
}

export interface Order extends OrderSummary {
  subtotal: Money;
  tax_total: Money;
  shipping_total: Money;
  discount_total: Money;
  coupon_code: string | null;
  items: OrderItem[];
  payments: OrderPayment[];
  billing_address: Address | null;
  shipping_address: Address | null;
  notes: string | null;
}

/** Order plus the extras the detail page shows. `customer` and `history` are
 *  not part of OrderResponse; see api.ts for how they are filled in. */
export interface OrderDetail extends Order {
  customer: { name: string; email: string; phone: string | null } | null;
  history: HistoryEntry[];
}

export interface HistoryEntry {
  at: string;
  text: string;
}

export interface PageMeta {
  total: number;
  page: number;
  per_page: number;
  total_pages: number;
}

export interface OrderQuery {
  q?: string;
  status?: string;
  payment?: string;
  range?: string;
  page?: number;
}

export interface CustomerRow {
  id: string;
  name: string;
  email: string;
  created_at: string;
  order_count: number | null;
  total_spent: Money | null;
  confirmed: boolean;
}

export interface CustomerQuery {
  q?: string;
  account?: string;
  joined?: string;
  page?: number;
}

export interface CustomerDetail {
  id: string;
  name: string;
  email: string;
  phone: string | null;
  confirmed: boolean;
  accepts_marketing: boolean;
  currency: string;
  tax_exempt: boolean;
  created_at: string;
  order_count: number | null;
  total_spent: Money | null;
  addresses: Address[];
  orders: OrderSummary[] | null;
}

export interface Session {
  email: string;
  store: string;
  twoFactor: boolean;
  /** The server requires an authenticator and this account has none: only set-up is open. */
  enrolRequired?: boolean;
  /** Idle limit in ms, from the server's idle expiry when it looks sane. */
  idleMs?: number;
}

export interface SignInResult {
  needsCode: boolean;
  /** The server requires an authenticator and this account has none. */
  enrolRequired?: boolean;
  /** True when the server wants to offer 2FA set-up once (first sign-in). */
  offerEnrol: boolean;
}

export interface EnrolStart {
  secret: string;
  /** Drawn as a QR code in the browser; the API sends no image. */
  otpauthUri: string;
}

export interface Reconfirm {
  kind: 'code' | 'password';
  value: string;
}
