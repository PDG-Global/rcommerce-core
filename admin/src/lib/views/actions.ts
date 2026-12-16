import { addShipment, cancelOrder, changeStatus, getOrder, refundOrder, reconfirm } from '../api';
import { html, $, param, type Raw } from '../dom';
import { allowedMoves, canCancel, isUnpaidConfirm, moveLabel } from '../lifecycle';
import { label, money, num, plain, statusPill } from '../format';
import { requireSession } from '../shell';
import { mountReconfirm, reconfirmBlock, type ReconfirmField } from '../reconfirm';
import type { OrderDetail, Session } from '../types';
import { cardText, orderHref, paidTotals, showError } from './common';

function head(o: OrderDetail, what: string): Raw {
  return html`<span class="eyebrow"><a href="${orderHref('order', o.id)}" style="color:inherit">Order #${o.order_number}</a> · ${what}</span>`;
}
const back = (o: OrderDetail, text = 'Back to order') =>
  html`<a class="btn" href="${orderHref('order', o.id)}" style="text-align:center;text-decoration:none">${text}</a>`;

function setBusy(form: HTMLFormElement, busy: boolean) {
  form.querySelectorAll<HTMLButtonElement>('button[type=submit]').forEach((b) => (b.disabled = busy));
}
function showErr(form: HTMLFormElement, msg: string | null) {
  let el = form.querySelector<HTMLElement>('[data-err]');
  if (!msg) { el?.remove(); return; }
  if (!el) {
    el = document.createElement('div');
    el.className = 'err';
    el.setAttribute('role', 'alert');
    el.dataset.err = '1';
    form.querySelector('button[type=submit]')?.before(el);
  }
  el.textContent = msg;
}
function done(o: OrderDetail) { location.assign(`${orderHref('order', o.id)}&done=1`); }

async function load(root: HTMLElement): Promise<{ o: OrderDetail; s: Session } | null> {
  const s = await requireSession();
  try {
    const o = await getOrder(param('id'));
    return { o, s };
  } catch (e) {
    showError(root, e);
    return null;
  }
}

/** Runs the fresh-credential check, then the action. */
async function guarded(form: HTMLFormElement, rc: ReconfirmField | null, act: () => Promise<void>) {
  setBusy(form, true);
  showErr(form, null);
  try {
    if (rc) await reconfirm(rc.read());
    await act();
  } catch (e) {
    rc?.clear();
    showErr(form, e instanceof Error ? e.message : 'Something went wrong.');
    setBusy(form, false);
  }
}

// ---- change status ----
export async function statusView(root: HTMLElement): Promise<void> {
  const r = await load(root);
  if (!r) return;
  const { o, s } = r;
  const moves = allowedMoves(o.status);
  const unpaid = o.status === 'pending' && o.payment_status !== 'paid';
  const nowPill = unpaid ? html`${statusPill(o.status)} · payment not received` : statusPill(o.status);
  if (!moves.length) {
    root.innerHTML = html`<div class="card wide">${head(o, 'Change status')}<h2 style="font-size:18px">Change order status</h2>
      <dl class="sum"><dt>Now</dt><dd>${statusPill(o.status)}</dd></dl>
      <p class="fine" style="margin:0">No further status changes are possible from here. To cancel or refund, use the order page.</p>${back(o)}</div>`.s;
    return;
  }
  root.innerHTML = html`<form class="card wide" novalidate>
  ${head(o, 'Change status')}
  <h2 style="font-size:18px">Change order status</h2>
  <dl class="sum"><dt>Now</dt><dd>${nowPill}</dd></dl>
  <div class="field"><label for="ns">New status</label><select id="ns">${moves.map((m) => html`<option value="${m}">${moveLabel(o.status, m)}</option>`)}</select></div>
  <p class="fine" style="margin:0" data-hint>To cancel or refund, use <a href="${orderHref('order-cancel', o.id)}" style="color:inherit">Cancel order</a> or <a href="${orderHref('order-refund', o.id)}" style="color:inherit">Refund</a>: those put stock back and move money.</p>
  <p class="toast warnbox" data-warn hidden>This marks the order as accepted although it isn't paid. It is logged like a refund, with your name and note.</p>
  <div class="field"><label for="nn" data-notelabel>Note for the history (optional)</label><textarea id="nn" rows="2" placeholder="Why the change"></textarea></div>
  <div data-rc hidden>${reconfirmBlock(s)}</div>
  <p class="logged" data-logged></p>
  <button class="btn primary" type="submit">Change status</button>${back(o)}
</form>`.s;
  const form = $<HTMLFormElement>('form', root);
  const sel = $<HTMLSelectElement>('#ns', form);
  const note = $<HTMLTextAreaElement>('#nn', form);
  const rcWrap = $('[data-rc]', form);
  const rc = mountReconfirm(rcWrap);
  const sync = () => {
    const to = sel.value;
    const gated = isUnpaidConfirm(o.status, to);
    rcWrap.hidden = !gated;
    $('[data-warn]', form).hidden = !gated;
    $('[data-hint]', form).hidden = gated;
    $('[data-notelabel]', form).textContent = gated ? 'Note for the history (required)' : 'Note for the history (optional)';
    note.placeholder = gated ? 'e.g. Paid by bank transfer, ref 2291' : 'Why the change';
    $('button[type=submit]', form).textContent = gated ? 'Confirm without payment' : 'Change status';
    $('[data-logged]', form).textContent = `Saved to the order's history as: ${label(o.status)} → ${gated ? 'Confirmed (without payment)' : label(to)}, by ${s.email}, with your note.`;
  };
  sel.addEventListener('change', sync);
  sync();
  form.addEventListener('submit', (ev) => {
    ev.preventDefault();
    const to = sel.value;
    const gated = isUnpaidConfirm(o.status, to);
    if (gated && !note.value.trim()) { showErr(form, 'Add a note for the history.'); return; }
    void guarded(form, gated ? rc : null, async () => { await changeStatus(o.id, o.status, to, note.value.trim()); done(o); });
  });
}

// ---- add shipment ----
const CARRIERS = ['FedEx', 'DHL', 'UPS', 'USPS', 'Other'];
export async function shipView(root: HTMLElement): Promise<void> {
  const r = await load(root);
  if (!r) return;
  const { o } = r;
  const lines = o.items.map((i) => html`<tr><td>${i.name}</td><td class="num">Ship <input type="number" min="0" max="${i.quantity}" value="${i.quantity}" data-item="${i.id}" data-max="${i.quantity}" aria-label="quantity for ${i.name}"> of ${i.quantity}</td></tr>`);
  root.innerHTML = html`<form class="card wide" novalidate>
  ${head(o, 'Add shipment')}
  <h2 style="font-size:18px">Add a shipment</h2>
  <table class="lines"><tbody>${lines}</tbody></table>
  <div class="field"><label for="cr">Carrier</label><select id="cr">${CARRIERS.map((c) => html`<option>${c}</option>`)}</select></div>
  <div class="field"><label for="tn">Tracking number</label><input id="tn" autocomplete="off"></div>
  <label class="fine check"><input type="checkbox" id="nt" checked> Email the customer the tracking number</label>
  <p class="logged">Saved as a shipment on the order and in its history. Fulfilment becomes Shipped when every item is shipped, Partial otherwise.</p>
  <button class="btn primary" type="submit">Add shipment</button>${back(o)}
</form>`.s;
  const form = $<HTMLFormElement>('form', root);
  form.addEventListener('submit', (ev) => {
    ev.preventDefault();
    const inputs = Array.from(form.querySelectorAll<HTMLInputElement>('[data-item]'));
    const items = inputs.map((i) => ({ id: i.dataset.item!, quantity: Math.max(0, Math.min(parseInt(i.value || '0', 10) || 0, Number(i.dataset.max))) }));
    if (!items.some((i) => i.quantity > 0)) { showErr(form, 'Ship at least one item.'); return; }
    const tracking = $<HTMLInputElement>('#tn', form).value.trim();
    if (!tracking) { showErr(form, 'Enter the tracking number.'); return; }
    const all = inputs.every((i) => parseInt(i.value || '0', 10) >= Number(i.dataset.max));
    void guarded(form, null, async () => {
      await addShipment(o.id, { carrier: $<HTMLSelectElement>('#cr', form).value, trackingNumber: tracking, items, notifyCustomer: $<HTMLInputElement>('#nt', form).checked, shipsEverything: all });
      done(o);
    });
  });
}

// ---- refund ----
const REFUND_REASONS = ['Item returned', 'Damaged in transit', 'Customer changed mind', 'Other'];
export async function refundView(root: HTMLElement): Promise<void> {
  const r = await load(root);
  if (!r) return;
  const { o, s } = r;
  const t = paidTotals(o);
  const pay = cardText(o.payments[0]);
  if (t.left <= 0) {
    root.innerHTML = html`<div class="card wide">${head(o, 'Refund')}<h2 style="font-size:18px">Refund</h2><p class="fine" style="margin:0">Nothing is left to refund on this order.</p>${back(o)}</div>`.s;
    return;
  }
  root.innerHTML = html`<form class="card wide" novalidate>
  ${head(o, 'Refund')}
  <h2 style="font-size:18px">Refund</h2>
  <dl class="sum"><dt>Paid</dt><dd>${money(t.paid, o.currency)} · ${pay}</dd><dt>Refunded so far</dt><dd>${money(t.refunded, o.currency)}</dd><dt>Left to refund</dt><dd><b>${money(t.left, o.currency)}</b></dd></dl>
  <div class="field"><label for="ra">Amount to refund (${o.currency})</label><input id="ra" inputmode="decimal" value="${plain(t.left)}"></div>
  <div class="field"><label for="rr">Reason</label><select id="rr">${REFUND_REASONS.map((x) => html`<option>${x}</option>`)}</select></div>
  ${reconfirmBlock(s)}
  <p class="logged" data-logged></p>
  <button class="btn primary" type="submit">Refund</button>${back(o)}
</form>`.s;
  const form = $<HTMLFormElement>('form', root);
  const amt = $<HTMLInputElement>('#ra', form);
  const rc = mountReconfirm(form);
  const value = () => { const n = num(amt.value.replace(/[^0-9.]/g, '')); return Math.round(n * 100) / 100; };
  const sync = () => {
    const v = value();
    $('button[type=submit]', form).textContent = `Refund ${money(v, o.currency)}`;
    $('[data-logged]', form).textContent = `Refunds ${money(v, o.currency)} to ${pay}. Saved to the history with your name, the amount and the reason.`;
  };
  amt.addEventListener('input', sync);
  sync();
  form.addEventListener('submit', (ev) => {
    ev.preventDefault();
    const v = value();
    if (!(v > 0)) { showErr(form, 'Enter an amount above zero.'); return; }
    if (v > t.left + 0.0001) { showErr(form, `You can refund at most ${money(t.left, o.currency)}.`); return; }
    void guarded(form, rc, async () => { await refundOrder(o.id, v, $<HTMLSelectElement>('#rr', form).value); done(o); });
  });
}

// ---- cancel ----
const CANCEL_REASONS = ['Customer asked to cancel', 'Out of stock', 'Suspected fraud', 'Other'];
export async function cancelView(root: HTMLElement): Promise<void> {
  const r = await load(root);
  if (!r) return;
  const { o, s } = r;
  if (!canCancel(o.status)) {
    root.innerHTML = html`<div class="card wide">${head(o, 'Cancel order')}<h2 style="font-size:18px">This order can't be cancelled</h2><p class="fine" style="margin:0">Cancelling is only offered before an order ships. A shipped order is refunded instead.</p>${back(o)}</div>`.s;
    return;
  }
  const t = paidTotals(o);
  const units = o.items.reduce((a, i) => a + i.quantity, 0);
  const pay = o.payments[0];
  root.innerHTML = html`<form class="card wide" novalidate>
  ${head(o, 'Cancel order')}
  <h2 style="font-size:18px">Cancel this order?</h2>
  <dl class="sum"><dt>What happens</dt><dd>The order becomes Cancelled and its ${units} ${units === 1 ? 'item goes' : 'items go'} back in stock.</dd><dt>Payment</dt><dd>${t.paid > 0 ? `${money(t.paid, o.currency)} paid by ${cardText(pay)}` : 'No payment taken'}</dd></dl>
  ${t.left > 0 ? html`<label class="fine check"><input type="checkbox" id="rf" checked> Also refund the full ${money(t.left, o.currency)}</label>` : ''}
  <div class="field"><label for="cnr">Reason</label><select id="cnr">${CANCEL_REASONS.map((x) => html`<option>${x}</option>`)}</select></div>
  <div data-rc>${reconfirmBlock(s)}</div>
  <p class="logged" data-logged></p>
  <button class="btn danger solid" type="submit"></button>${back(o, 'Keep the order')}
</form>`.s;
  const form = $<HTMLFormElement>('form', root);
  const rcWrap = $('[data-rc]', form);
  const rc = mountReconfirm(rcWrap);
  const box = form.querySelector<HTMLInputElement>('#rf');
  const sync = () => {
    const refund = !!box?.checked;
    rcWrap.hidden = !refund;
    $('button[type=submit]', form).textContent = refund ? `Cancel order and refund ${money(t.left, o.currency)}` : 'Cancel order';
    $('[data-logged]', form).textContent = refund ? 'Saved to the history with your name, the reason and the refund.' : 'Saved to the history with your name and the reason.';
  };
  box?.addEventListener('change', sync);
  sync();
  form.addEventListener('submit', (ev) => {
    ev.preventDefault();
    const refund = !!box?.checked;
    void guarded(form, refund ? rc : null, async () => {
      await cancelOrder(o.id, $<HTMLSelectElement>('#cnr', form).value, refund ? t.left : 0);
      done(o);
    });
  });
}
