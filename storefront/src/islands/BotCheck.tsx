import { forwardRef, useEffect, useImperativeHandle, useRef, useState } from 'react';
import { TURNSTILE_SITE_KEY, mountBotCheck, type BotCheck as Handle } from '../lib/turnstile';

// Bot check box for React forms (see lib/turnstile.ts). Renders nothing when
// the store has no site key. The form keeps its submit button disabled while
// `onToken` has given it no token, and calls `ref.reset()` after each submit.
export type BotCheckHandle = { reset: () => void };

const BotCheck = forwardRef<BotCheckHandle, { onToken: (token: string | null) => void }>(function BotCheck(
  { onToken },
  ref,
) {
  const box = useRef<HTMLDivElement>(null);
  const check = useRef<Handle | null>(null);
  const tokenCb = useRef(onToken);
  tokenCb.current = onToken;
  const [status, setStatus] = useState<{ text: string; bad: boolean }>({ text: '', bad: false });

  useEffect(() => {
    if (!TURNSTILE_SITE_KEY || !box.current) return;
    check.current = mountBotCheck(
      box.current,
      (t) => tokenCb.current(t),
      (text, bad) => setStatus({ text, bad }),
    );
    return () => check.current?.remove();
  }, []);

  useImperativeHandle(ref, () => ({ reset: () => check.current?.reset() }), []);

  if (!TURNSTILE_SITE_KEY) return null;
  return (
    <div>
      <div ref={box} />
      {status.text && (
        <p
          role="status"
          aria-live="polite"
          className={`mt-2 text-xs ${status.bad ? 'text-rcommerce-danger' : 'text-rcommerce-500'}`}
        >
          {status.text}
        </p>
      )}
    </div>
  );
});

export default BotCheck;
