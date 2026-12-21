// Turning browser input into remote input messages.

import type { PadMessage } from './gamepad';

/** Width and height in pixels. */
export type ScreenSize = [width: number, height: number];

export type PowerAction = 'restart' | 'shutdown';

export type RemoteMessage =
  | PadMessage
  | { t: 'mouse_move'; view: number; x: number; y: number }
  | { t: 'mouse_delta'; dx: number; dy: number }
  | { t: 'lock' }
  | { t: 'privacy'; on: boolean }
  | { t: 'lock_at_end'; on: boolean }
  | { t: 'silence'; on: boolean }
  | { t: 'power'; action: PowerAction }
  | { t: 'power_timer'; action: PowerAction | null; minutes: number }
  | { t: 'set_mode'; display: number; size: ScreenSize | null }
  | { t: 'mouse_button'; button: 'left' | 'middle' | 'right' | 'back' | 'forward'; down: boolean }
  | { t: 'scroll'; dx: number; dy: number }
  | { t: 'key'; code: string; down: boolean }
  | { t: 'text'; text: string }
  | { t: 'release_all' }
  | { t: 'request_keyframe'; view: number }
  | { t: 'stop_video'; view: number }
  | {
      t: 'stroke';
      view: number;
      id: number;
      color: number;
      width: number;
      points: [x: number, y: number][];
    }
  | { t: 'clear_strokes' }
  | { t: 'set_audio'; on: boolean }
  | { t: 'set_mic'; on: boolean }
  | { t: 'set_extra_screen'; on: boolean }
  | { t: 'ping'; sent_us: number }
  | {
      t: 'start_video';
      view: number;
      display: number;
      max_fps: number;
      max_bitrate_kbps: number;
      max_edge: number;
      hevc: boolean;
      /** Also send the full colour of pictures that hold still. */
      colour?: boolean;
      /** The colour may come as two pictures, U and V, for large screens. */
      halves?: boolean;
    };

export const LOCAL_MAC = typeof navigator !== 'undefined' && navigator.userAgent.includes('Mac');
export const LOCAL_WINDOWS =
  typeof navigator !== 'undefined' && navigator.userAgent.includes('Windows');

/**
 * Swap Command and Control between a Mac and anything else, so Cmd+C here is
 * Ctrl+C there and the other way round.
 */
export function mapModifier(code: string, localMac: boolean, remoteMac: boolean): string {
  if (localMac === remoteMac) return code;
  switch (code) {
    case 'MetaLeft':
      return 'ControlLeft';
    case 'MetaRight':
      return 'ControlRight';
    case 'ControlLeft':
      return 'MetaLeft';
    case 'ControlRight':
      return 'MetaRight';
    default:
      return code;
  }
}

const isModifier = (code: string) => /^(Meta|Control|Shift|Alt)(Left|Right)$/.test(code);

/**
 * Key messages for one browser key event. macOS never reports the release of a
 * key pressed together with Command, so such keys are released straight away.
 */
export function keyMessages(
  event: { code: string; down: boolean; metaKey: boolean },
  localMac: boolean,
  remoteMac: boolean,
): RemoteMessage[] {
  if (!event.code) return [];
  const code = mapModifier(event.code, localMac, remoteMac);
  if (localMac && event.metaKey && !isModifier(event.code)) {
    return event.down
      ? [
          { t: 'key', code, down: true },
          { t: 'key', code, down: false },
        ]
      : [];
  }
  return [{ t: 'key', code, down: event.down }];
}

/** Position within the picture as fractions, given an aspect-fit canvas. */
export function pointerPosition(
  clientX: number,
  clientY: number,
  rect: { left: number; top: number; width: number; height: number },
  video: { width: number; height: number },
): { x: number; y: number } | null {
  if (rect.width <= 0 || rect.height <= 0 || video.width <= 0 || video.height <= 0) return null;
  const scale = Math.min(rect.width / video.width, rect.height / video.height);
  const width = video.width * scale;
  const height = video.height * scale;
  const left = rect.left + (rect.width - width) / 2;
  const top = rect.top + (rect.height - height) / 2;
  const clamp = (v: number) => Math.min(1, Math.max(0, v));
  return { x: clamp((clientX - left) / width), y: clamp((clientY - top) / height) };
}

/** Wheel distance in lines, whatever unit the browser reports. */
export function wheelLines(delta: number, mode: number): number {
  if (mode === 1) return delta;
  if (mode === 2) return delta * 20;
  return delta / 40;
}

/** Append a message, replacing a pending move that it makes obsolete. */
export function enqueue(queue: RemoteMessage[], message: RemoteMessage): void {
  const last = queue[queue.length - 1];
  if (message.t === 'mouse_move' && last?.t === 'mouse_move') queue[queue.length - 1] = message;
  else if (message.t === 'scroll' && last?.t === 'scroll') {
    queue[queue.length - 1] = { t: 'scroll', dx: last.dx + message.dx, dy: last.dy + message.dy };
  } else if (message.t === 'mouse_delta' && last?.t === 'mouse_delta') {
    queue[queue.length - 1] = {
      t: 'mouse_delta',
      dx: last.dx + message.dx,
      dy: last.dy + message.dy,
    };
  } else if (
    message.t === 'gamepad' &&
    last?.t === 'gamepad' &&
    message.index === last.index &&
    message.state.buttons === last.state.buttons
  ) {
    // Only sticks moved: no button press can get lost.
    queue[queue.length - 1] = message;
  } else queue.push(message);
}

export type RemoteCursor =
  { name: string } | { image: { png_base64: string; x: number; y: number } };

/** CSS for the host's pointer. Its content is untrusted, so it is checked. */
export function cursorCss(cursor: RemoteCursor): string {
  if ('name' in cursor) return /^[a-z-]{1,20}$/.test(cursor.name) ? cursor.name : 'default';
  const { png_base64: png, x, y } = cursor.image;
  if (!/^[A-Za-z0-9+/=]+$/.test(png)) return 'default';
  return `url("data:image/png;base64,${png}") ${Number(x) || 0} ${Number(y) || 0}, default`;
}
