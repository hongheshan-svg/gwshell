// Keys of the phone's toolbar and its soft keyboard, as remote messages.

import type { RemoteMessage } from './input';

export type Modifier = 'ctrl' | 'alt' | 'shift' | 'meta';
export const MODIFIERS: Modifier[] = ['ctrl', 'alt', 'shift', 'meta'];

const CODES: Record<Modifier, string> = {
  ctrl: 'ControlLeft',
  alt: 'AltLeft',
  shift: 'ShiftLeft',
  meta: 'MetaLeft',
};

/** `once`: until the next key or click. `lock`: until it is tapped again. */
export type Sticky = Record<Modifier, 'off' | 'once' | 'lock'>;

export const NO_STICKY: Sticky = { ctrl: 'off', alt: 'off', shift: 'off', meta: 'off' };

const key = (code: string, down: boolean): RemoteMessage => ({ t: 'key', code, down });

/** Tapping a modifier: off, then for one key, then locked, then off again. */
export function cycleSticky(
  sticky: Sticky,
  mod: Modifier,
): { sticky: Sticky; messages: RemoteMessage[] } {
  const next: Record<Sticky[Modifier], Sticky[Modifier]> = {
    off: 'once',
    once: 'lock',
    lock: 'off',
  };
  const state = next[sticky[mod]];
  const messages =
    state === 'once' ? [key(CODES[mod], true)] : state === 'off' ? [key(CODES[mod], false)] : [];
  return { sticky: { ...sticky, [mod]: state }, messages };
}

/** After a key or a click, the modifiers meant for one of them let go. */
export function consumeSticky(sticky: Sticky): { sticky: Sticky; messages: RemoteMessage[] } {
  const messages: RemoteMessage[] = [];
  const next = { ...sticky };
  for (const mod of MODIFIERS) {
    if (sticky[mod] !== 'once') continue;
    next[mod] = 'off';
    messages.push(key(CODES[mod], false));
  }
  return { sticky: next, messages };
}

export const anySticky = (sticky: Sticky) => MODIFIERS.some((mod) => sticky[mod] !== 'off');

/** A combination: all down in order, then up in reverse. */
export function combo(codes: string[]): RemoteMessage[] {
  return [
    ...codes.map((code) => key(code, true)),
    ...[...codes].reverse().map((c) => key(c, false)),
  ];
}

/** The physical key for a typed character, if a shortcut can be made with it. */
export function codeForChar(ch: string): string | null {
  if (/^[a-z]$/i.test(ch)) return `Key${ch.toUpperCase()}`;
  if (/^[0-9]$/.test(ch)) return `Digit${ch}`;
  return ch === ' ' ? 'Space' : null;
}

/**
 * Typed text. While Ctrl, Alt or Win is held, a letter is a shortcut and has
 * to come as a key; anything else is text, which keeps any layout working.
 */
export function textMessages(text: string, sticky: Sticky): RemoteMessage[] {
  if (text === '') return [];
  const shortcut = sticky.ctrl !== 'off' || sticky.alt !== 'off' || sticky.meta !== 'off';
  const code = shortcut ? codeForChar(text) : null;
  return code ? [key(code, true), key(code, false)] : [{ t: 'text', text }];
}

/** What a change of the hidden text field means. */
export type InputIntent = { kind: 'text'; text: string } | { kind: 'key'; code: string } | null;

/**
 * Input events of the soft keyboard. What an input method is composing is not
 * sent until it is done, or its draft would be typed over there.
 */
export function inputIntent(event: {
  inputType: string;
  data: string | null;
  isComposing: boolean;
}): InputIntent {
  if (event.isComposing) return null;
  switch (event.inputType) {
    case 'insertText':
    case 'insertReplacementText':
      return event.data ? { kind: 'text', text: event.data } : null;
    case 'deleteContentBackward':
      return { kind: 'key', code: 'Backspace' };
    case 'deleteContentForward':
      return { kind: 'key', code: 'Delete' };
    case 'insertLineBreak':
    case 'insertParagraph':
      return { kind: 'key', code: 'Enter' };
    default:
      return null;
  }
}

/** The input method committed its text. */
export function compositionIntent(data: string | null): InputIntent {
  return data ? { kind: 'text', text: data } : null;
}

const NAMED: Record<string, string> = {
  Enter: 'Enter',
  Backspace: 'Backspace',
  Tab: 'Tab',
  Escape: 'Escape',
  Delete: 'Delete',
  Home: 'Home',
  End: 'End',
  PageUp: 'PageUp',
  PageDown: 'PageDown',
  ArrowUp: 'ArrowUp',
  ArrowDown: 'ArrowDown',
  ArrowLeft: 'ArrowLeft',
  ArrowRight: 'ArrowRight',
};

/** Keys of a hardware keyboard, or of a soft one that sends real key events. */
export function namedKey(key: string): string | null {
  return NAMED[key] ?? null;
}

export const ARROWS = ['ArrowLeft', 'ArrowUp', 'ArrowDown', 'ArrowRight'];
export const FUNCTION_KEYS = Array.from({ length: 12 }, (_, i) => `F${i + 1}`);

/** Shortcuts people reach for most, with the system's own main modifier. */
export function commonCombos(remoteMac: boolean): string[][] {
  const main = remoteMac ? 'MetaLeft' : 'ControlLeft';
  const combos = [
    [main, 'KeyC'],
    [main, 'KeyV'],
    [main, 'KeyX'],
    [main, 'KeyA'],
    [main, 'KeyZ'],
    [main, 'KeyS'],
    remoteMac ? ['MetaLeft', 'Tab'] : ['AltLeft', 'Tab'],
  ];
  if (!remoteMac) combos.push(['MetaLeft', 'KeyD'], ['ControlLeft', 'AltLeft', 'Delete']);
  return combos;
}
