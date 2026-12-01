/**
 * Same-origin redirect for post-login flows. Rejects absolute URLs,
 * protocol-relative strings, backslashes, whitespace/control characters
 * and anything longer than 512 chars; browsers resolve those off-site
 * despite naive startsWith('/') checks.
 */
export function safeRedirect(value: string | null, origin: string): string {
  if (!value) return '/account';
  if (value.length > 512) return '/account';
  // eslint-disable-next-line no-control-regex
  if (/[\x00-\x20\\]/.test(value)) return '/account';
  try {
    const parsed = new URL(value, origin);
    return parsed.origin === origin && parsed.pathname.startsWith('/') ? value : '/account';
  } catch {
    return '/account';
  }
}
