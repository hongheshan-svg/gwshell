// Shortcuts that act on the session itself and are not sent to the other side.

import { isCombo, MODIFIERS } from './combos';

export type Action =
  'fullscreen' | 'toolbar' | 'view_only' | 'pen' | 'mini' | 'next_display' | 'zoom_in' | 'zoom_out';
/** Physical key codes, modifiers first; empty for none. */
export type Shortcuts = Record<Action, string[]>;

// Rarely used for anything else on either side.
const chord = (code: string) => ['ControlLeft', 'AltLeft', 'ShiftLeft', code];
export const DEFAULT_SHORTCUTS: Shortcuts = {
  fullscreen: chord('KeyF'),
  toolbar: chord('KeyT'),
  view_only: chord('KeyV'),
  pen: chord('KeyP'),
  mini: chord('KeyM'),
  next_display: chord('KeyD'),
  zoom_in: chord('Equal'),
  zoom_out: chord('Minus'),
};

export const ACTIONS: Action[] = [
  'fullscreen',
  'toolbar',
  'view_only',
  'pen',
  'mini',
  'next_display',
  'zoom_in',
  'zoom_out',
];

const STORAGE_KEY = 'gwshell-remote-shortcuts';

/** A shortcut needs a modifier, or typing would trigger it. */
export const isShortcut = (codes: string[]) =>
  codes.length > 1 && MODIFIERS.includes(codes[0]) && !MODIFIERS.includes(codes[codes.length - 1]);

export function parseShortcuts(json: string | null): Shortcuts {
  const shortcuts = { ...DEFAULT_SHORTCUTS };
  try {
    const saved: unknown = JSON.parse(json ?? '{}');
    if (!saved || typeof saved !== 'object') return shortcuts;
    const given: Partial<Record<Action, unknown>> = saved;
    for (const action of ACTIONS) {
      const codes = given[action];
      if (Array.isArray(codes) && codes.length === 0) shortcuts[action] = [];
      else if (isCombo(codes) && isShortcut(codes)) shortcuts[action] = codes;
    }
  } catch {
    // Damaged: keep the defaults.
  }
  return shortcuts;
}

export const loadShortcuts = () => parseShortcuts(localStorage.getItem(STORAGE_KEY));
export const saveShortcuts = (shortcuts: Shortcuts) =>
  localStorage.setItem(STORAGE_KEY, JSON.stringify(shortcuts));

export interface KeyPress {
  code: string;
  ctrlKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
  metaKey: boolean;
}

/** The key with the modifiers held, in the order shortcuts are written. */
export function pressedCodes(e: KeyPress): string[] {
  const held = [e.ctrlKey, e.altKey, e.shiftKey, e.metaKey];
  return [...MODIFIERS.filter((_, i) => held[i]), e.code];
}

export function actionFor(e: KeyPress, shortcuts: Shortcuts): Action | null {
  const pressed = pressedCodes(e).join();
  return ACTIONS.find((action) => shortcuts[action].join() === pressed) ?? null;
}
