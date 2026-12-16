import { codeBoxes, mountCode, type CodeInput } from './codeinput';
import { html, type Raw } from './dom';
import type { Reconfirm, Session } from './types';

/** The "Confirm it's you" block: a 6-digit code, or the password if there is no authenticator. */
export function reconfirmBlock(session: Session): Raw {
  if (session.twoFactor) {
    return html`<div class="confirm" data-reconfirm="code"><b style="font-size:14px">Confirm it's you</b>
      ${codeBoxes('rc')}
      <p class="fine" style="margin:0">Enter the code from your authenticator. No authenticator on your account? You'll be asked for your password instead.</p></div>`;
  }
  return html`<div class="confirm" data-reconfirm="password"><b style="font-size:14px">Confirm it's you</b>
    <div class="field"><label for="rc-pw">Your password</label><input id="rc-pw" type="password" autocomplete="current-password"></div>
    <p class="fine" style="margin:0">You have no authenticator on your account, so we ask for your password. Add an authenticator in account settings to use a 6-digit code instead.</p></div>`;
}

export interface ReconfirmField {
  read(): Reconfirm;
  clear(): void;
}

export function mountReconfirm(root: HTMLElement): ReconfirmField | null {
  const block = root.querySelector<HTMLElement>('[data-reconfirm]');
  if (!block) return null;
  if (block.dataset.reconfirm === 'password') {
    const pw = block.querySelector<HTMLInputElement>('input')!;
    return { read: () => ({ kind: 'password', value: pw.value }), clear: () => { pw.value = ''; } };
  }
  const code: CodeInput = mountCode(block.querySelector<HTMLElement>('[data-code]')!);
  return { read: () => ({ kind: 'code', value: code.value() }), clear: () => code.clear() };
}
