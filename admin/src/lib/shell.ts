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
  const limitMin = s.twoFactor ? 30 : 15;
  const limit = limitMin * 60_000;
  const warnAt = limit - 2 * 60_000;
  let last = Date.now();
  let warning = false;
  const demo = STUB && new URLSearchParams(location.search).has('idlewarn');

  const bump = () => {
    if (!warning) last = Date.now();
  };
  ['pointerdown', 'keydown', 'scroll'].forEach((ev) => window.addEventListener(ev, bump, { passive: true }));

  stay.addEventListener('click', async () => {
    try { await keepAlive(); } catch { /* the next tick will sign out if the session is gone */ }
    warning = false;
    last = Date.now();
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
  setupIdle(s);
  document.documentElement.dataset.ready = '1';
}
