// What the user picked for one remote computer, kept between sessions.

import type { ScreenSize } from './input';

export interface VideoPrefs {
  display: number | null;
  fps: number;
  /** null follows the picture size. */
  bitrateKbps: number | null;
  /** Long-edge cap; 0 keeps the native resolution. */
  maxEdge: number;
  /** One picture pixel per screen pixel instead of fitting the window. */
  actualSize: boolean;
  lockAtEnd: boolean;
  /** Never connect directly, for networks where the relay is the better way. */
  relayOnly: boolean;
  /** Rather fail than send the picture through a relay. */
  directOnly: boolean;
  /** Factor for the locked pointer. */
  mouseSpeed: number;
  /** The toolbar slides away until the pointer reaches the top edge. */
  hideToolbar: boolean;
  /** Network figures stay in view while the toolbar is hidden. */
  showNetwork: boolean;
  /** Never HEVC, for decoders that struggle with it. */
  h264Only: boolean;
  /** Full colour for pictures that hold still, where the host can make it. */
  trueColour: boolean;
  /** Send Command as Command and Control as Control, whatever the system. */
  keepModifiers: boolean;
  /** The pointer cannot leave the window. */
  confinePointer: boolean;
  /** Of the mini window; 1 is solid. */
  miniOpacity: number;
  /** Of the host's sound here, up to 1. */
  volume: number;
  /** Resolution for the host's display: '' as it is, 'fit', or e.g. '1920x1080'. */
  hostSize: string;
}

export const DEFAULT_PREFS: VideoPrefs = {
  display: null,
  fps: 60,
  bitrateKbps: null,
  maxEdge: 0,
  actualSize: false,
  lockAtEnd: false,
  relayOnly: false,
  directOnly: false,
  mouseSpeed: 1,
  hideToolbar: false,
  showNetwork: false,
  h264Only: false,
  trueColour: true,
  keepModifiers: false,
  confinePointer: false,
  miniOpacity: 1,
  volume: 1,
  hostSize: '',
};

export const MIN_OPACITY = 0.2;

export const prefsKey = (sessionId: string) => `gwshell-remote-prefs-${sessionId}`;

export const FPS_CHOICES = [30, 60, 90, 120, 144];
export const MAX_BITRATE_MBPS = 150;

/** Long edges with the bitrate that suits them, best first. */
export const SIZES: { maxEdge: number; bitrateKbps: number }[] = [
  { maxEdge: 0, bitrateKbps: 40_000 },
  { maxEdge: 3840, bitrateKbps: 40_000 },
  { maxEdge: 2560, bitrateKbps: 25_000 },
  { maxEdge: 1920, bitrateKbps: 15_000 },
  { maxEdge: 1280, bitrateKbps: 4_000 },
  { maxEdge: 854, bitrateKbps: 1_500 },
];

export function bitrateFor(prefs: Pick<VideoPrefs, 'bitrateKbps' | 'maxEdge'>): number {
  const size = SIZES.find((s) => s.maxEdge === prefs.maxEdge) ?? SIZES[0];
  return prefs.bitrateKbps ?? size.bitrateKbps;
}

/** Settings read back from storage, ignoring whatever does not fit. */
export function parsePrefs(json: string | null): VideoPrefs {
  let saved: Partial<Record<keyof VideoPrefs, unknown>> = {};
  try {
    const value: unknown = JSON.parse(json ?? '{}');
    if (value && typeof value === 'object') saved = value;
  } catch {
    // Damaged: start afresh.
  }
  const { fps, bitrateKbps, maxEdge, actualSize, lockAtEnd, mouseSpeed, miniOpacity, volume } =
    saved;
  const mbps = typeof bitrateKbps === 'number' ? bitrateKbps / 1000 : NaN;
  return {
    // Displays are numbered anew on every connection.
    display: null,
    fps: FPS_CHOICES.find((f) => f === fps) ?? DEFAULT_PREFS.fps,
    bitrateKbps: mbps >= 1 && mbps <= MAX_BITRATE_MBPS ? mbps * 1000 : null,
    maxEdge: SIZES.find((s) => s.maxEdge === maxEdge)?.maxEdge ?? DEFAULT_PREFS.maxEdge,
    actualSize: actualSize === true,
    lockAtEnd: lockAtEnd === true,
    relayOnly: saved.relayOnly === true,
    // One excludes the other.
    directOnly: saved.directOnly === true && saved.relayOnly !== true,
    mouseSpeed:
      typeof mouseSpeed === 'number' && mouseSpeed >= 0.25 && mouseSpeed <= 4
        ? mouseSpeed
        : DEFAULT_PREFS.mouseSpeed,
    hideToolbar: saved.hideToolbar === true,
    showNetwork: saved.showNetwork === true,
    h264Only: saved.h264Only === true,
    trueColour: saved.trueColour !== false,
    keepModifiers: saved.keepModifiers === true,
    confinePointer: saved.confinePointer === true,
    miniOpacity:
      typeof miniOpacity === 'number' && miniOpacity >= MIN_OPACITY && miniOpacity <= 1
        ? miniOpacity
        : DEFAULT_PREFS.miniOpacity,
    volume:
      typeof volume === 'number' && volume >= 0 && volume <= 1 ? volume : DEFAULT_PREFS.volume,
    hostSize:
      typeof saved.hostSize === 'string' && /^(fit|\d+x\d+)$/.test(saved.hostSize)
        ? saved.hostSize
        : DEFAULT_PREFS.hostSize,
  };
}

export const sizeName = ([width, height]: ScreenSize) => `${width}x${height}`;

/** The resolution that `hostSize` means for a display, seen on `screen`. */
export function chooseSize(
  hostSize: string,
  { original, sizes }: { original: ScreenSize; sizes: ScreenSize[] },
  screen: ScreenSize,
): ScreenSize {
  if (hostSize !== 'fit') return sizes.find((s) => sizeName(s) === hostSize) ?? original;
  // How much of the screen the picture would fill, then how close it comes to
  // one pixel for each pixel.
  const rate = ([width, height]: ScreenSize) => {
    const scale = Math.min(screen[0] / width, screen[1] / height);
    const filled = (width * height * scale * scale) / (screen[0] * screen[1]);
    return { filled, off: Math.abs(Math.log(scale)) };
  };
  let best = original;
  for (const size of sizes) {
    const [a, b] = [rate(size), rate(best)];
    const alike = Math.abs(a.filled - b.filled) < 0.02;
    if (alike ? a.off < b.off - 1e-6 : a.filled > b.filled) best = size;
  }
  return best;
}

/** A name or IP address, and maybe a port, as `nearby::parse_address` reads it. */
export function isDirectAddress(input: string): boolean {
  const address = input.trim();
  const port = /^(?:\[[0-9a-f:.]+\]|[^:[\]]+):(\d+)$/i.exec(address)?.[1];
  if (port !== undefined && !(Number(port) > 0 && Number(port) < 65535)) return false;
  return (
    /^[\p{L}\p{N}._-]+(:\d+)?$/u.test(address) ||
    /^\[[0-9a-f]*:[0-9a-f:.]+\](:\d+)?$/i.test(address) ||
    /^[0-9a-f]*:[0-9a-f]*:[0-9a-f:.]*$/i.test(address)
  );
}

/** Trying again cannot help with these. */
const FINAL_ERRORS = new Set([
  'wrong_password',
  'password_required',
  'too_many_attempts',
  'declined',
  'no_answer',
  'taken_over',
  'idle',
  'host_unverified',
  'not_member',
  'member_unknown',
  'no_direct_path',
  'bad_direct_address',
  'no_decoder',
  'session not found',
]);

/**
 * Milliseconds to wait before reconnecting for the `attempt`th time (from 0),
 * or null to give up. A computer that restarts is worth a longer wait.
 */
export function retryDelay(
  attempt: number,
  error: string | null,
  restarting: boolean,
): number | null {
  if (error !== null && FINAL_ERRORS.has(error)) return null;
  if (attempt >= (restarting ? 60 : 15)) return null;
  return Math.min(1000 * 2 ** attempt, 4000);
}

/** The next smaller size for a picture, or null if it is small enough. */
export function smallerEdge(longEdge: number): number | null {
  return SIZES.find(({ maxEdge }) => maxEdge >= 1280 && maxEdge < longEdge)?.maxEdge ?? null;
}

const WINDOW = 10;
const LIMIT = 5;

/**
 * Tells trouble that lasts from a hiccup: a decoder that is too slow from one
 * catching up after a burst. It has to show in half of the last ten seconds.
 */
export class Lasting {
  private seconds: boolean[] = [];

  add(trouble: boolean): boolean {
    this.seconds = [...this.seconds.slice(1 - WINDOW), trouble];
    return this.seconds.filter(Boolean).length >= LIMIT;
  }

  reset() {
    this.seconds = [];
  }
}

/** Steps for enlarging the picture; 1 is how it fits without. */
export const ZOOMS = [1, 1.25, 1.5, 2, 3, 4];

export function nextZoom(zoom: number, by: 1 | -1): number {
  const at = ZOOMS.indexOf(zoom) + by;
  return ZOOMS[Math.min(ZOOMS.length - 1, Math.max(0, at))];
}

export interface ForwardRule {
  id: string;
  localPort: number;
  host: string;
  port: number;
  enabled: boolean;
}

export const validPort = (port: unknown): port is number =>
  typeof port === 'number' && Number.isInteger(port) && port >= 1 && port <= 65535;

function isRule(value: unknown): value is ForwardRule {
  if (!value || typeof value !== 'object') return false;
  const rule: Partial<Record<keyof ForwardRule, unknown>> = value;
  return (
    typeof rule.id === 'string' &&
    typeof rule.host === 'string' &&
    rule.host !== '' &&
    typeof rule.enabled === 'boolean' &&
    validPort(rule.localPort) &&
    validPort(rule.port)
  );
}

export function parseRules(json: string | null): ForwardRule[] {
  try {
    const saved: unknown = JSON.parse(json ?? '[]');
    return Array.isArray(saved) ? saved.filter(isRule) : [];
  } catch {
    return [];
  }
}
