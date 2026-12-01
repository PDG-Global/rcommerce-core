import { test } from 'node:test';
import { strict as assert } from 'node:assert';
import { serializeJsonLd } from './html.mjs';

test('JSON-LD escapes sequences that terminate a script block', () => {
  const out = serializeJsonLd({
    headline: 'Nice & Co',
    review: "Great</script><script>alert(1)</script> > ok",
  });
  assert.ok(!out.includes('</script>'), 'raw closing script tag must not appear');
  assert.ok(!out.includes('<') && !out.includes('>') && !out.includes('&'));
  assert.ok(out.includes('\\u003c/script\\u003e\\u003cscript\\u003e'));
  assert.equal(JSON.parse(out).review, "Great</script><script>alert(1)</script> > ok");
});

test('JSON-LD output parses back to identical values', () => {
  const value = { title: 'A&B <b>bold</b>', desc: 'line\u2028sep\u2029para' };
  const parsed = JSON.parse(serializeJsonLd(value));
  assert.deepEqual(parsed, value);
});

test('JSON-LD handles primitives, null, undefined', () => {
  assert.equal(serializeJsonLd(null), 'null');
  assert.equal(serializeJsonLd(undefined), 'null');
  assert.equal(serializeJsonLd('a<b'), '"a\\u003cb"');
  assert.equal(serializeJsonLd(42), '42');
});
