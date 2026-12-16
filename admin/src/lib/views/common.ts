import { html, type Raw } from '../dom';
import { customerName, money, num } from '../format';
import type { Address, OrderDetail } from '../types';

export function orderHref(page: string, id: string): string {
  return `/${page}/?id=${encodeURIComponent(id)}`;
}

export function showError(root: HTMLElement, e: unknown, back?: Raw): void {
  const m = e instanceof Error ? e.message : 'Something went wrong.';
  root.innerHTML = html`<div class="card wide"><div class="err" role="alert">${m}</div>${back ?? html`<a class="btn" href="/orders/">Back to orders</a>`}</div>`.s;
}

export function cardText(p: OrderDetail['payments'][number] | undefined): string {
  if (!p) return '';
  return p.card_brand ? `${p.card_brand} ···· ${p.card_last_four ?? ''}` : p.gateway;
}

export function paidTotals(o: OrderDetail) {
  const live = o.payments.filter((p) => p.status !== 'failed' && p.status !== 'pending');
  const paid = live.reduce((a, p) => a + num(p.amount), 0);
  const refunded = o.payments.reduce((a, p) => a + p.refunds.reduce((b, r) => b + num(r.amount), 0), 0);
  return { paid, refunded, left: Math.max(0, paid - refunded) };
}

export function addressLines(a: Address | null): string[] {
  if (!a) return [];
  const cityLine = [a.city, [a.state, a.zip].filter(Boolean).join(' ')].filter(Boolean).join(', ');
  return [customerName(a), a.address1, a.address2, cityLine, a.country].filter((x): x is string => !!x);
}

export function addressHtml(a: Address | null): Raw {
  const lines = addressLines(a);
  return html`${lines.map((l, i) => html`${i ? html`<br>` : ''}${l}`)}`;
}

export { money };
