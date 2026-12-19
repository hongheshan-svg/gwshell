// Programs of the remote computer: favourites kept per saved session, and the
// wish to start one as soon as a session is up.

export interface RemoteApp {
  /** Handed out by the host; stays the same between sessions. */
  id: string;
  name: string;
}

/** More favourites than this are no shortcut any more. */
export const MAX_FAVOURITES = 30;
const MAX_NAME = 80;
const MAX_ID = 64;

export const appsKey = (sessionId: string) => `gwshell-remote-apps-${sessionId}`;

export function isApp(value: unknown): value is RemoteApp {
  if (!value || typeof value !== 'object') return false;
  const app: Partial<Record<keyof RemoteApp, unknown>> = value;
  return (
    typeof app.id === 'string' &&
    app.id !== '' &&
    app.id.length <= MAX_ID &&
    typeof app.name === 'string' &&
    app.name.trim() !== '' &&
    app.name.length <= MAX_NAME
  );
}

/** Favourites read back from storage, ignoring whatever does not fit. */
export function parseFavourites(json: string | null): RemoteApp[] {
  try {
    const saved: unknown = JSON.parse(json ?? '[]');
    if (!Array.isArray(saved)) return [];
    const seen = new Set<string>();
    const apps: RemoteApp[] = [];
    for (const item of saved) {
      if (!isApp(item) || seen.has(item.id)) continue;
      seen.add(item.id);
      apps.push({ id: item.id, name: item.name });
      if (apps.length >= MAX_FAVOURITES) break;
    }
    return apps;
  } catch {
    return [];
  }
}

export function loadFavourites(sessionId: string): RemoteApp[] {
  try {
    return parseFavourites(localStorage.getItem(appsKey(sessionId)));
  } catch {
    return [];
  }
}

export function saveFavourites(sessionId: string, apps: RemoteApp[]): void {
  try {
    localStorage.setItem(appsKey(sessionId), JSON.stringify(apps.slice(0, MAX_FAVOURITES)));
  } catch {
    // Without storage the favourites last as long as the panel.
  }
}

/** Add or remove; adding is refused (unchanged) when the list is full. */
export function toggleFavourite(favourites: RemoteApp[], app: RemoteApp): RemoteApp[] {
  if (favourites.some((f) => f.id === app.id)) return favourites.filter((f) => f.id !== app.id);
  if (favourites.length >= MAX_FAVOURITES) return favourites;
  return [...favourites, { id: app.id, name: app.name }];
}

/** Names containing every word typed, ignoring case; favourites first. */
export function filterApps(apps: RemoteApp[], query: string, favourites: RemoteApp[]): RemoteApp[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const liked = new Set(favourites.map((f) => f.id));
  const shown = apps.filter((app) => {
    const name = app.name.toLowerCase();
    return words.every((word) => name.includes(word));
  });
  return [...shown.filter((a) => liked.has(a.id)), ...shown.filter((a) => !liked.has(a.id))];
}

/** Favourites to start on connecting, by tab; each is used once. */
const wishes = new Map<string, string>();

export function wishToStart(tabId: string, appId: string): void {
  wishes.set(tabId, appId);
}

export function takeWish(tabId: string): string | null {
  const id = wishes.get(tabId) ?? null;
  wishes.delete(tabId);
  return id;
}

/** Whether the wish can be fulfilled now: up, in control, host able and unlocked. */
export function readyToStart(state: {
  status: string;
  apps: boolean;
  watching: boolean;
  viewOnly: boolean;
  locked: boolean;
}): boolean {
  return (
    state.status === 'connected' &&
    state.apps &&
    !state.watching &&
    !state.viewOnly &&
    !state.locked
  );
}
