// Reading local game controllers, in the layout Windows' XInput uses.

export interface PadState {
  buttons: number;
  lt: number;
  rt: number;
  lx: number;
  ly: number;
  rx: number;
  ry: number;
}

export const NEUTRAL: PadState = { buttons: 0, lt: 0, rt: 0, lx: 0, ly: 0, rx: 0, ry: 0 };

/** XInput bit for each button of the browser's "standard" layout. */
const BITS = [
  0x1000, 0x2000, 0x4000, 0x8000, 0x100, 0x200, 0, 0, 0x20, 0x10, 0x40, 0x80, 0x1, 0x2, 0x4, 0x8,
  0x400,
];

const stick = (value: number | undefined) =>
  Math.round(Math.min(1, Math.max(-1, value ?? 0)) * 32767);

export function padState(pad: Pick<Gamepad, 'buttons' | 'axes'>): PadState {
  const trigger = (index: number) => Math.round((pad.buttons[index]?.value ?? 0) * 255);
  return {
    buttons: BITS.reduce((all, bit, i) => (pad.buttons[i]?.pressed ? all | bit : all), 0),
    lt: trigger(6),
    rt: trigger(7),
    lx: stick(pad.axes[0]),
    // Browsers count down as positive. `|| 0` turns -0 into 0.
    ly: -stick(pad.axes[1]) || 0,
    rx: stick(pad.axes[2]),
    ry: -stick(pad.axes[3]) || 0,
  };
}

export type PadMessage =
  { t: 'gamepad'; index: number; state: PadState } | { t: 'gamepad_gone'; index: number };

/** Compares each poll with the last one and tells what to send. */
export class PadTracker {
  private readonly last = new Map<number, string>();

  /** `active` is false while another window has the focus. */
  poll(pads: readonly (Gamepad | null)[], active: boolean): PadMessage[] {
    const messages: PadMessage[] = [];
    for (let index = 0; index < 4; index++) {
      const pad = pads[index];
      // Other layouts would press the wrong buttons.
      if (!pad?.connected || pad.mapping !== 'standard') {
        if (this.last.delete(index)) messages.push({ t: 'gamepad_gone', index });
        continue;
      }
      const state = active ? padState(pad) : NEUTRAL;
      const key = JSON.stringify(state);
      if (this.last.get(index) === key) continue;
      // An idle controller stays unplugged until it is first used.
      if (!this.last.has(index) && key === JSON.stringify(NEUTRAL)) continue;
      this.last.set(index, key);
      messages.push({ t: 'gamepad', index, state });
    }
    return messages;
  }
}
