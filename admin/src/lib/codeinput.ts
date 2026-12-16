import { html, type Raw } from './dom';

/** Markup for six one-digit boxes. Pair with mountCode(). */
export function codeBoxes(idPrefix: string): Raw {
  const boxes = [1, 2, 3, 4, 5, 6].map(
    (n) => html`<input id="${idPrefix}${n}" inputmode="numeric" autocomplete="${n === 1 ? 'one-time-code' : 'off'}" maxlength="1" aria-label="digit ${n}">`,
  );
  return html`<div class="code" role="group" aria-label="6-digit code" data-code>${boxes}</div>`;
}

export interface CodeInput {
  value(): string;
  clear(): void;
  focus(): void;
}

/** One input per digit; typing moves on, backspace moves back, paste fills all six. */
export function mountCode(root: HTMLElement): CodeInput {
  const boxes = Array.from(root.querySelectorAll<HTMLInputElement>('input'));
  const fill = (from: number, digits: string) => {
    digits.split('').forEach((d, i) => {
      const b = boxes[from + i];
      if (b) b.value = d;
    });
    boxes[Math.min(from + digits.length, boxes.length - 1)]?.focus();
  };
  boxes.forEach((b, i) => {
    b.addEventListener('input', () => {
      const d = b.value.replace(/\D/g, '');
      b.value = '';
      if (d) fill(i, d);
    });
    b.addEventListener('keydown', (e) => {
      if (e.key === 'Backspace' && !b.value && i > 0) {
        boxes[i - 1]!.value = '';
        boxes[i - 1]!.focus();
      }
      if (e.key === 'ArrowLeft' && i > 0) boxes[i - 1]!.focus();
      if (e.key === 'ArrowRight' && i < boxes.length - 1) boxes[i + 1]!.focus();
    });
    b.addEventListener('paste', (e) => {
      const t = e.clipboardData?.getData('text').replace(/\D/g, '') ?? '';
      if (t) {
        e.preventDefault();
        fill(0, t.slice(0, boxes.length));
      }
    });
  });
  return {
    value: () => boxes.map((b) => b.value).join(''),
    clear: () => { boxes.forEach((b) => (b.value = '')); boxes[0]?.focus(); },
    focus: () => boxes[0]?.focus(),
  };
}
