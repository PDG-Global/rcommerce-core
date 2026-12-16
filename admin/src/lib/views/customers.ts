import { getCustomer, listCustomers } from '../api';
import { debounce, html, mount, $, param } from '../dom';
import { dateOnly, maskEmail, money, statusPill } from '../format';
import type { CustomerQuery } from '../types';
import { addressLines, orderHref, showError } from './common';

export async function customersView(root: HTMLElement): Promise<void> {
  const q: CustomerQuery = { q: '', account: 'all', joined: 'any', page: 1 };
  root.innerHTML = html`
<div class="h-row"><h2>Customers</h2><span class="crumb" id="count" aria-live="polite"></span></div>
<div class="filters"><input id="cq" type="search" placeholder="Name or email" aria-label="Search customers">
<select id="cs" aria-label="Account"><option value="all">All accounts</option><option value="confirmed">Email confirmed</option><option value="unconfirmed">Not confirmed</option><option value="marketing">Accepts marketing</option></select>
<select id="cd" aria-label="Joined"><option value="any">Any time</option><option value="30d">Last 30 days</option><option value="year">This year</option></select></div>
<div id="res"></div>`.s;
  const res = $('#res', root);
  async function load() {
    try {
      const { customers, meta } = await listCustomers(q);
      $('#count', root).textContent = `${meta.total.toLocaleString('en-GB')} customers`;
      const from = customers.length ? (meta.page - 1) * meta.per_page + 1 : 0;
      const to = (meta.page - 1) * meta.per_page + customers.length;
      const rows = customers.map((c) => html`<tr><td><a href="${orderHref('customer', c.id)}">${c.name}</a></td><td class="mono">${maskEmail(c.email)}</td><td>${dateOnly(c.created_at)}</td><td class="num">${c.order_count ?? '—'}</td><td class="num">${c.total_spent === null ? '—' : money(c.total_spent)}</td><td>${c.confirmed ? html`<span class="pill p-ok">Confirmed</span>` : html`<span class="pill p-warn">Not confirmed</span>`}</td></tr>`);
      mount(res, html`<div class="tablewrap"><table>
<thead><tr><th>Customer</th><th>Email</th><th>Joined</th><th class="num">Orders</th><th class="num">Spent</th><th>Account</th></tr></thead>
<tbody>${rows}</tbody></table>${customers.length ? '' : html`<p class="empty">No customers match.</p>`}</div>
<div class="pager"><span>Showing ${from}–${to} of ${meta.total.toLocaleString('en-GB')}</span><div class="btns"><button class="btn" type="button" id="prev" ${meta.page <= 1 ? 'disabled' : ''}>Previous</button><button class="btn" type="button" id="next" ${meta.page >= meta.total_pages ? 'disabled' : ''}>Next</button></div></div>`);
      document.getElementById('prev')?.addEventListener('click', () => { q.page = (q.page ?? 1) - 1; void load(); });
      document.getElementById('next')?.addEventListener('click', () => { q.page = (q.page ?? 1) + 1; void load(); });
    } catch (e) {
      mount(res, html`<div class="err" role="alert">${e instanceof Error ? e.message : 'Could not load customers.'}</div>`);
    }
  }
  const reload = () => { q.page = 1; void load(); };
  $<HTMLInputElement>('#cq', root).addEventListener('input', debounce((ev: Event) => { q.q = (ev.target as HTMLInputElement).value.trim(); reload(); }, 250));
  $<HTMLSelectElement>('#cs', root).addEventListener('change', (ev) => { q.account = (ev.target as HTMLSelectElement).value; reload(); });
  $<HTMLSelectElement>('#cd', root).addEventListener('change', (ev) => { q.joined = (ev.target as HTMLSelectElement).value; reload(); });
  await load();
}

export async function customerView(root: HTMLElement): Promise<void> {
  try {
    const c = await getCustomer(param('id'));
    document.title = `${c.name} · rCommerce Admin`;
    const orders = c.orders === null
      ? html`<p class="empty">A customer's orders need an admin endpoint the API does not have yet.</p>`
      : html`<div class="tablewrap" style="border:0"><table><thead><tr><th>Order</th><th>Placed</th><th>Status</th><th class="num">Total</th></tr></thead><tbody>${c.orders.map((o) => html`<tr><td><a href="${orderHref('order', o.id)}" class="mono">#${o.order_number}</a></td><td>${dateOnly(o.created_at)}</td><td>${statusPill(o.status)}</td><td class="num">${money(o.total, o.currency)}</td></tr>`)}</tbody></table>${c.orders.length ? '' : html`<p class="empty">No orders yet.</p>`}</div>`;
    root.innerHTML = html`
<div class="crumb"><a href="/customers/">Customers</a> / ${c.name}</div>
<div class="h-row"><h2>${c.name}</h2>${c.confirmed ? html`<span class="pill p-ok">Email confirmed</span>` : html`<span class="pill p-warn">Email not confirmed</span>`}</div>
<div class="cols">
<div style="display:grid;gap:16px;min-width:0">
<div class="panel"><h3>Orders</h3>${orders}</div>
<div class="actions-slot"><b>Actions · phase 2</b>Edit details, reset password or disable the account, behind a fresh authenticator code.</div>
</div>
<div style="display:grid;gap:16px;min-width:0;align-content:start">
<div class="panel"><h3>Contact</h3><dl class="kv"><dt>Email</dt><dd>${c.email}</dd><dt>Phone</dt><dd>${c.phone ?? '—'}</dd><dt>Marketing</dt><dd>${c.accepts_marketing ? 'Opted in' : 'Not opted in'}</dd><dt>Currency</dt><dd>${c.currency}</dd><dt>Tax exempt</dt><dd>${c.tax_exempt ? 'Yes' : 'No'}</dd></dl>
<p class="audit">Opening this page is logged: who viewed it, and when.</p></div>
<div class="panel"><h3>Summary</h3><dl class="kv"><dt>Customer since</dt><dd>${dateOnly(c.created_at)}</dd><dt>Orders</dt><dd>${c.order_count ?? '—'}</dd><dt>Total spent</dt><dd>${c.total_spent === null ? '—' : money(c.total_spent)}</dd></dl></div>
<div class="panel"><h3>Addresses</h3>${c.addresses.length ? c.addresses.map((a) => html`<p style="margin:0">${addressLines(a).map((l, i) => html`${i ? html`<br>` : ''}${l}`)}</p>`) : html`<p style="margin:0;color:var(--muted)">None saved</p>`}</div>
</div></div>`.s;
  } catch (e) {
    showError(root, e, html`<a class="btn" href="/customers/">Back to customers</a>`);
  }
}
