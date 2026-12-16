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

export class ApiError extends Error {
  /** The API's error code, e.g. `reconfirm_failed`, when it sent one. */
  constructor(public status: number, message: string, public code = '') {
    super(message);
  }
}

// Answers whose 401 means "wrong details" or "not signed in", not "your session ended".
const OWN_401 = [
  'POST /api/v1/admin/session', 'GET /api/v1/admin/session', 'DELETE /api/v1/admin/session', 'POST /api/v1/admin/session/code',
];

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
    let code = '';
    try {
      const j = (await res.json()) as { error?: string | { code?: string; message?: string }; message?: string };
      const e = typeof j.error === 'string' ? j.error : j.error?.message;
      code = typeof j.error === 'string' ? '' : j.error?.code ?? '';
      msg = e ?? j.message ?? msg;
    } catch { /* keep default */ }
    if (!STUB) {
      // A sign-in still waiting for its code, or an account that must add an
      // authenticator first: send the browser to that step.
      if (res.status === 401 && code === 'code_required') location.replace('/login/code/');
      else if (res.status === 403 && code === 'two_factor_required') location.replace('/account/security/?required=1');
      // A session that ended on the server: go to sign-in.
      else if (res.status === 401 && !OWN_401.includes(`${method} ${path}`)) location.replace('/login/?reason=expired');
    }
    throw new ApiError(res.status, msg, code);
  }
  if (res.status === 204) return undefined as T;
  return (await res.json()) as T;
}

// ---- session: /api/v1/admin/session, an HttpOnly cookie set by the API ----

interface SessionInfo {
  admin: { id: string; email: string; name: string };
  state: 'signed_in' | 'enrol_required';
  has_second_factor: boolean;
  second_factor_verified: boolean;
  idle_expires_at: string;
  absolute_expires_at: string;
}
const STORE = import.meta.env.PUBLIC_STORE_NAME || '';
function toSession(i: SessionInfo): Session {
  // GET and keepalive slide the idle expiry, so it is now plus the idle limit.
  // Fall back to the defaults if the clocks disagree too much to trust it.
  const idleMs = Date.parse(i.idle_expires_at) - Date.now();
  const sane = Number.isFinite(idleMs) && idleMs >= 60_000 && idleMs <= 24 * 3_600_000;
  return {
    email: i.admin.email, store: STORE, twoFactor: i.has_second_factor,
    enrolRequired: i.state === 'enrol_required',
    idleMs: sane ? Math.round(idleMs / 60_000) * 60_000 : undefined,
  };
}

export async function getSession(): Promise<Session | null> {
  if (STUB) return stub.stubSession();
  try {
    return toSession(await request<SessionInfo>('GET', '/api/v1/admin/session'));
  } catch (e) {
    // A sign-in still waiting for its code: request() is already sending the browser
    // to the code step, so don't race it to the password page.
    if (e instanceof ApiError && e.code === 'code_required') return new Promise<never>(() => {});
    if (e instanceof ApiError && e.status === 401) return null;
    throw e;
  }
}
export async function signIn(email: string, password: string): Promise<SignInResult> {
  if (STUB) return stub.stubSignIn(email, password);
  const r = await request<{ state: string; offer_enrol?: boolean }>('POST', '/api/v1/admin/session', { email, password });
  return { needsCode: r.state === 'code_required', enrolRequired: r.state === 'enrol_required', offerEnrol: r.offer_enrol === true };
}

// ---- 2FA and re-confirm ----

/** Second sign-in step: a 6-digit code or a recovery code. */
export async function verifyCode(code: string): Promise<void> {
  if (STUB) return stub.stubVerifyCode(code);
  await request('POST', '/api/v1/admin/session/code', { code });
}
export async function enrolStart(): Promise<EnrolStart> {
  if (STUB) return stub.stubEnrolStart();
  const r = await request<{ secret: string; otpauth_uri: string }>('POST', '/api/v1/admin/2fa/enrol/start');
  return { secret: r.secret, otpauthUri: r.otpauth_uri };
}
/** Resolves with the recovery codes, which the server shows only this once. */
export async function enrolConfirm(code: string): Promise<string[]> {
  if (STUB) return stub.stubEnrolConfirm(code);
  const r = await request<{ recovery_codes: string[] }>('POST', '/api/v1/admin/2fa/enrol/confirm', { code });
  return r.recovery_codes;
}
/** Fresh code or password before money moves. Allows one money-moving action. */
export async function reconfirm(r: Reconfirm): Promise<void> {
  if (STUB) return stub.stubReconfirm(r);
  await request('POST', '/api/v1/admin/session/reconfirm', r);
}
/** Ends the session on the server, which also clears the cookie. */
export async function signOut(): Promise<void> {
  if (STUB) return stub.stubSignOut();
  await request('DELETE', '/api/v1/admin/session');
}
/** "Stay signed in": moves the idle expiry forward, never past the absolute one. */
export async function keepAlive(): Promise<void> {
  if (STUB) return;
  await request('POST', '/api/v1/admin/session/keepalive');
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
}
export async function addShipment(id: string, s: ShipmentInput): Promise<void> {
  if (STUB) return stub.stubAddShipment(id, s.carrier, s.trackingNumber, true);
  // The API takes carrier and tracking_number and marks the whole order shipped.
  await request('POST', `/api/v1/orders/${encodeURIComponent(id)}/fulfillments`, {
    carrier: s.carrier,
    tracking_number: s.trackingNumber,
  });
}

export async function refundOrder(id: string, amount: number, reason: string): Promise<void> {
  if (STUB) return stub.stubRefund(id, amount, reason);
  await request('POST', `/api/v1/orders/${encodeURIComponent(id)}/refund`, { amount: amount.toFixed(2), reason });
}

/** Cancel. The server refunds a paid order in full as part of the cancel. */
export async function cancelOrder(id: string, reason: string, refundAmount: number): Promise<void> {
  if (STUB) return stub.stubCancel(id, reason, refundAmount);
  await request('POST', `/api/v1/orders/${encodeURIComponent(id)}/cancel`, { reason });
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
