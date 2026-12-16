// Made-up data for PUBLIC_ADMIN_STUB=1. Every name, order and amount is an example.
// Browser-only demo state (a fake session flag and local edits) lives in a cookie and
// sessionStorage; none of it is a credential.
import type {
  CustomerDetail, CustomerQuery, CustomerRow, EnrolStart, HistoryEntry, Order, OrderDetail, OrderQuery,
  OrderSummary, PageMeta, Reconfirm, Session, SignInResult,
} from './types';

const STORE = import.meta.env.PUBLIC_STORE_NAME || 'Example Store';
const PER_PAGE = 50;
const delay = () => new Promise((r) => setTimeout(r, 120));

function cookie(name: string): string {
  const m = document.cookie.match(new RegExp(`(?:^|; )${name}=([^;]*)`));
  return m ? decodeURIComponent(m[1] ?? '') : '';
}
function setCookie(name: string, v: string) {
  document.cookie = `${name}=${encodeURIComponent(v)}; path=/; SameSite=Strict`;
}

interface Seed {
  n: number; at: string; email: string; cust: string | null; status: string; pay: string; ful: string; items: number; total: number;
}
const SEEDS: Seed[] = [
  { n: 10482, at: '2026-12-09T14:12:00+08:00', email: 'marcus.lee@example.com', cust: '7f3c9a2e-41d8-4b6e-9c0a-2d5e8b1f6a73', status: 'processing', pay: 'paid', ful: 'pending', items: 4, total: 1436 },
  { n: 10481, at: '2026-12-09T11:47:00+08:00', email: 'dana.ortiz@example.com', cust: 'c-dana', status: 'on_hold', pay: 'authorized', ful: 'pending', items: 1, total: 389 },
  { n: 10480, at: '2026-12-08T22:05:00+08:00', email: 'tom.becker@example.com', cust: 'c-tom', status: 'completed', pay: 'paid', ful: 'delivered', items: 2, total: 742.5 },
  { n: 10479, at: '2026-12-08T18:31:00+08:00', email: 'sam.whitfield@example.com', cust: 'c-sam', status: 'cancelled', pay: 'failed', ful: 'cancelled', items: 1, total: 215 },
  { n: 10478, at: '2026-12-08T09:02:00+08:00', email: 'rina.kapoor@example.com', cust: 'c-rina', status: 'confirmed', pay: 'paid', ful: 'shipped', items: 4, total: 1512 },
  { n: 10477, at: '2026-12-07T16:44:00+08:00', email: 'alex.ng@example.com', cust: null, status: 'refunded', pay: 'refunded', ful: 'returned', items: 1, total: 389 },
  { n: 10476, at: '2026-12-07T10:20:00+08:00', email: 'kim.hart@example.com', cust: null, status: 'pending', pay: 'pending', ful: 'pending', items: 2, total: 598 },
];
const UNPAID: Seed = { n: 10483, at: '2026-12-10T08:15:00+08:00', email: 'lena.fox@example.com', cust: null, status: 'pending', pay: 'pending', ful: 'pending', items: 2, total: 598 };
const OLD: Seed[] = [
  { n: 9815, at: '2026-08-04T10:00:00+08:00', email: 'marcus.lee@example.com', cust: '7f3c9a2e-41d8-4b6e-9c0a-2d5e8b1f6a73', status: 'completed', pay: 'paid', ful: 'delivered', items: 2, total: 992 },
  { n: 8840, at: '2026-03-12T10:00:00+08:00', email: 'marcus.lee@example.com', cust: '7f3c9a2e-41d8-4b6e-9c0a-2d5e8b1f6a73', status: 'completed', pay: 'paid', ful: 'delivered', items: 1, total: 389 },
];

function summary(s: Seed): OrderSummary {
  return {
    id: `BW-${String(s.n).padStart(5, '0')}`, order_number: `BW-${String(s.n).padStart(5, '0')}`,
    customer_id: s.cust, customer_email: s.email, status: s.status, payment_status: s.pay, fulfillment_status: s.ful,
    currency: 'USD', total: s.total.toFixed(2), item_count: s.items, created_at: s.at,
  };
}

function detail(s: Seed): OrderDetail {
  const wheels = s.n === 10482;
  const items = wheels
    ? [
        { id: 'i1', product_id: 'p1', name: 'Alloy Wheel 18×8.5 · Gloss Black', sku: 'AW-1885-GB', quantity: 4, price: '349.00', total: '1396.00' },
        { id: 'i2', product_id: 'p2', name: 'Lug nut kit M12×1.5 · Black', sku: 'LN-M12-BK', quantity: 1, price: '40.00', total: '40.00' },
      ]
    : [{ id: 'i1', product_id: 'p1', name: 'Alloy Wheel 18×8.5 · Gloss Black', sku: 'AW-1885-GB', quantity: s.items, price: (s.total / s.items).toFixed(2), total: s.total.toFixed(2) }];
  const paid = s.pay === 'paid' || s.pay === 'refunded';
  const base: Order = {
    ...summary(s),
    subtotal: s.total.toFixed(2), tax_total: '0.00', shipping_total: '0.00', discount_total: '0.00', coupon_code: null,
    items,
    payments: paid
      ? [{ id: 'pay1', amount: s.total.toFixed(2), currency: 'USD', status: s.pay, gateway: 'airwallex', card_brand: 'Visa', card_last_four: '4242', processed_at: s.at,
          refunds: s.pay === 'refunded' ? [{ id: 'r1', amount: s.total.toFixed(2), currency: 'USD', status: 'succeeded', reason: 'Item returned', created_at: s.at }] : [] }]
      : [],
    billing_address: null,
    shipping_address: { name: 'Marcus Lee', address1: '2207 Barton Springs Rd', city: 'Austin', state: 'TX', zip: '78704', country: 'United States' },
    notes: wheels ? 'Please ship after 15 Dec.' : null,
  };
  const history: HistoryEntry[] = [{ at: s.at, text: paid ? 'Order placed, payment captured' : 'Order placed' }];
  if (wheels) history.push({ at: '2026-12-09T14:30:00+08:00', text: 'Status Confirmed → Processing · owner@example.com (CLI)' });
  const cust = CUSTOMERS.find((c) => c.id === s.cust);
  return {
    ...base,
    customer: { name: cust?.name ?? s.email.split('@')[0]!.replace('.', ' ').replace(/\b\w/g, (c) => c.toUpperCase()), email: s.email, phone: wheels ? '+1 512 555 0148' : null },
    history,
  };
}

const CUSTOMERS: (CustomerRow & { phone: string | null; marketing: boolean })[] = [
  { id: '7f3c9a2e-41d8-4b6e-9c0a-2d5e8b1f6a73', name: 'Marcus Lee', email: 'marcus.lee@example.com', created_at: '2026-03-12T10:00:00+08:00', order_count: 3, total_spent: '2817.00', confirmed: true, phone: '+1 512 555 0148', marketing: true },
  { id: 'c-dana', name: 'Dana Ortiz', email: 'dana.ortiz@example.com', created_at: '2026-12-02T10:00:00+08:00', order_count: 1, total_spent: '389.00', confirmed: true, phone: null, marketing: false },
  { id: 'c-tom', name: 'Tom Becker', email: 'tom.becker@example.com', created_at: '2025-07-18T10:00:00+08:00', order_count: 6, total_spent: '4102.50', confirmed: true, phone: null, marketing: false },
  { id: 'c-sam', name: 'Sam Whitfield', email: 'sam.whitfield@example.com', created_at: '2026-12-08T10:00:00+08:00', order_count: 1, total_spent: '0.00', confirmed: false, phone: null, marketing: false },
  { id: 'c-rina', name: 'Rina Kapoor', email: 'rina.kapoor@example.com', created_at: '2026-09-30T10:00:00+08:00', order_count: 2, total_spent: '1901.00', confirmed: true, phone: null, marketing: true },
];

// ---- local edits (stub only) ----
const KEY = 'rc-stub-edits';
type Edit = { status?: string; payment_status?: string; fulfillment_status?: string; history?: HistoryEntry[]; refunded?: number };
function edits(): Record<string, Edit> {
  try { return JSON.parse(sessionStorage.getItem(KEY) || '{}') as Record<string, Edit>; } catch { return {}; }
}
function saveEdit(id: string, patch: (e: Edit) => void) {
  const all = edits();
  const e = all[id] ?? {};
  patch(e);
  all[id] = e;
  sessionStorage.setItem(KEY, JSON.stringify(all));
}
function applyEdit<T extends OrderSummary>(o: T): T {
  const e = edits()[o.id];
  if (!e) return o;
  return { ...o, status: e.status ?? o.status, payment_status: e.payment_status ?? o.payment_status, fulfillment_status: e.fulfillment_status ?? o.fulfillment_status };
}

// ---- session ----
export function stubSession(): Session | null {
  // Demo switch: ?stub=2fa or ?stub=no2fa flips the fake account, ?stub=out signs it out.
  const sw = new URLSearchParams(location.search).get('stub');
  if (sw === '2fa') setCookie('rc_stub_session', 'in2fa');
  if (sw === 'no2fa') setCookie('rc_stub_session', 'in');
  if (sw === 'out') setCookie('rc_stub_session', 'out');
  const c = cookie('rc_stub_session');
  if (c === 'out') return null;
  return { email: 'owner@example.com', store: STORE, twoFactor: c === 'in2fa' };
}
export async function stubSignIn(_email: string, _password: string): Promise<SignInResult> {
  await delay();
  const has2fa = cookie('rc_stub_2fa') === '1';
  if (has2fa) return { needsCode: true, offerEnrol: false };
  setCookie('rc_stub_session', 'in');
  const offered = cookie('rc_stub_offered') === '1';
  setCookie('rc_stub_offered', '1');
  return { needsCode: false, offerEnrol: !offered };
}
export async function stubVerifyCode(code: string): Promise<void> {
  await delay();
  if (code === '000000' || !/^\d{6}$/.test(code)) throw new Error('Email, password or code is wrong. Start again.');
  setCookie('rc_stub_session', 'in2fa');
}
export async function stubEnrolStart(): Promise<EnrolStart> {
  await delay();
  return {
    secret: 'JBSW Y3DP EHPK 3PXP',
    otpauthUri: 'otpauth://totp/rCommerce%20Admin:owner@example.com?secret=JBSWY3DPEHPK3PXP&issuer=rCommerce%20Admin',
    qrSvg: '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 21 21" role="img" aria-label="QR code placeholder"><rect width="21" height="21" fill="#FCFAF6"/><g fill="#241A14"><rect x="1" y="1" width="6" height="6"/><rect x="14" y="1" width="6" height="6"/><rect x="1" y="14" width="6" height="6"/><rect x="9" y="3" width="2" height="2"/><rect x="10" y="9" width="3" height="2"/><rect x="15" y="10" width="2" height="4"/><rect x="9" y="15" width="4" height="2"/><rect x="17" y="16" width="2" height="3"/></g><g fill="#FCFAF6"><rect x="2" y="2" width="4" height="4"/><rect x="15" y="2" width="4" height="4"/><rect x="2" y="15" width="4" height="4"/></g><g fill="#241A14"><rect x="3" y="3" width="2" height="2"/><rect x="16" y="3" width="2" height="2"/><rect x="3" y="16" width="2" height="2"/></g></svg>',
  };
}
export async function stubEnrolConfirm(code: string): Promise<string[]> {
  await delay();
  if (!/^\d{6}$/.test(code) || code === '000000') throw new Error('That code is not right. Check the app and try again.');
  setCookie('rc_stub_2fa', '1');
  setCookie('rc_stub_session', 'in2fa');
  return ['7KQ2-M9XD', 'P4TR-8VNA', 'H2WC-6LZE', 'Y9FB-3QJS', 'C5NU-1RGK', 'X8DM-4TPW'];
}
export async function stubReconfirm(r: Reconfirm): Promise<void> {
  await delay();
  if (r.kind === 'code' && (!/^\d{6}$/.test(r.value) || r.value === '000000')) throw new Error('That code is not right. Try again.');
  if (r.kind === 'password' && !r.value) throw new Error('Enter your password.');
}
export async function stubSignOut(): Promise<void> {
  setCookie('rc_stub_session', 'out');
}

// ---- orders ----
export async function stubListOrders(q: OrderQuery): Promise<{ orders: OrderSummary[]; meta: PageMeta }> {
  await delay();
  let rows = SEEDS.map(summary).map(applyEdit);
  const filtered = !!(q.q || (q.status && q.status !== 'all') || (q.payment && q.payment !== 'any'));
  if (q.q) {
    const t = q.q.toLowerCase().replace(/^#/, '');
    rows = rows.filter((o) => o.order_number.toLowerCase().includes(t) || o.customer_email.toLowerCase().includes(t));
  }
  if (q.status && q.status !== 'all') rows = rows.filter((o) => o.status === q.status);
  if (q.payment && q.payment !== 'any') rows = rows.filter((o) => o.payment_status === q.payment);
  const total = filtered ? rows.length : 1284;
  const page = q.page ?? 1;
  if (page > 1) rows = [];
  return { orders: rows, meta: { total, page, per_page: PER_PAGE, total_pages: Math.ceil(total / PER_PAGE) } };
}
export async function stubGetOrder(id: string): Promise<OrderDetail> {
  await delay();
  const s = [...SEEDS, UNPAID, ...OLD].find((x) => summary(x).id === id);
  if (!s) throw new Error(`Order ${id} not found`);
  const d = applyEdit(detail(s));
  const e = edits()[id];
  if (e?.history) d.history = [...d.history, ...e.history];
  if (e?.refunded) {
    const pay = d.payments[0];
    if (pay) pay.refunds = [...pay.refunds, { id: 'r-new', amount: e.refunded.toFixed(2), currency: 'USD', status: 'succeeded', reason: null, created_at: new Date().toISOString() }];
  }
  return d;
}
const who = 'owner@example.com';
export async function stubChangeStatus(id: string, from: string, to: string, note: string): Promise<void> {
  await delay();
  saveEdit(id, (e) => {
    e.status = to;
    (e.history ??= []).push({ at: new Date().toISOString(), text: `Status ${from} → ${to} · ${who}${note ? ` · ${note}` : ''}` });
  });
}
export async function stubAddShipment(id: string, carrier: string, tracking: string, full: boolean): Promise<void> {
  await delay();
  saveEdit(id, (e) => {
    e.fulfillment_status = full ? 'shipped' : 'partial';
    (e.history ??= []).push({ at: new Date().toISOString(), text: `Shipment added (${carrier} ${tracking}) · ${who}` });
  });
}
export async function stubRefund(id: string, amount: number, reason: string): Promise<void> {
  await delay();
  saveEdit(id, (e) => {
    e.refunded = (e.refunded ?? 0) + amount;
    (e.history ??= []).push({ at: new Date().toISOString(), text: `Refund $${amount.toFixed(2)} (${reason}) · ${who}` });
  });
}
export async function stubCancel(id: string, reason: string, refunded: number): Promise<void> {
  await delay();
  saveEdit(id, (e) => {
    e.status = 'cancelled';
    if (refunded) { e.refunded = refunded; e.payment_status = 'refunded'; }
    (e.history ??= []).push({ at: new Date().toISOString(), text: `Order cancelled (${reason})${refunded ? `, refunded $${refunded.toFixed(2)}` : ''} · ${who}` });
  });
}

// ---- customers ----
export async function stubListCustomers(q: CustomerQuery): Promise<{ customers: CustomerRow[]; meta: PageMeta }> {
  await delay();
  let rows: CustomerRow[] = CUSTOMERS;
  const filtered = !!(q.q || (q.account && q.account !== 'all'));
  if (q.q) {
    const t = q.q.toLowerCase();
    rows = rows.filter((c) => c.name.toLowerCase().includes(t) || c.email.toLowerCase().includes(t));
  }
  if (q.account === 'confirmed') rows = rows.filter((c) => c.confirmed);
  if (q.account === 'unconfirmed') rows = rows.filter((c) => !c.confirmed);
  if (q.account === 'marketing') rows = rows.filter((c) => CUSTOMERS.find((x) => x.id === c.id)?.marketing);
  const total = filtered ? rows.length : 3906;
  if ((q.page ?? 1) > 1) rows = [];
  return { customers: rows, meta: { total, page: q.page ?? 1, per_page: PER_PAGE, total_pages: Math.ceil(total / PER_PAGE) } };
}
export async function stubGetCustomer(id: string): Promise<CustomerDetail> {
  await delay();
  const c = CUSTOMERS.find((x) => x.id === id || (id.startsWith('7f3c9a2e') && x.id === '7f3c9a2e-41d8-4b6e-9c0a-2d5e8b1f6a73'));
  if (!c) throw new Error('Customer not found');
  const orders = [...SEEDS, ...OLD].filter((s) => s.cust === c.id).map(summary).map(applyEdit);
  return {
    id: c.id, name: c.name, email: c.email, phone: c.phone, confirmed: c.confirmed, accepts_marketing: c.marketing, currency: 'USD', tax_exempt: false,
    created_at: c.created_at, order_count: c.order_count, total_spent: c.total_spent,
    addresses: [{ address1: '2207 Barton Springs Rd', city: 'Austin', state: 'TX', zip: '78704', country: 'United States' }],
    orders,
  };
}
