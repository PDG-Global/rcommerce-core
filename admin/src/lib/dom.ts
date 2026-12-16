/** Tiny escaping template tag. Every interpolated value is HTML-escaped unless
 *  it came from html`` or raw(), so customer-typed text can never run as code. */
export class Raw {
  constructor(public readonly s: string) {}
  toString(): string {
    return this.s;
  }
}

export const raw = (s: string): Raw => new Raw(s);

export function esc(v: unknown): string {
  if (v instanceof Raw) return v.s;
  if (Array.isArray(v)) return v.map(esc).join('');
  if (v === null || v === undefined || v === false) return '';
  return String(v).replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);
}

export function html(strings: TemplateStringsArray, ...vals: unknown[]): Raw {
  let out = strings[0] ?? '';
  vals.forEach((v, i) => {
    out += esc(v) + (strings[i + 1] ?? '');
  });
  return new Raw(out);
}

export function mount(el: Element | null, r: Raw): void {
  if (el) el.innerHTML = r.s;
}

export function $<T extends Element = HTMLElement>(sel: string, root: ParentNode = document): T {
  const el = root.querySelector<T>(sel);
  if (!el) throw new Error(`Missing element ${sel}`);
  return el;
}

export function param(name: string): string {
  return new URLSearchParams(location.search).get(name) ?? '';
}

export function debounce<A extends unknown[]>(fn: (...a: A) => void, ms: number) {
  let t: ReturnType<typeof setTimeout> | undefined;
  return (...a: A) => {
    clearTimeout(t);
    t = setTimeout(() => fn(...a), ms);
  };
}
