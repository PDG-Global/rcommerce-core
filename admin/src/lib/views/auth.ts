import { renderSVG } from 'uqr';
import { enrolConfirm, enrolStart, signIn, signOut, verifyCode, ApiError } from '../api';
import { codeBoxes, mountCode } from '../codeinput';
import { html, $, param } from '../dom';
import { goToLogin, requireSession } from '../shell';

const STORE = import.meta.env.PUBLIC_STORE_NAME || 'Your store';
const brand = html`<div class="brand">r<b>Commerce</b> Admin</div><div class="sub">${STORE}</div>`;
const WRONG = 'Email, password or code is wrong. Start again.';

function fail(form: HTMLElement, msg: string) {
  let el = form.querySelector<HTMLElement>('[data-err]');
  if (!el) {
    el = document.createElement('div');
    el.className = 'err';
    el.setAttribute('role', 'alert');
    el.dataset.err = '1';
    form.querySelector('button[type=submit]')?.before(el);
  }
  el.textContent = msg;
}
const clearErr = (form: HTMLElement) => form.querySelector('[data-err]')?.remove();
const submitBtn = (form: HTMLElement) => $<HTMLButtonElement>('button[type=submit]', form);

function reasonText(): string {
  const r = param('reason');
  if (r === 'expired') return 'Your session has ended. Sign in again to continue.';
  if (r === 'code') return 'That sign-in has ended. Enter your email and password again.';
  const m = /^idle-(\d+)$/.exec(r);
  return m ? `You were signed out after ${m[1]} minutes without activity.` : '';
}

export function signInView(root: HTMLElement): void {
  const reason = reasonText();
  root.innerHTML = html`<form class="card" novalidate>
  ${brand}
  ${reason ? html`<div class="nag" style="margin:0" role="status">${reason}</div>` : ''}
  <div class="field"><label for="e1">Email</label><input id="e1" type="email" autocomplete="username" required></div>
  <div class="field"><label for="p1">Password</label><input id="p1" type="password" autocomplete="current-password" required></div>
  <button class="btn primary" type="submit">Continue</button>
  <p class="fine">Staff only. This is not the shop's customer sign-in.</p>
</form>`.s;
  const form = $<HTMLFormElement>('form', root);
  form.addEventListener('submit', async (ev) => {
    ev.preventDefault();
    clearErr(form);
    const email = $<HTMLInputElement>('#e1', form).value.trim();
    const pw = $<HTMLInputElement>('#p1', form).value;
    if (!email || !pw) { fail(form, WRONG); return; }
    submitBtn(form).disabled = true;
    try {
      const r = await signIn(email, pw);
      location.assign(r.needsCode ? '/login/code/' : r.enrolRequired ? '/account/security/?required=1' : r.offerEnrol ? '/account/security/?first=1' : '/orders/');
    } catch (e) {
      // Never say which part was wrong. A missing API and a store that has not
      // switched sign-in on are the two things worth naming.
      fail(form, e instanceof ApiError
        ? e.code === 'admin_sessions_disabled' ? 'This store has not turned on admin sign-in yet. Ask the store owner.'
        : e.status === 429 ? 'Too many attempts. Try again later.'
        : WRONG
        : WRONG);
      $<HTMLInputElement>('#p1', form).value = '';
      submitBtn(form).disabled = false;
    }
  });
}

export function codeView(root: HTMLElement): void {
  let recovery = false;
  const draw = () => {
    root.innerHTML = html`<form class="card" novalidate>
  ${brand}
  <h2 style="font-size:18px">${recovery ? 'Enter a recovery code' : 'Enter the 6-digit code'}</h2>
  <p class="fine" style="margin:0;font-size:14px">${recovery ? 'Type one of the recovery codes you saved. Each works once.' : 'Open your authenticator app and type the code shown for rCommerce Admin.'}</p>
  ${recovery ? html`<div class="field"><label for="rcode">Recovery code</label><input id="rcode" autocomplete="off" placeholder="XXXXX-XXXXX"></div>` : codeBoxes('c')}
  <button class="btn primary" type="submit">Sign in</button>
  <p class="fine">${recovery ? html`<a href="#" data-toggle>Use the 6-digit code instead</a>.` : html`Lost your phone? <a href="#" data-toggle>Use a recovery code</a>.`} Lost those too? Ask the store owner to reset your 2FA from the command line. There is no reset by email.</p>
</form>`.s;
    const form = $<HTMLFormElement>('form', root);
    const code = recovery ? null : mountCode($('[data-code]', form));
    (code ? code.focus() : $<HTMLInputElement>('#rcode', form).focus());
    $('[data-toggle]', form).addEventListener('click', (e) => { e.preventDefault(); recovery = !recovery; draw(); });
    form.addEventListener('submit', async (ev) => {
      ev.preventDefault();
      clearErr(form);
      const v = code ? code.value() : $<HTMLInputElement>('#rcode', form).value.trim();
      if (!v) { fail(form, WRONG); return; }
      submitBtn(form).disabled = true;
      try {
        await verifyCode(v);
        location.assign('/orders/');
      } catch (e) {
        // The pending sign-in has ended (expired, too many wrong codes, or a locked
        // account): start again from email and password.
        if (e instanceof ApiError && (e.code === 'admin_session_required' || e.code === 'no_code_pending')) { goToLogin('code'); return; }
        fail(form, e instanceof ApiError && e.status === 429 ? 'Too many attempts. Try again later.' : WRONG);
        code?.clear();
        submitBtn(form).disabled = false;
      }
    });
  };
  draw();
}

export async function enrolView(root: HTMLElement): Promise<void> {
  const s = await requireSession();
  const first = param('first') === '1';
  // When the store requires an authenticator, set-up is the only way on; offer sign-out instead.
  const leave = s.enrolRequired
    ? html`<a href="#" data-leave class="fine" style="text-align:center;color:var(--rust-deep)">Sign out</a>`
    : html`<a href="/orders/" class="fine" style="text-align:center;color:var(--rust-deep)">${first ? 'Not now' : 'Back to orders'}</a>`;
  const wireLeave = () => root.querySelector('[data-leave]')?.addEventListener('click', async (e) => {
    e.preventDefault();
    try { await signOut(); } catch { /* still leave */ }
    goToLogin();
  });
  if (s.twoFactor) {
    root.innerHTML = html`<div class="card" style="width:min(440px,100%)"><span class="eyebrow">Account settings</span><h2 style="font-size:18px">Two-step sign-in is on</h2><p class="fine" style="margin:0;font-size:14px">Your account asks for an authenticator code when you sign in, and sessions last up to 8 hours.</p>${leave}</div>`.s;
    return;
  }
  let start;
  try {
    start = await enrolStart();
  } catch (e) {
    root.innerHTML = html`<div class="card" style="width:min(440px,100%)"><span class="eyebrow">Account settings</span><h2 style="font-size:18px">Add an authenticator</h2><div class="err" role="alert">${e instanceof ApiError && e.code === 'two_factor_unavailable' ? 'This store has not turned on authenticators yet. Ask the store owner.' : e instanceof Error ? e.message : 'Could not start set-up.'}</div>${leave}</div>`.s;
    wireLeave();
    return;
  }
  // Drawn here from the otpauth URI; the secret never leaves the browser for an image service.
  const qr = renderSVG(start.otpauthUri, { border: 2, whiteColor: '#FCFAF6', blackColor: '#241A14' });
  root.innerHTML = html`<form class="card" style="width:min(440px,100%)" novalidate>
  <span class="eyebrow">Account settings · ${s.enrolRequired ? 'required' : 'recommended'} · step 1 of 2</span>
  <h2 style="font-size:18px">Add an authenticator</h2>
  ${s.enrolRequired ? html`<p class="fine" style="margin:0;font-size:14px">This store asks every admin to use two-step sign-in. Set it up to continue.</p>` : ''}
  <p class="fine" style="margin:0;font-size:14px">Scan this with Google Authenticator, 1Password or any authenticator app, then enter the code it shows.</p>
  <img class="qr" src="data:image/svg+xml;charset=utf-8,${encodeURIComponent(qr)}" alt="QR code for your authenticator app">
  <p class="fine" style="text-align:center">Can't scan? Key: <span class="mono">${start.secret.replace(/\s+/g, '').replace(/(.{4})(?=.)/g, '$1 ')}</span></p>
  <div class="field"><label for="ec">Code from the app</label><input id="ec" inputmode="numeric" autocomplete="one-time-code" placeholder="6 digits" maxlength="6"></div>
  <button class="btn primary" type="submit">Turn on two-step sign-in</button>
  ${leave}
</form>`.s;
  wireLeave();
  const form = $<HTMLFormElement>('form', root);
  form.addEventListener('submit', async (ev) => {
    ev.preventDefault();
    clearErr(form);
    submitBtn(form).disabled = true;
    try {
      const codes = await enrolConfirm($<HTMLInputElement>('#ec', form).value.trim());
      root.innerHTML = html`<div class="card" style="width:min(440px,100%)">
  <span class="eyebrow">Account settings · step 2 of 2</span>
  <h3 style="font-size:15px">Your recovery codes</h3>
  <div class="recovery">${codes.map((c) => html`<span>${c}</span>`)}</div>
  <p class="fine" style="margin:0">Shown once. Each code works one time if you lose your phone. Copy them to your password manager now.</p>
  <button class="btn" type="button" id="copy">Copy codes</button>
  <a class="btn primary" href="/orders/" style="text-align:center;text-decoration:none">I've saved them, continue</a>
</div>`.s;
      $('#copy', root).addEventListener('click', async (e) => {
        const b = e.currentTarget as HTMLButtonElement;
        try { await navigator.clipboard.writeText(codes.join('\n')); b.textContent = 'Copied'; } catch { b.textContent = 'Copy failed, select the codes by hand'; }
      });
    } catch (e) {
      fail(form, e instanceof ApiError && e.code === 'invalid_code' ? 'That code is not right. Check the time on your phone and try the next code.' : e instanceof Error ? e.message : 'That code is not right.');
      submitBtn(form).disabled = false;
    }
  });
}
