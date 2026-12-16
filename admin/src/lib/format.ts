import { html, type Raw } from './dom';
import type { Money } from './types';

const TZ = import.meta.env.PUBLIC_STORE_TIMEZONE || 'UTC';
const TZ_LABEL = import.meta.env.PUBLIC_STORE_TZ_LABEL || '';

export function num(v: Money | null | undefined): number {
  const n = typeof v === 'number' ? v : parseFloat(String(v ?? '0'));
  return Number.isFinite(n) ? n : 0;
}

export function money(v: Money | null | undefined, currency = 'USD'): string {
  return new Intl.NumberFormat('en-US', { style: 'currency', currency }).format(num(v));
}

export function plain(v: Money | null | undefined): string {
  return num(v).toFixed(2);
}

function parts(iso: string): Record<string, string> {
  const f = new Intl.DateTimeFormat('en-GB', {
    timeZone: TZ,
    day: 'numeric',
    month: 'short',
    year: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    hourCycle: 'h23',
  });
  const out: Record<string, string> = {};
  for (const p of f.formatToParts(new Date(iso))) out[p.type] = p.value;
  return out;
}

/** 9 Dec, 14:12 */
export function dateTimeShort(iso: string): string {
  const p = parts(iso);
  return `${p.day} ${p.month}, ${p.hour}:${p.minute}`;
}
/** 9 Dec 14:12 */
export function dateTimeCompact(iso: string): string {
  const p = parts(iso);
  return `${p.day} ${p.month} ${p.hour}:${p.minute}`;
}
/** 9 Dec 2026 */
export function dateOnly(iso: string): string {
  const p = parts(iso);
  return `${p.day} ${p.month} ${p.year}`;
}
/** 9 Dec 2026, 14:12 SGT */
export function dateTimeFull(iso: string): string {
  const p = parts(iso);
  return `${p.day} ${p.month} ${p.year}, ${p.hour}:${p.minute}${TZ_LABEL ? ' ' + TZ_LABEL : ''}`;
}

export function maskEmail(e: string): string {
  const at = e.indexOf('@');
  if (at < 1) return e;
  return `${e[0]}***${e.slice(at)}`;
}

export function label(s: string): string {
  const t = s.replace(/_/g, ' ');
  return t.charAt(0).toUpperCase() + t.slice(1);
}

const STATUS_TONE: Record<string, string> = {
  pending: 'p-mute', confirmed: 'p-info', processing: 'p-info', on_hold: 'p-warn', shipped: 'p-info',
  delivered: 'p-ok', completed: 'p-ok', cancelled: 'p-bad', refunded: 'p-mute',
};
const PAYMENT_TONE: Record<string, string> = {
  paid: 'p-ok', authorized: 'p-warn', pending: 'p-mute', failed: 'p-bad', refunded: 'p-mute',
};
const FULFIL_TONE: Record<string, string> = {
  pending: 'p-mute', partial: 'p-warn', shipped: 'p-info', delivered: 'p-ok', cancelled: 'p-mute', returned: 'p-mute',
};

function pill(tones: Record<string, string>, v: string, text?: string): Raw {
  return html`<span class="pill ${tones[v] ?? 'p-mute'}">${text ?? label(v)}</span>`;
}
export const statusPill = (v: string, text?: string) => pill(STATUS_TONE, v, text);
export const paymentPill = (v: string, text?: string) => pill(PAYMENT_TONE, v, text);
export const fulfilPill = (v: string, text?: string) => pill(FULFIL_TONE, v, text);

export function customerName(a: { name?: string; first_name?: string; last_name?: string } | null): string {
  if (!a) return '';
  return a.name ?? [a.first_name, a.last_name].filter(Boolean).join(' ');
}
