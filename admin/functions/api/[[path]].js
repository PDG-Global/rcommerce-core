// Same-origin API proxy for the admin app. `/api/*` on the admin host is
// forwarded to the store's API so the session cookie stays on the admin host
// and every app call is same-origin (see the README, "Deploying").
//
// `API_ORIGIN` is the store API's origin: https, scheme and host only, no
// path, no trailing slash (for example https://api.example.com). Set it in
// the Pages project settings for each deployment.

// End-to-end responses keep their own headers except these.
const DROP_FROM_RESPONSE = new Set([
  // Hop-by-hop.
  'connection', 'keep-alive', 'transfer-encoding', 'trailer', 'te', 'upgrade',
  'proxy-authenticate', 'proxy-authorization',
  // fetch() hands back a decompressed body, so the upstream's size and
  // encoding no longer describe what is forwarded; validators would not
  // either, and nothing on the admin host may be cached or revalidated.
  'content-encoding', 'content-length', 'etag', 'last-modified', 'age',
  // The app is same-origin; CORS headers only ever applied cross-origin.
  'access-control-allow-origin', 'access-control-allow-credentials',
  'access-control-allow-headers', 'access-control-allow-methods',
  'access-control-expose-headers', 'access-control-max-age',
]);

const DROP_FROM_REQUEST = new Set([
  'connection', 'keep-alive', 'transfer-encoding', 'trailer', 'te', 'upgrade',
]);

export async function onRequest({ request, env }) {
  const url = new URL(request.url);
  if (!url.pathname.startsWith('/api/')) return new Response('Not found', { status: 404 });

  const apiOrigin = String(env.API_ORIGIN ?? '');
  let target;
  try {
    const base = new URL(apiOrigin);
    // https only: an http upstream would put the admin password, TOTP codes
    // and the session cookie in clear on the way to the store.
    if (base.protocol !== 'https:') throw new Error('unsupported scheme');
    target = new URL(url.pathname + url.search, base.origin);
  } catch {
    return new Response('API_ORIGIN is not a valid origin', { status: 502 });
  }

  const headers = new Headers(request.headers);
  for (const name of DROP_FROM_REQUEST) headers.delete(name);
  // This proxy is the API's TCP peer, so carry the real client in
  // X-Forwarded-For for the API's trusted-proxy client-ip lookup. The
  // platform's own CF-Connecting-IP cannot be set on a subrequest; a
  // client-supplied X-Forwarded-For is dropped rather than trusted.
  const clientIp = request.headers.get('CF-Connecting-IP');
  if (clientIp) headers.set('X-Forwarded-For', clientIp);
  else headers.delete('X-Forwarded-For');

  let upstream;
  try {
    upstream = await fetch(target, {
      method: request.method,
      headers,
      body: request.method === 'GET' || request.method === 'HEAD' ? undefined : request.body,
      // Never follow: a followed redirect would resend the admin Cookie to
      // wherever an upstream Location points. Refused below instead.
      redirect: 'manual',
    });
  } catch {
    return new Response('The store API could not be reached', { status: 502 });
  }
  if (upstream.status >= 300 && upstream.status < 400) {
    return new Response('The store API redirected the request', { status: 502 });
  }

  const out = new Headers();
  for (const [name, value] of upstream.headers) {
    const lower = name.toLowerCase();
    if (lower === 'set-cookie' || DROP_FROM_RESPONSE.has(lower)) continue;
    out.append(name, value);
  }
  // Cookies are forwarded one by one: the session cookie is __Host- scoped,
  // so it must stay an exact host-only Set-Cookie for the admin host.
  for (const cookie of upstream.headers.getSetCookie()) out.append('Set-Cookie', cookie);
  out.set('Cache-Control', 'no-store');
  out.set('X-Robots-Tag', 'noindex, nofollow, noarchive');
  return new Response(upstream.body, { status: upstream.status, headers: out });
}
