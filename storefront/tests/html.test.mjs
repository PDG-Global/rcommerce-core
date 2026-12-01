import { test, before } from 'node:test';
import { strict as assert } from 'node:assert';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

// Compile src/lib/html.ts fresh into the gitignored .compiled dir so the
// test always runs the source, never a stale checked-in copy.
const here = path.dirname(fileURLToPath(import.meta.url));
const compiled = path.join(here, '.compiled');
let html;

before(() => {
  execFileSync(
    process.execPath,
    [
      path.join(here, '..', 'node_modules', 'typescript', 'bin', 'tsc'),
      '--module', 'esnext',
      '--target', 'es2022',
      '--moduleResolution', 'node',
      path.join(here, '..', 'src', 'lib', 'html.ts'),
      '--outDir', compiled,
    ],
    { cwd: path.join(here, '..') }
  );
});

test('JSON-LD escapes sequences that terminate a script block', async () => {
  html = await import(path.join(compiled, 'html.js'));
  const out = html.serializeJsonLd({
    headline: 'Nice & Co',
    review: "Great</script><script>alert(1)</script> > ok",
  });
  assert.ok(!out.includes('</script>'), 'raw closing script tag must not appear');
  assert.ok(!out.includes('<') && !out.includes('>') && !out.includes('&'));
  assert.ok(out.includes('\\u003c/script\\u003e\\u003cscript\\u003e'));
  assert.equal(JSON.parse(out).review, "Great</script><script>alert(1)</script> > ok");
});

test('JSON-LD output parses back to identical values', async () => {
  html = await import(path.join(compiled, 'html.js'));
  const value = { title: 'A&B <b>bold</b>', desc: 'line\u2028sep\u2029para' };
  const parsed = JSON.parse(html.serializeJsonLd(value));
  assert.deepEqual(parsed, value);
});

test('JSON-LD handles primitives, null, undefined', async () => {
  html = await import(path.join(compiled, 'html.js'));
  assert.equal(html.serializeJsonLd(null), 'null');
  assert.equal(html.serializeJsonLd(undefined), 'null');
  assert.equal(html.serializeJsonLd('a<b'), '"a\\u003cb"');
  assert.equal(html.serializeJsonLd(42), '42');
});
