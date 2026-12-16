import { getOrder, listOrders } from '../api';
import { debounce, html, mount, $, param } from '../dom';
import { canCancel } from '../lifecycle';
import { dateTimeCompact, dateTimeFull, dateTimeShort, fulfilPill, label, maskEmail, money, num, paymentPill, statusPill } from '../format';
import type { OrderQuery } from '../types';
import { addressHtml, cardText, orderHref, paidTotals, showError } from './common';

export async function ordersView(root: HTMLElement): Promise<void> {
  const q: OrderQuery = { q: '', status: 'all', payment: 'any', range: '30d', page: 1 };
  root.innerHTML = html`
<div class="h-row"><h2>Orders</h2><span class="crumb" id="count" aria-live="polite"></span></div>
<div class="filters">
  <input id="oq" type="search" placeholder="Order number or email" aria-label="Search orders">
  <select id="os" aria-label="Order status"><option value="all">All statuses</option><option value="pending">Pending</option><option value="confirmed">Confirmed</option><option value="processing">Processing</option><option value="on_hold">On hold</option><option value="shipped">Shipped</option><option value="delivered">Delivered</option><option value="completed">Completed</option><option value="cancelled">Cancelled</option><option value="refunded">Refunded</option></select>
  <select id="op" aria-label="Payment"><option value="any">Any payment</option><option value="paid">Paid</option><option value="pending">Pending</option><option value="failed">Failed</option><option value="refunded">Refunded</option></select>
  <select id="od" aria-label="Date range"><option value="30d">Last 30 days</option><option value="today">Today</option><option value="7d">Last 7 days</option><option value="year">This year</option><option value="all">All time</option></select>
</div>
<div id="res"></div>`.s;

  const res = $('#res', root);
  const count = $('#count', root);

  async function load() {
    try {
      const { orders, meta } = await listOrders(q);
      count.textContent = `${meta.total.toLocaleString('en-GB')} orders`;
      const from = orders.length ? (meta.page - 1) * meta.per_page + 1 : 0;
      const to = (meta.page - 1) * meta.per_page + orders.length;
      const rows = orders.map((o) => html`<tr><td><a href="${orderHref('order', o.id)}" class="mono">#${o.order_number}</a></td><td>${dateTimeShort(o.created_at)}</td><td class="mono">${maskEmail(o.customer_email)}</td><td>${statusPill(o.status)}</td><td>${paymentPill(o.payment_status)}</td><td>${fulfilPill(o.fulfillment_status)}</td><td class="num">${o.item_count}</td><td class="num">${money(o.total, o.currency)}</td></tr>`);
      mount(res, html`
<div class="tablewrap"><table>
<thead><tr><th>Order</th><th>Placed</th><th>Customer</th><th>Status</th><th>Payment</th><th>Fulfilment</th><th class="num">Items</th><th class="num">Total</th></tr></thead>
<tbody>${rows}</tbody></table>${orders.length ? '' : html`<p class="empty">No orders match.</p>`}</div>
<div class="pager"><span>Showing ${from}–${to} of ${meta.total.toLocaleString('en-GB')}</span><div class="btns"><button class="btn" type="button" id="prev" ${meta.page <= 1 ? 'disabled' : ''}>Previous</button><button class="btn" type="button" id="next" ${meta.page >= meta.total_pages ? 'disabled' : ''}>Next</button></div></div>`);
      document.getElementById('prev')?.addEventListener('click', () => { q.page = (q.page ?? 1) - 1; void load(); });
      document.getElementById('next')?.addEventListener('click', () => { q.page = (q.page ?? 1) + 1; void load(); });
    } catch (e) {
      mount(res, html`<div class="err" role="alert">${e instanceof Error ? e.message : 'Could not load orders.'}</div>`);
    }
  }
  const reload = () => { q.page = 1; void load(); };
  $<HTMLInputElement>('#oq', root).addEventListener('input', debounce((ev: Event) => { q.q = (ev.target as HTMLInputElement).value.trim(); reload(); }, 250));
  $<HTMLSelectElement>('#os', root).addEventListener('change', (ev) => { q.status = (ev.target as HTMLSelectElement).value; reload(); });
  $<HTMLSelectElement>('#op', root).addEventListener('change', (ev) => { q.payment = (ev.target as HTMLSelectElement).value; reload(); });
  $<HTMLSelectElement>('#od', root).addEventListener('change', (ev) => { q.range = (ev.target as HTMLSelectElement).value; reload(); });
  await load();
}

export async function orderView(root: HTMLElement): Promise<void> {
  const id = param('id');
  try {
    const o = await getOrder(id);
    document.title = `Order #${o.order_number} · rCommerce Admin`;
    const pay = o.payments[0];
    const { refunded, left } = paidTotals(o);
    const items = o.items.map((i) => html`<tr><td class="prod">${i.name}${i.sku ? html`<small class="mono">${i.sku}</small>` : ''}</td><td class="num">${i.quantity}</td><td class="num">${money(i.price, o.currency)}</td><td class="num">${money(i.total, o.currency)}</td></tr>`);
    const canShip = !['cancelled', 'refunded', 'shipped', 'delivered', 'completed'].includes(o.status) && ['pending', 'partial'].includes(o.fulfillment_status);
    const actions = html`<div class="actbar">
      ${canShip ? html`<a class="btn primary" href="${orderHref('order-ship', o.id)}">Add shipment</a>` : ''}
      <a class="btn" href="${orderHref('order-status', o.id)}">Change status</a>
      ${o.payment_status === 'paid' && left > 0 ? html`<a class="btn" href="${orderHref('order-refund', o.id)}">Refund</a>` : ''}
      ${canCancel(o.status) ? html`<a class="btn danger" href="${orderHref('order-cancel', o.id)}">Cancel order</a>` : ''}</div>`;
    const c = o.customer;
    root.innerHTML = html`
${param('done') === '1' ? html`<div class="ok" role="status">Saved. The change is in the history below.</div>` : ''}
<div class="crumb"><a href="/orders/">Orders</a> / #${o.order_number}</div>
<div class="h-row"><div style="display:grid;gap:6px"><h2 class="mono" style="font-family:var(--f-display)">Order #${o.order_number}</h2>
<div style="display:flex;gap:6px;flex-wrap:wrap">${statusPill(o.status)}${paymentPill(o.payment_status)}${fulfilPill(o.fulfillment_status, `Fulfilment ${label(o.fulfillment_status).toLowerCase()}`)}</div></div>
<span class="crumb">Placed ${dateTimeFull(o.created_at)}</span></div>
${actions}
<div class="cols">
<div style="display:grid;gap:16px;min-width:0">
<div class="panel"><h3>Items</h3>
<div class="tablewrap" style="border:0"><table><thead><tr><th>Product</th><th class="num">Qty</th><th class="num">Price</th><th class="num">Total</th></tr></thead><tbody>${items}</tbody></table></div>
<div class="totals"><span>Subtotal</span><span>${money(o.subtotal, o.currency)}</span><span>Shipping</span><span>${money(o.shipping_total, o.currency)}</span><span>Tax</span><span>${money(o.tax_total, o.currency)}</span>${num(o.discount_total) ? html`<span>Discount</span><span>−${money(o.discount_total, o.currency)}</span>` : ''}<span class="grand">Total</span><span class="grand">${money(o.total, o.currency)} ${o.currency}</span></div></div>
<div class="panel"><h3>Payment</h3><dl class="kv"><dt>Method</dt><dd>${pay ? cardText(pay) : 'No payment taken'}</dd><dt>Status</dt><dd>${label(o.payment_status)}${pay?.processed_at ? html`, ${dateTimeCompact(pay.processed_at)}` : ''}</dd><dt>Refunds</dt><dd>${refunded > 0 ? money(refunded, o.currency) : 'None'}</dd></dl></div>
<div class="panel"><h3>History</h3><ul class="timeline">${o.history.map((h) => html`<li><time>${dateTimeCompact(h.at)}</time><span>${h.text}</span></li>`)}</ul></div>
</div>
<div style="display:grid;gap:16px;min-width:0;align-content:start">
<div class="panel"><h3>Customer</h3><dl class="kv"><dt>Name</dt><dd>${o.customer_id ? html`<a href="${orderHref('customer', o.customer_id)}" style="color:var(--rust-deep)">${c?.name}</a>` : c?.name}</dd><dt>Email</dt><dd>${c?.email}</dd>${c?.phone ? html`<dt>Phone</dt><dd>${c.phone}</dd>` : ''}</dl>
<p class="audit">Opening this page is logged: who viewed it, and when.</p></div>
<div class="panel"><h3>Shipping address</h3><p style="margin:0">${addressHtml(o.shipping_address)}</p></div>
<div class="panel"><h3>Billing address</h3><p style="margin:0;${o.billing_address ? '' : 'color:var(--muted)'}">${o.billing_address ? addressHtml(o.billing_address) : 'Same as shipping'}</p></div>
<div class="panel"><h3>Invoice</h3><button class="btn" type="button" id="inv">View invoice</button><p class="fine" id="invmsg" style="margin:0" hidden></p></div>
${o.notes ? html`<div class="panel"><h3>Customer note</h3><p style="margin:0;font-size:14px">"${o.notes}"</p></div>` : ''}
</div></div>`.s;
    $('#inv', root).addEventListener('click', () => {
      if (import.meta.env.PUBLIC_ADMIN_STUB === '1') {
        const m = $('#invmsg', root);
        m.textContent = 'Invoices are not part of the demo data.';
        m.hidden = false;
        return;
      }
      location.assign(`${(import.meta.env.PUBLIC_API_BASE ?? '').replace(/\/$/, '')}/api/v1/orders/${encodeURIComponent(o.id)}/invoice`);
    });
  } catch (e) {
    showError(root, e);
  }
}
