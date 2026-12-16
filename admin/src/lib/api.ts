// Data layer. Same-origin API, session cookie only (credentials: 'include').
// No tokens are ever read, kept or sent from JavaScript.
import * as stub from './stub';
import type {
  CustomerDetail, CustomerQuery, CustomerRow, EnrolStart, Order, OrderDetail, OrderQuery, OrderSummary, PageMeta,
  Reconfirm, Session, SignInResult,
} from './types';
import { customerName } from './format';

export const STUB = import.meta.env.PUBLIC_ADMIN_STUB === '1';
const BASE = (import.meta.env.PUBLIC_API_BASE ?? '').replace(/\/$/, '');
const NOT_READY = 'admin session API not available yet';

export class ApiError extends Error {
  constructor(public status: number, message: string) {
    super(message);
  }
}

async function request<T>(method: string, path: string, body?: unknown): Promise<T> {
  const res = await fetch(`${BASE}${path}`, {
    method,
    credentials: 'include',
    headers: {
      Accept: 'application/json',
      ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
      // CSRF: the admin API refuses state-changing calls without this header.
      ...(method !== 'GET' ? { 'X-Requested-With': 'rcommerce-admin' } : {}),
    },
    body: body !== undefined ? JSON.stringify(body) : undefined,
  });
  if (!res.ok) {
    let msg = `Request failed (${res.status})`;
    try {
      const j = (await res.json()) as { error?: string | { message?: string }; message?: string };
      const e = typeof j.error === 'string' ? j.error : j.error?.message;
      msg = e ?? j.message ?? msg;
    } catch { /* keep default */ }
    throw new ApiError(res.status, msg);
  }
  return (await res.json()) as T;
}

// ---- session and 2FA: these wait on the API's admin-session work ----

/** TODO: waits on the API's admin-session work. */
export async function getSession(): Promise<Session | null> {
  if (STUB) return stub.stubSession();
  throw new Error(NOT_READY);
}
/** TODO: waits on the API's admin-session work. */
export async function signIn(email: string, password: string): Promise<SignInResult> {
  if (STUB) return stub.stubSignIn(email, password);
  throw new Error(NOT_READY);
}
/** TODO: waits on the API's admin-session work. */
export async function verifyCode(code: string): Promise<void> {
  if (STUB) return stub.stubVerifyCode(code);
  throw new Error(NOT_READY);
}
/** TODO: waits on the API's admin-session work. */
export async function enrolStart(): Promise<EnrolStart> {
  if (STUB) return stub.stubEnrolStart();
  throw new Error(NOT_READY);
}
/** TODO: waits on the API's admin-session work. Resolves with the recovery codes. */
export async function enrolConfirm(code: string): Promise<string[]> {
  if (STUB) return stub.stubEnrolConfirm(code);
  throw new Error(NOT_READY);
}
/** TODO: waits on the API's admin-session work. Fresh code or password before money moves. */
export async function reconfirm(r: Reconfirm): Promise<void> {
  if (STUB) return stub.stubReconfirm(r);
  throw new Error(NOT_READY);
}
/** TODO: waits on the API's admin-session work. Must end the session on the server. */
export async function signOut(): Promise<void> {
  if (STUB) return stub.stubSignOut();
  throw new Error(NOT_READY);
}
/** TODO: waits on the API's admin-session work. "Stay signed in" inside the session cap. */
export async function keepAlive(): Promise<void> {
  if (STUB) return;
  throw new Error(NOT_READY);
}

// ---- orders ----

const RANGE_DAYS: Record<string, number> = { today: 1, '7d': 7, '30d': 30, year: 365 };

export async function listOrders(q: OrderQuery): Promise<{ orders: OrderSummary[]; meta: PageMeta }> {
  if (STUB) return stub.stubListOrders(q);
  const p = new URLSearchParams({ page: String(q.page ?? 1), per_page: '50' });
  // Filters are not on GET /orders yet (see the "needs from the API" note); sent for when they are.
  if (q.q) p.set('q', q.q);
  if (q.status && q.status !== 'all') p.set('status', q.status);
  if (q.payment && q.payment !== 'any') p.set('payment_status', q.payment);
  const days = q.range ? RANGE_DAYS[q.range] : undefined;
  if (days) p.set('created_after', new Date(Date.now() - days * 86_400_000).toISOString());
  return request(`GET`, `/api/v1/orders?${p}`);
}

export async function getOrder(id: string): Promise<OrderDetail> {
  if (STUB) return stub.stubGetOrder(id);
  const o = await request<Order>('GET', `/api/v1/orders/${encodeURIComponent(id)}`);
  let customer: OrderDetail['customer'] = null;
  if (o.customer_id) {
    try {
      const c = await getCustomer(o.customer_id);
      customer = { name: c.name, email: c.email, phone: c.phone };
    } catch { /* fall back to the email on the order */ }
  }
  customer ??= { name: o.customer_email, email: o.customer_email, phone: null };
  // The API has no order history endpoint yet; show what the order itself records.
  const history = [{ at: o.created_at, text: 'Order placed' }];
  return { ...o, customer, history };
}

export async function changeStatus(id: string, from: string, to: string, note: string): Promise<void> {
  if (STUB) return stub.stubChangeStatus(id, from, to, note);
  await request('PUT', `/api/v1/orders/${encodeURIComponent(id)}/status`, { status: to, reason: note || null });
}

export interface ShipmentInput {
  carrier: string;
  trackingNumber: string;
  items: { id: string; quantity: number }[];
  notifyCustomer: boolean;
  shipsEverything: boolean;
}
export async function addShipment(id: string, s: ShipmentInput): Promise<void> {
  if (STUB) return stub.stubAddShipment(id, s.carrier, s.trackingNumber, s.shipsEverything);
  // The API today takes carrier and tracking_number and marks the whole order shipped.
  // items and notify_customer are sent for when partial shipments land; unknown today.
  await request('POST', `/api/v1/orders/${encodeURIComponent(id)}/fulfillments`, {
    carrier: s.carrier,
    tracking_number: s.trackingNumber,
    items: s.items,
    notify_customer: s.notifyCustomer,
  });
}

export async function refundOrder(id: string, amount: number, reason: string): Promise<void> {
  if (STUB) return stub.stubRefund(id, amount, reason);
  await request('POST', `/api/v1/orders/${encodeURIComponent(id)}/refund`, { amount: amount.toFixed(2), reason });
}

/** Cancel, and optionally refund the whole paid amount afterwards. */
export async function cancelOrder(id: string, reason: string, refundAmount: number): Promise<void> {
  if (STUB) return stub.stubCancel(id, reason, refundAmount);
  const base = `/api/v1/orders/${encodeURIComponent(id)}`;
  await request('POST', `${base}/cancel`, { reason });
  if (refundAmount > 0) await request('POST', `${base}/refund`, { amount: refundAmount.toFixed(2), reason });
}

// ---- customers ----

interface RawCustomer {
  id: string; email: string; first_name: string; last_name: string; phone: string | null;
  accepts_marketing: boolean; tax_exempt: boolean; currency: string; created_at: string; confirmed_at: string | null;
}

export async function listCustomers(q: CustomerQuery): Promise<{ customers: CustomerRow[]; meta: PageMeta }> {
  if (STUB) return stub.stubListCustomers(q);
  const p = new URLSearchParams({ page: String(q.page ?? 1), per_page: '50' });
  if (q.q) p.set('q', q.q);
  const r = await request<{ customers: RawCustomer[]; meta?: PageMeta }>('GET', `/api/v1/customers?${p}`);
  const customers = r.customers.map((c): CustomerRow => ({
    id: c.id, name: customerName(c), email: c.email, created_at: c.created_at,
    order_count: null, total_spent: null, confirmed: !!c.confirmed_at,
  }));
  return { customers, meta: r.meta ?? { total: customers.length, page: q.page ?? 1, per_page: 50, total_pages: 1 } };
}

export async function getCustomer(id: string): Promise<CustomerDetail> {
  if (STUB) return stub.stubGetCustomer(id);
  const r = await request<{ customer: RawCustomer; addresses: CustomerDetail['addresses'] }>('GET', `/api/v1/customers/${encodeURIComponent(id)}`);
  const c = r.customer;
  return {
    id: c.id, name: customerName(c), email: c.email, phone: c.phone, confirmed: !!c.confirmed_at,
    accepts_marketing: c.accepts_marketing, currency: c.currency, tax_exempt: c.tax_exempt, created_at: c.created_at,
    order_count: null, total_spent: null, addresses: r.addresses ?? [],
    orders: null, // no admin endpoint for a customer's orders yet
  };
}
