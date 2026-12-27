// Smoke test for the pre-session paint gate. Plain node, no framework:
// `npm run build` first, then `node tests/gate.smoke.mjs` from admin/.
// Asserts on the built output that no admin chrome is present before the
// session check has answered: app pages carry the gate and the sign-in pages
// do not, and the root page shows no visible text of its own.

import { readFileSync, existsSync } from 'node:fs';
import { join } from 'node:path';

const dist = new URL('../dist', import.meta.url).pathname;
let failed = 0;
const check = (name, cond) => {
  if (cond) console.log(`PASS ${name}`);
  else { failed++; console.log(`FAIL ${name}`); }
};

if (!existsSync(join(dist, 'orders/index.html'))) {
  console.log('FAIL dist/ is missing — run `npm run build` first');
  process.exit(1);
}

const read = (p) => readFileSync(join(dist, p), 'utf8');

// 1) App pages carry the gate; the sign-in pages do not (they must paint at once).
for (const p of [
  'orders/index.html', 'customers/index.html', 'order/index.html', 'customer/index.html',
  'order-ship/index.html', 'order-status/index.html', 'order-refund/index.html',
  'order-cancel/index.html', 'account/security/index.html',
]) {
  check(`gated: ${p}`, read(p).includes('data-gate="1"'));
}
for (const p of ['login/index.html', 'login/code/index.html']) {
  const htmlTag = read(p).match(/<html[^>]*>/)?.[0] ?? '';
  check(`not gated: ${p}`, !htmlTag.includes('data-gate'));
}

// 2) The gate CSS is in a stylesheet the pages load. The check asserts the
// HIDING rule itself (the visibility:hidden body rule), not just the
// selector prefix — the .boot rule starts with the same text, so a weaker
// check passes even with the gate deleted.
const css = read('orders/index.html').match(/href="\/_astro\/[^"]+\.css"/g) ?? [];
check('orders links a stylesheet', css.length > 0);
const styles = css.map((href) => read(href.slice('href="/'.length, -1))).join('\n');
const hiding = /html\[data-gate\]:not\(\[data-ready\]\)\s+body\s*>\s*\*:not\(noscript\):not\(script\):not\(\.boot\)\s*\{[^}]*visibility:\s*hidden/;
check('hiding rule in CSS', hiding.test(styles));
check('boot rule in CSS', /html\[data-gate\]:not\(\[data-ready\]\)\s+\.boot\s*\{[^}]*display:\s*block/.test(styles));

// 3) The noscript override hides the boot line too (JS off must not leave
// "Loading…" on screen). It must carry the same specificity as the boot
// rule or the boot rule wins the cascade.
const noscriptStyle = (read('orders/index.html').match(/<noscript><style[^>]*>([^<]*)<\/style>/) ?? [])[1] ?? '';
check('noscript hides the boot line', /html\[data-gate\]:not\(\[data-ready\]\)[^{]*\{[^}]*display:\s*none/.test(noscriptStyle));

// 4) The reveal hook is in the module graph (initShell sets data-ready once
// signed in). Entry scripts import it from a chunk, so follow the imports.
const js = read('orders/index.html').match(/src="\/_astro\/[^"]+\.js"/g) ?? [];
check('orders links a script', js.length > 0);
const seen = new Set();
const hooks = (src) => {
  const file = src.replace(/^src="\//, '').replace(/"$/, '');
  if (seen.has(file)) return false;
  seen.add(file);
  const code = read(file);
  if (code.includes('dataset.ready')) return true;
  for (const m of code.matchAll(/from"\.\/([^"]+\.js)"/g)) {
    if (hooks(`src="/_astro/${m[1]}"`)) return true;
  }
  return false;
};
check('reveal hook in JS', js.some(hooks));

// 5) The root page shows no visible text: the fallback link is inside <noscript>.
const root = read('index.html');
const body = root.slice(root.indexOf('<body'), root.indexOf('</body>'));
check('root body has no visible text', !(/>(?![\s<])[^<]+</.test(body.replace(/<noscript>[\s\S]*?<\/noscript>/g, ''))));
check('root keeps a no-JS fallback link', /<noscript><a href="\/orders\/">/.test(root));
check('root redirects', root.includes('url=/orders/'));

// 6) Source order in shell.ts: the reveal must come after the session check
// and after the enrol-required redirect's early return. The static checks
// above cannot see ordering — moving the assignment above the check would
// bring the flash back and still pass them.
const shell = read('../src/lib/shell.ts');
const atCheck = shell.indexOf('await requireSession()');
const atRedirect = shell.indexOf("location.replace('/account/security/?required=1')");
const atReturn = shell.indexOf('return;', atRedirect);
const atReveal = shell.indexOf("dataset.ready = '1'");
check('reveal after the session check', atCheck >= 0 && atReveal > atCheck);
check('reveal after the enrol redirect', atRedirect >= 0 && atReveal > atReturn);

console.log(failed ? `\n${failed} FAILED` : '\nALL PASS');
process.exit(failed ? 1 : 0);
