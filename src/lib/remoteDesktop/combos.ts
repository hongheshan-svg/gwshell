// Key combinations the user put together, as physical key codes.

export const MODIFIERS = ['ControlLeft', 'AltLeft', 'ShiftLeft', 'MetaLeft'];

const NAMES: Record<string, [other: string, mac: string]> = {
  ControlLeft: ['Ctrl', '⌃'],
  AltLeft: ['Alt', '⌥'],
  ShiftLeft: ['Shift', '⇧'],
  MetaLeft: ['Win', '⌘'],
  Escape: ['Esc', 'Esc'],
  Equal: ['=', '='],
  Minus: ['-', '-'],
};

export function comboLabel(codes: string[], mac: boolean): string {
  const name = (code: string) =>
    NAMES[code]?.[mac ? 1 : 0] ?? code.replace(/^(Key|Digit|Arrow)(?=.)/, '');
  return codes.map(name).join(mac ? ' ' : '+');
}

const STORAGE_KEY = 'gwshell-remote-combos';

export const isCombo = (value: unknown): value is string[] =>
  Array.isArray(value) &&
  value.length > 0 &&
  value.length <= MODIFIERS.length + 1 &&
  value.every((code) => typeof code === 'string' && /^[A-Za-z0-9]{1,24}$/.test(code));

/** Read back from storage, ignoring whatever does not fit. */
export function parseCombos(json: string | null): string[][] {
  try {
    const saved: unknown = JSON.parse(json ?? '[]');
    return Array.isArray(saved) ? saved.filter(isCombo) : [];
  } catch {
    return [];
  }
}

export const loadCombos = () => parseCombos(localStorage.getItem(STORAGE_KEY));
export const saveCombos = (combos: string[][]) =>
  localStorage.setItem(STORAGE_KEY, JSON.stringify(combos));
