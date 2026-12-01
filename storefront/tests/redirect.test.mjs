import { test, before } from 'node:test';
import { strict as assert } from 'node:assert';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const here = path.dirname(fileURLToPath(import.meta.url));
const compiled = path.join(here, '.compiled');
let redirect;

before(() => {
  execFileSync(
    process.execPath,
    [
      path.join(here, '..', 'node_modules', 'typescript', 'bin', 'tsc'),
      '--module', 'esnext',
      '--target', 'es2022',
      '--moduleResolution', 'node',
      path.join(here, '..', 'src', 'lib', 'redirect.ts'),
      '--outDir', compiled,
    ],
    { cwd: path.join(here, '..') }
  );
});

const ORIGIN = 'https://shop.example.com';

test('same-origin paths are kept', async () => {
  redirect = await import(path.join(compiled, 'redirect.js'));
  assert.equal(redirect.safeRedirect('/account/orders', ORIGIN), '/account/orders');
  assert.equal(redirect.safeRedirect('/a?x=1#frag', ORIGIN), '/a?x=1#frag');
});

test('off-site redirects fall back to /account', async () => {
  redirect = await import(path.join(compiled, 'redirect.js'));
  assert.equal(redirect.safeRedirect('/\\evil.com', ORIGIN), '/account');
  assert.equal(redirect.safeRedirect('/\tevil.com', ORIGIN), '/account');
  assert.equal(redirect.safeRedirect('//evil.com', ORIGIN), '/account');
  assert.equal(redirect.safeRedirect('%2F%2Fevil.com', ORIGIN), '%2F%2Fevil.com'); // stays on-origin: browser decodes within the path
  assert.equal(redirect.safeRedirect('https://evil.com', ORIGIN), '/account');
  assert.equal(redirect.safeRedirect('https://shop.example.com.evil.com', ORIGIN), '/account');
  assert.equal(redirect.safeRedirect(null, ORIGIN), '/account');
});
