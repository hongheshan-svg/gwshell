// Turning fingers into pointer actions on a phone. A pure state machine: touch
// points and time go in, actions come out, so it needs no DOM and can be tested.

export interface TouchPoint {
  id: number;
  x: number;
  y: number;
  /** Radius of the contact in pixels, if the device says. A palm is large. */
  r?: number;
}

/** `touchpad`: a finger moves the pointer relatively. `direct`: it points. */
export type TouchMode = 'touchpad' | 'direct';

export type TouchAction =
  /** Touchpad: the pointer moves by this much, in screen pixels. */
  | { t: 'move'; dx: number; dy: number }
  /** Direct: the pointer goes to this position of the stage. */
  | { t: 'point'; x: number; y: number }
  | { t: 'button'; button: 'left' | 'right'; down: boolean }
  /** Two fingers moved together, in screen pixels. */
  | { t: 'scroll'; dx: number; dy: number }
  /** The picture grows by this factor around a stage position. */
  | { t: 'zoom'; factor: number; x: number; y: number }
  /** The picture follows the fingers. */
  | { t: 'pan'; dx: number; dy: number };

/** A touch that ends sooner than this, without moving, is a tap. */
export const TAP_MS = 250;
/** How far a finger may wander and still be still. */
export const SLOP = 10;
/** The second tap of a double tap comes this soon after the first, and near it. */
export const DOUBLE_MS = 350;
export const DOUBLE_DISTANCE = 60;
/** Direct mode: holding still this long is a right click. */
export const LONG_MS = 500;
/** Contacts larger than this are a palm. */
export const PALM_RADIUS = 70;

interface Finger {
  x: number;
  y: number;
}

interface One {
  id: number;
  x0: number;
  y0: number;
  t0: number;
  /** Where the last move was reported from. */
  ax: number;
  ay: number;
  moved: boolean;
  /** Began soon after a tap: moving drags. */
  second: boolean;
  /** Left button is held. */
  dragging: boolean;
  long: boolean;
}

interface Two {
  ids: [number, number];
  t0: number;
  /** One finger had already moved the pointer: no tap anymore. */
  moved: boolean;
  start: { cx: number; cy: number; d: number };
  last: { cx: number; cy: number; d: number };
  kind: 'pinch' | 'scroll' | null;
  /** Fingers that moved since the figures were last taken. */
  fresh: Set<number>;
}

type Phase =
  | { name: 'idle' }
  | { name: 'one'; one: One }
  | { name: 'two'; two: Two }
  // Something went wrong or ended early: nothing counts until all are up.
  | { name: 'ignore' };

const click = (button: 'left' | 'right'): TouchAction[] => [
  { t: 'button', button, down: true },
  { t: 'button', button, down: false },
];

const spread = (a: Finger, b: Finger) => ({
  cx: (a.x + b.x) / 2,
  cy: (a.y + b.y) / 2,
  d: Math.hypot(a.x - b.x, a.y - b.y),
});

export class TouchRecogniser {
  private phase: Phase = { name: 'idle' };
  /** Fingers on the screen, palms excluded. */
  private readonly fingers = new Map<number, Finger>();
  private readonly palms = new Set<number>();
  private lastTap: { t: number; x: number; y: number } | null = null;

  constructor(public mode: TouchMode = 'touchpad') {}

  /** Something is going on that the caller must keep feeding. */
  get active(): boolean {
    return this.phase.name !== 'idle';
  }

  down(p: TouchPoint, now: number): TouchAction[] {
    if ((p.r ?? 0) > PALM_RADIUS) {
      this.palms.add(p.id);
      return [];
    }
    this.fingers.set(p.id, { x: p.x, y: p.y });
    const { phase } = this;
    if (phase.name === 'idle') {
      const tap = this.lastTap;
      const second =
        tap !== null &&
        now - tap.t <= DOUBLE_MS &&
        Math.hypot(p.x - tap.x, p.y - tap.y) <= DOUBLE_DISTANCE;
      this.phase = {
        name: 'one',
        one: {
          id: p.id,
          x0: p.x,
          y0: p.y,
          t0: now,
          ax: p.x,
          ay: p.y,
          moved: false,
          second,
          dragging: false,
          long: false,
        },
      };
      return [];
    }
    this.lastTap = null;
    if (phase.name === 'one') {
      const { one } = phase;
      // A second finger while dragging would be a mess: let go.
      const out: TouchAction[] = one.dragging ? [{ t: 'button', button: 'left', down: false }] : [];
      const first = this.fingers.get(one.id);
      if (one.dragging || one.long || !first) {
        this.phase = { name: 'ignore' };
        return out;
      }
      const start = spread(first, p);
      this.phase = {
        name: 'two',
        two: {
          ids: [one.id, p.id],
          t0: now,
          moved: one.moved,
          start,
          last: start,
          kind: null,
          fresh: new Set(),
        },
      };
      return out;
    }
    // A third finger, or a second after trouble: nothing is meant by it.
    this.phase = { name: 'ignore' };
    return [];
  }

  move(p: TouchPoint, now: number): TouchAction[] {
    if (this.palms.has(p.id)) return [];
    const finger = this.fingers.get(p.id);
    if (!finger) return [];
    finger.x = p.x;
    finger.y = p.y;
    const { phase } = this;
    if (phase.name === 'one' && phase.one.id === p.id) return this.moveOne(phase.one, p, now);
    if (phase.name === 'two') return this.moveTwo(phase.two, p.id);
    return [];
  }

  private moveOne(one: One, p: TouchPoint, now: number): TouchAction[] {
    const direct = this.mode === 'direct';
    if (one.long) return [];
    if (!one.moved) {
      if (Math.hypot(p.x - one.x0, p.y - one.y0) <= SLOP) return [];
      // Held still for long: it was a long press, which has fired or will.
      if (direct && now - one.t0 >= LONG_MS) return [];
      one.moved = true;
      const out: TouchAction[] = [];
      if (direct) out.push({ t: 'point', x: one.x0, y: one.y0 });
      if (direct || one.second) {
        one.dragging = true;
        out.push({ t: 'button', button: 'left', down: true });
      }
      return [...out, ...this.follow(one, p)];
    }
    return this.follow(one, p);
  }

  private follow(one: One, p: TouchPoint): TouchAction[] {
    if (this.mode === 'direct') return [{ t: 'point', x: p.x, y: p.y }];
    const out: TouchAction[] = [{ t: 'move', dx: p.x - one.ax, dy: p.y - one.ay }];
    one.ax = p.x;
    one.ay = p.y;
    return out;
  }

  /**
   * The fingers report one after the other. Judging after only one of them
   * moved would take a swipe for a pinch, so wait for both, or for the same
   * one to report twice, which means the other one stayed.
   */
  private moveTwo(two: Two, id: number): TouchAction[] {
    const out = two.fresh.has(id) ? this.judge(two) : [];
    two.fresh.add(id);
    if (two.fresh.size < 2) return out;
    return [...out, ...this.judge(two)];
  }

  private judge(two: Two): TouchAction[] {
    two.fresh.clear();
    const [a, b] = [this.fingers.get(two.ids[0]), this.fingers.get(two.ids[1])];
    if (!a || !b) return [];
    const now = spread(a, b);
    if (two.kind === null) {
      const shift = Math.hypot(now.cx - two.start.cx, now.cy - two.start.cy);
      const change = Math.abs(now.d - two.start.d);
      if (change > SLOP && change >= shift) two.kind = 'pinch';
      else if (shift > SLOP) two.kind = 'scroll';
      else return [];
    }
    const { last } = two;
    two.last = now;
    const [dx, dy] = [now.cx - last.cx, now.cy - last.cy];
    if (two.kind === 'scroll') return dx || dy ? [{ t: 'scroll', dx, dy }] : [];
    const out: TouchAction[] = [];
    if (dx || dy) out.push({ t: 'pan', dx, dy });
    if (last.d > 0 && now.d > 0 && now.d !== last.d) {
      out.push({ t: 'zoom', factor: now.d / last.d, x: now.cx, y: now.cy });
    }
    return out;
  }

  up(id: number, now: number): TouchAction[] {
    if (this.palms.delete(id)) return [];
    const finger = this.fingers.get(id);
    if (!finger) return [];
    this.fingers.delete(id);
    const { phase } = this;
    let out: TouchAction[] = [];
    if (phase.name === 'one' && phase.one.id === id) {
      out = this.endOne(phase.one, finger, now);
      this.phase = { name: 'idle' };
    } else if (phase.name === 'two') {
      const [a, b] = phase.two.ids;
      const other = this.fingers.get(id === a ? b : a);
      if (phase.two.kind === null && !phase.two.moved && now - phase.two.t0 <= TAP_MS) {
        // Both were down for a moment: a right click, where they were.
        const { start } = phase.two;
        out = click('right');
        if (this.mode === 'direct') out.unshift({ t: 'point', x: start.cx, y: start.cy });
      }
      this.phase = other ? { name: 'ignore' } : { name: 'idle' };
    }
    if (this.fingers.size === 0) this.phase = { name: 'idle' };
    return out;
  }

  private endOne(one: One, finger: Finger, now: number): TouchAction[] {
    if (one.dragging) {
      this.lastTap = null;
      return [{ t: 'button', button: 'left', down: false }];
    }
    if (one.moved || one.long || now - one.t0 > TAP_MS) {
      this.lastTap = null;
      return [];
    }
    this.lastTap = { t: now, x: finger.x, y: finger.y };
    const at: TouchAction[] =
      this.mode === 'direct' ? [{ t: 'point', x: finger.x, y: finger.y }] : [];
    return [...at, ...click('left')];
  }

  /** Time passes; call now and then while a finger is down. */
  tick(now: number): TouchAction[] {
    const { phase } = this;
    if (this.mode !== 'direct' || phase.name !== 'one') return [];
    const { one } = phase;
    if (one.moved || one.long || now - one.t0 < LONG_MS) return [];
    one.long = true;
    this.lastTap = null;
    return [{ t: 'point', x: one.x0, y: one.y0 }, ...click('right')];
  }

  /** The system took the fingers away: nothing may stay held. */
  cancel(): TouchAction[] {
    const { phase } = this;
    const held = phase.name === 'one' && phase.one.dragging;
    this.phase = { name: 'idle' };
    this.fingers.clear();
    this.palms.clear();
    this.lastTap = null;
    return held ? [{ t: 'button', button: 'left', down: false }] : [];
  }

  setMode(mode: TouchMode): TouchAction[] {
    const out = this.cancel();
    this.mode = mode;
    return out;
  }
}
