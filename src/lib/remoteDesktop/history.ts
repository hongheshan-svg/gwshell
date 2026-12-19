// Files sent to and fetched from one remote computer, kept between sessions.

export interface PastTransfer {
  id: string;
  name: string;
  upload: boolean;
  size: number;
  /** Milliseconds since 1970. */
  at: number;
  /** Where a download ended up here. */
  savedTo?: string;
}

const KEPT = 100;

function isPast(value: unknown): value is PastTransfer {
  if (!value || typeof value !== 'object') return false;
  const x: Partial<Record<keyof PastTransfer, unknown>> = value;
  return (
    typeof x.id === 'string' &&
    typeof x.name === 'string' &&
    typeof x.upload === 'boolean' &&
    typeof x.size === 'number' &&
    typeof x.at === 'number' &&
    Number.isFinite(x.at) &&
    (x.savedTo === undefined || typeof x.savedTo === 'string')
  );
}

export function parseHistory(json: string | null): PastTransfer[] {
  try {
    const saved: unknown = JSON.parse(json ?? '[]');
    return Array.isArray(saved) ? saved.filter(isPast) : [];
  } catch {
    return [];
  }
}

/** Latest first. */
export class History {
  private list: PastTransfer[];
  private readonly subscribers = new Set<() => void>();

  constructor(private readonly key: string) {
    this.list = parseHistory(localStorage.getItem(key));
  }

  subscribe = (notify: () => void) => {
    this.subscribers.add(notify);
    return () => {
      this.subscribers.delete(notify);
    };
  };

  snapshot = () => this.list;

  private set(list: PastTransfer[]) {
    this.list = list;
    try {
      localStorage.setItem(this.key, JSON.stringify(list));
    } catch {
      // No room. It is still there until the session is closed.
    }
    this.subscribers.forEach((notify) => notify());
  }

  add(transfer: PastTransfer) {
    this.set([transfer, ...this.list].slice(0, KEPT));
  }

  clear() {
    this.set([]);
  }
}
