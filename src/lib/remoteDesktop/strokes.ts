export interface Stroke {
  id: number;
  /** 0xRRGGBB. */
  color: number;
  /** Fractions of the display: `width` and x of its width, y of its height. */
  width: number;
  points: [x: number, y: number][];
}

/**
 * Add a piece to the stroke that had `from` points before. Pieces may come
 * twice. Returns null if something before this one is missing.
 */
export function addPiece(strokes: Stroke[], from: number, piece: Stroke): Stroke[] | null {
  const known = strokes.find((s) => s.id === piece.id);
  if ((known?.points.length ?? 0) < from) return null;
  if (!known) return [...strokes, piece];
  if (known.points.length >= from + piece.points.length) return strokes;
  const points = [...known.points.slice(0, from), ...piece.points];
  return strokes.map((s) => (s === known ? { ...s, points } : s));
}

export interface Pen {
  /** 0xRRGGBB. */
  color: number;
  /** As a fraction of the display's width. */
  width: number;
}

export const DEFAULT_PEN: Pen = { color: 0xef4444, width: 0.003 };
