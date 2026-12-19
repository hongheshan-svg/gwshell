// Windows of their own for remote displays, and what is handed to them.

import type { RemoteDisplay } from './session';

/** An open window, as the backend reports it. */
export interface ViewWindow {
  label: string;
  display: number;
  mini: boolean;
}

export interface ViewSetup {
  tabId: string;
  sessionId: string;
  display: RemoteDisplay;
  mini: boolean;
  remoteMac: boolean;
  viewOnly: boolean;
  notes: boolean;
  theme: string;
}

/**
 * The display a window was opened for, in a list from a new connection.
 * Numbers may have changed, so what it looks like counts first.
 */
export function sameDisplay(
  wanted: RemoteDisplay,
  displays: RemoteDisplay[],
): RemoteDisplay | undefined {
  const alike = displays.filter(
    (d) => d.name === wanted.name && d.width === wanted.width && d.height === wanted.height,
  );
  return (
    alike.find((d) => d.id === wanted.id) ?? alike[0] ?? displays.find((d) => d.id === wanted.id)
  );
}
