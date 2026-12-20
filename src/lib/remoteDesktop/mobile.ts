// What only the phone needs to know before anything is loaded.

import { SIZES } from './prefs';

/** A phone: the phone app or a phone's browser. `?mobile` is for development only. */
export function isPhone(userAgent: string, search: string, dev: boolean): boolean {
  if (dev && /[?&]mobile(=1|&|$)/.test(search)) return true;
  return /Android|iPhone|iPod/i.test(userAgent);
}

const QUALITY_KEY = 'gwshell-mobile-quality';
/** Phones start with the saver: mobile networks and small screens. */
export const DEFAULT_QUALITY = 1280;

/** The long edge that new sessions start with. */
export function loadQuality(stored: string | null): number {
  const edge = Number(stored);
  return stored !== null && SIZES.some((s) => s.maxEdge === edge) ? edge : DEFAULT_QUALITY;
}

export const readQuality = () => loadQuality(localStorage.getItem(QUALITY_KEY));
export const writeQuality = (edge: number) => localStorage.setItem(QUALITY_KEY, String(edge));
