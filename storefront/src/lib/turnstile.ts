// Bot check (Cloudflare Turnstile) for the sign-up and contact forms.
//
// Off unless the store sets PUBLIC_TURNSTILE_SITE_KEY at build time. With no
// key, nothing loads and the forms work as before. With a key, the API must
// have its matching [turnstile] section on, because it refuses those forms
// without a token.
//
// The widget is invisible unless Cloudflare wants a click
// (appearance: interaction-only); then a checkbox appears in the box. The
// status line tells the customer why the button is waiting.

export const TURNSTILE_SITE_KEY: string = import.meta.env.PUBLIC_TURNSTILE_SITE_KEY ?? '';

// Name of the JSON body field the API reads the token from.
export const TURNSTILE_FIELD = 'turnstile_token';

export const BOT_CHECK_TEXT = {
  running: 'Running a quick security check…',
  tick: 'Please tick the box to confirm you are a person.',
  expired: 'The security check expired. Checking again…',
  failed: "The security check couldn't confirm this browser. It's trying again; if this stays, try another browser.",
  unsupported: "This browser can't run the security check. Please try another browser.",
  noLoad: "The security check couldn't load. Check your connection, then refresh the page.",
};

type TurnstileApi = {
  render: (el: HTMLElement, opts: Record<string, unknown>) => string;
  reset: (id?: string) => void;
  remove: (id?: string) => void;
};

declare global {
  interface Window {
    turnstile?: TurnstileApi;
  }
}

const SCRIPT_SRC = 'https://challenges.cloudflare.com/turnstile/v0/api.js?render=explicit';
let loading: Promise<TurnstileApi> | null = null;

// One script tag per page, however many forms ask for it.
function loadTurnstile(): Promise<TurnstileApi> {
  if (window.turnstile) return Promise.resolve(window.turnstile);
  if (loading) return loading;
  loading = new Promise((resolve, reject) => {
    const s = document.createElement('script');
    s.src = SCRIPT_SRC;
    s.async = true;
    s.onload = () => (window.turnstile ? resolve(window.turnstile) : reject(new Error('turnstile missing')));
    s.onerror = () => {
      loading = null;
      reject(new Error('turnstile failed to load'));
    };
    document.head.appendChild(s);
  });
  return loading;
}

export type BotCheck = {
  // Ask Cloudflare for a fresh token (a token is single-use: call this after
  // every submit, whether the API accepted it or not).
  reset: () => void;
  remove: () => void;
};

// Render the check into `box`. onToken gets the token, or null while there is
// none; onStatus gets the line to show under it ('' hides it, `bad` marks an
// error).
export function mountBotCheck(
  box: HTMLElement,
  onToken: (token: string | null) => void,
  onStatus: (text: string, bad: boolean) => void,
): BotCheck {
  let id: string | undefined;
  let gone = false;
  onToken(null);
  onStatus(BOT_CHECK_TEXT.running, false);
  loadTurnstile()
    .then((ts) => {
      if (gone) return;
      id = ts.render(box, {
        sitekey: TURNSTILE_SITE_KEY,
        appearance: 'interaction-only',
        size: 'flexible',
        callback: (token: string) => {
          onStatus('', false);
          onToken(token);
        },
        // Turnstile fetches a new token by itself after expiry, and retries
        // errors by itself; these only keep the button and the line honest.
        'expired-callback': () => {
          onStatus(BOT_CHECK_TEXT.expired, false);
          onToken(null);
        },
        'error-callback': () => {
          onStatus(BOT_CHECK_TEXT.failed, true);
          onToken(null);
        },
        'unsupported-callback': () => {
          onStatus(BOT_CHECK_TEXT.unsupported, true);
          onToken(null);
        },
        'before-interactive-callback': () => onStatus(BOT_CHECK_TEXT.tick, false),
      });
    })
    .catch(() => onStatus(BOT_CHECK_TEXT.noLoad, true));
  return {
    reset: () => {
      onToken(null);
      onStatus(BOT_CHECK_TEXT.running, false);
      if (window.turnstile && id !== undefined) window.turnstile.reset(id);
    },
    remove: () => {
      gone = true;
      if (window.turnstile && id !== undefined) window.turnstile.remove(id);
    },
  };
}
