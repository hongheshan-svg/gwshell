// Zoom and pan of the picture on a phone, and the pointer within it. All in
// pixels of the stage, the box that the aspect-fit picture sits in.

import { pointerPosition } from './input';

export interface Size {
  width: number;
  height: number;
}

/** The picture is drawn as `translate(x, y) scale(scale)` from the stage's corner. */
export interface View {
  scale: number;
  x: number;
  y: number;
}

export const NO_ZOOM: View = { scale: 1, x: 0, y: 0 };
export const MAX_ZOOM = 6;
/** How much farther than the finger the pointer goes. */
export const POINTER_GAIN = 1.6;
/** Finger movement that is one line of scrolling. */
const SCROLL_PIXELS = 24;

/** Keeps the picture covering the stage, and the zoom within its limits. */
export function clampView(view: View, stage: Size): View {
  const scale = Math.min(MAX_ZOOM, Math.max(1, view.scale));
  const within = (at: number, length: number) => Math.min(0, Math.max(length * (1 - scale), at));
  return { scale, x: within(view.x, stage.width), y: within(view.y, stage.height) };
}

/** Grow by a factor so that the picture under (cx, cy) stays under it. */
export function zoomAbout(view: View, factor: number, cx: number, cy: number, stage: Size): View {
  const scale = Math.min(MAX_ZOOM, Math.max(1, view.scale * factor));
  const ratio = scale / view.scale;
  return clampView({ scale, x: cx - (cx - view.x) * ratio, y: cy - (cy - view.y) * ratio }, stage);
}

export function panBy(view: View, dx: number, dy: number, stage: Size): View {
  return clampView({ ...view, x: view.x + dx, y: view.y + dy }, stage);
}

/** Where the zoomed stage is, in the shape `pointerPosition` takes. */
const framed = (view: View, stage: Size) => ({
  left: view.x,
  top: view.y,
  width: stage.width * view.scale,
  height: stage.height * view.scale,
});

/** Position within the picture, as fractions, for a position of the stage. */
export function pictureAt(
  view: View,
  stage: Size,
  video: Size,
  x: number,
  y: number,
): { x: number; y: number } | null {
  return pointerPosition(x, y, framed(view, stage), video);
}

/** Where a position within the picture is on the stage; the inverse of `pictureAt`. */
export function stageAt(
  view: View,
  stage: Size,
  video: Size,
  at: { x: number; y: number },
): { x: number; y: number } | null {
  if (stage.width <= 0 || stage.height <= 0 || video.width <= 0 || video.height <= 0) return null;
  const fit = Math.min(stage.width / video.width, stage.height / video.height);
  const [width, height] = [video.width * fit, video.height * fit];
  const left = (stage.width - width) / 2;
  const top = (stage.height - height) / 2;
  return {
    x: view.x + (left + at.x * width) * view.scale,
    y: view.y + (top + at.y * height) * view.scale,
  };
}

/** The pointer moved by a finger's way: farther the less the picture is enlarged. */
export function movePointer(
  at: { x: number; y: number },
  dx: number,
  dy: number,
  view: View,
  stage: Size,
  video: Size,
): { x: number; y: number } {
  if (stage.width <= 0 || stage.height <= 0 || video.width <= 0 || video.height <= 0) return at;
  const fit = Math.min(stage.width / video.width, stage.height / video.height);
  const per = fit * video.width * view.scale;
  const perY = fit * video.height * view.scale;
  const clamp = (v: number) => Math.min(1, Math.max(0, v));
  return {
    x: clamp(at.x + (dx * POINTER_GAIN) / per),
    y: clamp(at.y + (dy * POINTER_GAIN) / perY),
  };
}

/** Pan, if needed, so that the pointer is at least `margin` pixels inside the stage. */
export function keepInView(
  view: View,
  stage: Size,
  video: Size,
  at: { x: number; y: number },
  margin: number,
): View {
  const spot = stageAt(view, stage, video, at);
  if (!spot) return view;
  const inside = (v: number, length: number) =>
    v < margin ? margin - v : v > length - margin ? length - margin - v : 0;
  return panBy(view, inside(spot.x, stage.width), inside(spot.y, stage.height), stage);
}

/** Wheel lines for two fingers' way. The page follows the fingers, so up is down. */
export function scrollLines(dx: number, dy: number): { dx: number; dy: number } {
  return { dx: 0 - dx / SCROLL_PIXELS, dy: 0 - dy / SCROLL_PIXELS };
}
