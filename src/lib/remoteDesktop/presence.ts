/** What a refusal of the backend's check before a saved password means. */
export type PresenceFailure = 'cancelled' | 'unavailable' | 'failed' | 'timeout' | 'controlled';

const CODES: Record<string, PresenceFailure> = {
  presence_cancelled: 'cancelled',
  presence_unavailable: 'unavailable',
  presence_failed: 'failed',
  presence_timeout: 'timeout',
  being_controlled: 'controlled',
};

export function presenceFailure(error: unknown): PresenceFailure | null {
  return CODES[String(error)] ?? null;
}

/** Whether the saved password may be tried without being asked to. */
export function mayUnlockAutomatically(c: {
  first: boolean;
  saved: boolean;
  possible: boolean;
  idle: boolean;
  confirmOn: boolean;
  /** This tab is the one in front and the window has the focus. */
  inFront: boolean;
}): boolean {
  if (!c.first || !c.saved || !c.possible || !c.idle) return false;
  // A prompt out of nowhere in a background tab would be confusing.
  return !c.confirmOn || c.inFront;
}
