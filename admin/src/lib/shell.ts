// Page chrome behaviour: who is signed in, the no-2FA banner, the idle sign-out warning.
import { getSession, keepAlive, signOut, STUB } from './api';
import { html } from './dom';
import type { Session } from './types';

let cached: Promise<Session | null> | undefined;

/** Resolves to the session, or sends the browser to sign in and never resolves. */
export async function requireSession(): Promise<Session> {
  cached ??= getSession().catch(() => null);
  const s = await cached;
  if (!s) {
    location.replace('/login/');
    return new Promise<Session>(() => {});
  }
  return s;
}

export function goToLogin(reason?: string) {
  location.replace(reason ? `/login/?reason=${reason}` : '/login/');
}

function plural(n: number, w: string) {
  return `${n} ${w}${n === 1 ? '' : 's'}`;
}

function setupIdle(s: Session) {
  const wrap = document.getElementById('idle-wrap');
  const msg = document.getElementById('idle-msg');
  const stay = document.getElementById('idle-stay');
  if (!wrap || !msg || !stay) return;
  const limit = s.idleMs ?? (s.twoFactor ? 30 : 15) * 60_000;
  const limitMin = Math.round(limit / 60_000);
  // Two minutes' warning, but never more than half the limit (short server limits).
  const warnAt = Math.max(limit - 2 * 60_000, limit / 2);
  let last = Date.now();
  let warning = false;
  const demo = STUB && new URLSearchParams(location.search).has('idlewarn');

  // Activity on the page also tells the server, at most once a minute, so a
  // long form never outlives the session it will be submitted with.
  let pinged = Date.now();
  const bump = () => {
    if (warning) return;
    last = Date.now();
    if (!STUB && last - pinged > 60_000) {
      pinged = last;
      keepAlive().catch(() => { /* the next request or tick finds out */ });
    }
  };
  ['pointerdown', 'keydown', 'scroll'].forEach((ev) => window.addEventListener(ev, bump, { passive: true }));

  stay.addEventListener('click', async () => {
    try { await keepAlive(); } catch { /* the next tick will sign out if the session is gone */ }
    warning = false;
    last = pinged = Date.now();
    wrap.hidden = true;
  });

  const tick = async () => {
    const idle = demo ? warnAt : Date.now() - last;
    if (idle >= limit) {
      try { await signOut(); } catch { /* ignore */ }
      goToLogin(`idle-${limitMin}`);
      return;
    }
    if (idle >= warnAt) {
      warning = true;
      const left = Math.max(1, Math.ceil((limit - idle) / 60_000));
      msg.innerHTML = html`<b>You'll be signed out in ${plural(left, 'minute')}</b> because nothing has happened for a while.`.s;
      wrap.hidden = false;
    }
  };
  setInterval(tick, 5_000);
  void tick();
}

export async function initShell(): Promise<void> {
  const s = await requireSession();
  // The store requires an authenticator and this account has none: set-up is the only page.
  const setupOnly = s.enrolRequired === true;
  if (setupOnly && !location.pathname.startsWith('/account/security')) {
    location.replace('/account/security/?required=1');
    return;
  }
  if (setupOnly) {
    // Nothing else is open until set-up is done, so don't offer links to it.
    document.querySelectorAll<HTMLElement>('.side a, .mnav, .who a').forEach((el) => (el.hidden = true));
  }
  // Signed in and staying on this page: reveal the shell now (admin.css keeps
  // every page hidden until this attribute is set, so a visit that is about to
  // be sent to sign-in never paints admin chrome).
  document.documentElement.dataset.ready = '1';
  document.querySelectorAll('[data-who]').forEach((el) => (el.textContent = s.email));
  document.querySelectorAll('[data-store]').forEach((el) => (el.textContent = s.store));

  const nag = document.querySelector<HTMLElement>('[data-nag]');
  if (nag && !s.twoFactor) {
    nag.innerHTML = html`<div class="nag">Your account has no two-step sign-in, so sessions end after 15 minutes idle and 4 hours at most. <a href="/account/security/">Add an authenticator</a> to protect customer data and get the longer limits.</div>`.s;
  }

  document.querySelectorAll<HTMLButtonElement>('[data-signout]').forEach((b) =>
    b.addEventListener('click', async () => {
      b.disabled = true;
      try { await signOut(); } catch { /* still leave */ }
      goToLogin();
    }),
  );
  // A set-up-only session can't use keepalive; the server ends it on its own limits.
  if (!setupOnly) setupIdle(s);
}
