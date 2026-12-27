// Smoke test for the same-origin API proxy (functions/api/[[path]].js).
// Plain node, no framework: `node tests/proxy.smoke.mjs` from admin/.
// Mocks fetch and asserts the proxy's header, cookie and fail-closed behaviour.

import { onRequest } from '../functions/api/[[path]].js';

const calls = [];
let nextUpstream = null;
globalThis.fetch = async (target, init) => {
  calls.push({ target: String(target), init });
  return nextUpstream();
};

const jsonUpstream = () => {
  const h = new Headers({
    'Content-Type': 'application/json',
    'Content-Encoding': 'gzip',
    'Content-Length': '42',
    ETag: '"x"',
    Age: '99',
    'Cache-Control': 'private',
    'Access-Control-Allow-Origin': 'https://shop.example',
    'X-Api-Thing': 'keep',
  });
  h.append('Set-Cookie', '__Host-rc_admin=tok; Secure; HttpOnly; Path=/; SameSite=Strict');
  h.append('Set-Cookie', 'other=1; Path=/');
  return new Response(JSON.stringify({ ok: true }), { status: 200, headers: h });
};

let failed = 0;
const check = (name, cond) => {
  if (cond) console.log(`PASS ${name}`);
  else { failed++; console.log(`FAIL ${name}`); }
};

// 1) GET passthrough + header handling
nextUpstream = jsonUpstream;
let r = await onRequest({
  request: new Request('https://admin.example/api/v1/admin/session?x=1', {
    headers: {
      Cookie: '__Host-rc_admin=tok',
      'X-Forwarded-For': '6.6.6.6',
      'CF-Connecting-IP': '203.0.113.9',
      Origin: 'https://admin.example',
      'Sec-Fetch-Site': 'same-origin',
    },
  }),
  env: { API_ORIGIN: 'https://api.example' },
});
check('GET status 200', r.status === 200);
check('GET body passthrough', (await r.text()) === '{"ok":true}');
check('target URL keeps path+query', calls[0].target === 'https://api.example/api/v1/admin/session?x=1');
check('XFF replaced with client IP', calls[0].init.headers.get('X-Forwarded-For') === '203.0.113.9');
check('Origin forwarded', calls[0].init.headers.get('Origin') === 'https://admin.example');
check('Sec-Fetch-Site forwarded', calls[0].init.headers.get('Sec-Fetch-Site') === 'same-origin');
check('Cookie forwarded', calls[0].init.headers.get('Cookie') === '__Host-rc_admin=tok');
check('redirect manual in effect', calls[0].init.redirect === 'manual');
check('content-encoding stripped', r.headers.get('content-encoding') === null);
check('content-length stripped', r.headers.get('content-length') === null);
check('etag stripped', r.headers.get('etag') === null);
check('age stripped', r.headers.get('age') === null);
check('ACAO stripped', r.headers.get('access-control-allow-origin') === null);
check('ordinary header kept', r.headers.get('x-api-thing') === 'keep');
check('Cache-Control forced no-store', r.headers.get('cache-control') === 'no-store');
check('X-Robots-Tag set', r.headers.get('x-robots-tag') === 'noindex, nofollow, noarchive');
const cookies = r.headers.getSetCookie();
check('both Set-Cookie forwarded', cookies.length === 2);
check('session cookie exact', cookies[0] === '__Host-rc_admin=tok; Secure; HttpOnly; Path=/; SameSite=Strict');
check('second cookie exact', cookies[1] === 'other=1; Path=/');

// 2) POST body + CSRF header passthrough, body content-exact
nextUpstream = jsonUpstream;
r = await onRequest({
  request: new Request('https://admin.example/api/v1/admin/session', {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'X-Requested-With': 'rcommerce-admin',
      'CF-Connecting-IP': '198.51.100.7',
    },
    body: '{"email":"a@b.c","password":"x"}',
  }),
  env: { API_ORIGIN: 'https://api.example' },
});
check('POST status 200', r.status === 200);
check('POST method forwarded', calls[1].init.method === 'POST');
check('POST body forwarded', calls[1].init.body !== undefined);
check('POST body content-exact', (await new Response(calls[1].init.body).text()) === '{"email":"a@b.c","password":"x"}');
check('X-Requested-With forwarded', calls[1].init.headers.get('X-Requested-With') === 'rcommerce-admin');
check('POST XFF set', calls[1].init.headers.get('X-Forwarded-For') === '198.51.100.7');

// 3) HEAD has no body to forward
nextUpstream = jsonUpstream;
r = await onRequest({
  request: new Request('https://admin.example/api/v1/orders', { method: 'HEAD' }),
  env: { API_ORIGIN: 'https://api.example' },
});
check('HEAD status 200', r.status === 200);
check('HEAD no body forwarded', calls[2].init.body === undefined);

// 4) client XFF is dropped when CF-Connecting-IP is absent
nextUpstream = jsonUpstream;
r = await onRequest({
  request: new Request('https://admin.example/api/v1/x', {
    headers: { 'X-Forwarded-For': '6.6.6.6' },
  }),
  env: { API_ORIGIN: 'https://api.example' },
});
check('client XFF dropped without CF-Connecting-IP', calls[3].init.headers.get('X-Forwarded-For') === null);

// 5) API_ORIGIN missing/invalid/http/ftp -> fail closed 502, no upstream call
const before = calls.length;
r = await onRequest({ request: new Request('https://admin.example/api/v1/x'), env: {} });
check('missing API_ORIGIN -> 502', r.status === 502);
r = await onRequest({ request: new Request('https://admin.example/api/v1/x'), env: { API_ORIGIN: 'http://api.example' } });
check('http: API_ORIGIN -> 502', r.status === 502);
r = await onRequest({ request: new Request('https://admin.example/api/v1/x'), env: { API_ORIGIN: 'ftp://api.example' } });
check('ftp: API_ORIGIN -> 502', r.status === 502);
r = await onRequest({ request: new Request('https://admin.example/api/v1/x'), env: { API_ORIGIN: 'not-a-url' } });
check('garbage API_ORIGIN -> 502', r.status === 502);
check('no upstream call on bad API_ORIGIN', calls.length === before);

// 6) non-/api/ paths are not proxied
r = await onRequest({ request: new Request('https://admin.example/robots.txt'), env: { API_ORIGIN: 'https://api.example' } });
check('non-api path -> 404', r.status === 404);
r = await onRequest({ request: new Request('https://admin.example/api'), env: { API_ORIGIN: 'https://api.example' } });
check('bare /api -> 404', r.status === 404);

// 7) upstream 3xx is refused, never forwarded — the whole band, so narrowing
// the guard (only 302, or >= 302, or < 308) cannot pass
for (const code of Array.from({ length: 100 }, (_, i) => 300 + i)) {
  nextUpstream = () =>
    new Response(null, { status: code, headers: { Location: 'https://evil.example/steal' } });
  r = await onRequest({ request: new Request('https://admin.example/api/v1/x'), env: { API_ORIGIN: 'https://api.example' } });
  check(`${code} -> 502`, r.status === 502);
  check(`${code}: no Location on the 502`, r.headers.get('location') === null);
}

// 8) upstream statuses pass through unchanged (the app routes on 401/403)
for (const code of [401, 403]) {
  nextUpstream = () =>
    new Response(JSON.stringify({ error: { code: code === 401 ? 'code_required' : 'two_factor_required' } }), {
      status: code,
      headers: { 'Content-Type': 'application/json' },
    });
  r = await onRequest({ request: new Request('https://admin.example/api/v1/x'), env: { API_ORIGIN: 'https://api.example' } });
  check(`${code} status passthrough`, r.status === code);
  check(
    `${code} body passthrough`,
    (await r.text()) ===
      `{"error":{"code":"${code === 401 ? 'code_required' : 'two_factor_required'}"}}`,
  );
}

// 9) upstream fetch failure -> 502
globalThis.fetch = async () => { throw new Error('net'); };
r = await onRequest({ request: new Request('https://admin.example/api/v1/x'), env: { API_ORIGIN: 'https://api.example' } });
check('upstream failure -> 502', r.status === 502);

console.log(failed ? `\n${failed} FAILED` : '\nALL PASS');
process.exit(failed ? 1 : 0);
