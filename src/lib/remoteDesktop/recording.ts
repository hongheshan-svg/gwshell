// Saves what a remote screen shows: one picture, or a video while it lasts.

import { invoke } from '@tauri-apps/api/core';
import type { RemoteCursor } from './input';
import type { RemotePicture } from './picture';

type Kind = 'png' | 'mp4' | 'webm';

interface Saving {
  id: string;
  path: string;
}

/** Best first; which of them exist depends on the system's web view. */
const TYPES: { mimeType: string; kind: Kind }[] = [
  { mimeType: 'video/mp4', kind: 'mp4' },
  { mimeType: 'video/webm;codecs=h264,opus', kind: 'webm' },
  { mimeType: 'video/webm', kind: 'webm' },
];
/** What is lost at most if the app ends in the middle of it. */
const PIECE_MS = 1000;
const KEYFRAME_MS = 2000;
const REPAINT_MS = 250;
const POINTER_MS = 33;

const typeHere = () =>
  typeof MediaRecorder === 'undefined' || !('captureStream' in HTMLCanvasElement.prototype)
    ? undefined
    : TYPES.find((x) => MediaRecorder.isTypeSupported(x.mimeType));

export const canRecord = () => typeHere() !== undefined;

const append = (id: string, data: ArrayBuffer) =>
  invoke('remote_save_append', new Uint8Array(data), { headers: { 'saving-id': id } });

/** "Office 2026-12-19 12.30.05": colons are not allowed in file names. */
export function titleFor(name: string, at: Date): string {
  const two = (n: number) => String(n).padStart(2, '0');
  const day = [at.getFullYear(), two(at.getMonth() + 1), two(at.getDate())].join('-');
  return `${name} ${day} ${[at.getHours(), at.getMinutes(), at.getSeconds()].map(two).join('.')}`;
}

/** Returns where the picture was saved. */
export async function saveScreenshot(canvas: HTMLCanvasElement, name: string): Promise<string> {
  const blob = await new Promise<Blob | null>((done) => canvas.toBlob(done, 'image/png'));
  if (!blob) throw new Error('no picture');
  const title = titleFor(name, new Date());
  const { id, path } = await invoke<Saving>('remote_save_begin', { kind: 'png', title });
  try {
    await append(id, await blob.arrayBuffer());
  } finally {
    await invoke('remote_save_finish', { id });
  }
  return path;
}

export interface Pointer {
  /** Fractions of the picture. */
  x: number;
  y: number;
  /** Of the host's display, as its pointer is drawn for that size. */
  width: number;
  cursor: RemoteCursor | null;
}

/** An arrow with its tip at 0, 0. */
const ARROW = [0, 0, 0, 17, 4, 13, 7, 20, 10, 19, 7, 12, 12, 12];

/** The picture comes without a pointer: we show our own instead of the host's. */
class PointerPainter {
  private cursor: RemoteCursor | null = null;
  private image: HTMLImageElement | null = null;

  paint(context: CanvasRenderingContext2D, pointer: Pointer, area: DOMRect) {
    const { cursor } = pointer;
    if (cursor !== this.cursor) {
      this.cursor = cursor;
      this.image = null;
      if (cursor && 'image' in cursor) {
        this.image = new Image();
        this.image.src = `data:image/png;base64,${cursor.image.png_base64}`;
      }
    }
    if (cursor && 'name' in cursor && cursor.name === 'none') return;
    context.save();
    context.translate(area.x + pointer.x * area.width, area.y + pointer.y * area.height);
    const scale = pointer.width > 0 ? area.width / pointer.width : 1;
    if (cursor && 'image' in cursor && this.image?.complete && this.image.naturalWidth > 0) {
      context.scale(scale, scale);
      context.drawImage(this.image, -Number(cursor.image.x) || 0, -Number(cursor.image.y) || 0);
    } else {
      const size = Math.max(1, area.width / 1920);
      context.scale(size, size);
      context.beginPath();
      for (let i = 0; i < ARROW.length; i += 2) context.lineTo(ARROW[i], ARROW[i + 1]);
      context.closePath();
      context.fillStyle = '#fff';
      context.strokeStyle = '#000';
      context.fill();
      context.stroke();
    }
    context.restore();
  }
}

export class Recording {
  private constructor(
    private readonly recorder: MediaRecorder,
    readonly path: string,
  ) {}

  /** `onEnd` is told where the video is, and what went wrong, if anything. */
  static async start(
    picture: RemotePicture,
    pointer: () => Pointer | null,
    sound: MediaStream | null,
    name: string,
    bitsPerSecond: number,
    onEnd: (path: string, error: string | null) => void,
  ): Promise<Recording> {
    const type = typeHere();
    if (!type) throw new Error('no_recording');
    // A copy, as a video has to keep its size when the picture changes.
    const canvas = document.createElement('canvas');
    const context = canvas.getContext('2d', { alpha: false });
    const from = picture.canvas;
    const { width, height } = from;
    Object.assign(canvas, { width, height });
    const painter = new PointerPainter();
    let shown = pointer();
    const paint = () => {
      const scale = Math.min(width / from.width, height / from.height);
      const [w, h] = [from.width * scale, from.height * scale];
      if (w < width || h < height) context?.clearRect(0, 0, width, height);
      const area = new DOMRect((width - w) / 2, (height - h) / 2, w, h);
      context?.drawImage(from, area.x, area.y, w, h);
      shown = pointer();
      if (context && shown) painter.paint(context, shown, area);
    };
    paint();
    const tracks = [...canvas.captureStream().getVideoTracks(), ...(sound?.getAudioTracks() ?? [])];
    const recorder = new MediaRecorder(new MediaStream(tracks), {
      mimeType: type.mimeType,
      videoBitsPerSecond: bitsPerSecond,
      // Chromium holds an MP4 back until the next keyframe.
      ...{ videoKeyFrameIntervalDuration: KEYFRAME_MS },
    });
    const title = titleFor(name, new Date());
    const { id, path } = await invoke<Saving>('remote_save_begin', { kind: type.kind, title });

    let failed: string | null = null;
    let written = Promise.resolve();
    recorder.ondataavailable = ({ data }) => {
      // One after the other, or the pieces would get mixed up.
      written = written.then(async () => {
        if (failed !== null || data.size === 0) return;
        try {
          await append(id, await data.arrayBuffer());
        } catch (e) {
          failed = String(e);
          if (recorder.state !== 'inactive') recorder.stop();
        }
      });
    };
    recorder.onerror = () => {
      failed ??= 'recording_failed';
    };
    // A screen on which nothing changes sends no pictures, and a video
    // without pictures has no length.
    const repaint = setInterval(paint, REPAINT_MS);
    // It also moves where nothing else does.
    const follow = setInterval(() => {
      if (pointer() !== shown) paint();
    }, POINTER_MS);
    picture.onFrame = paint;
    recorder.onstop = () => {
      clearInterval(repaint);
      clearInterval(follow);
      picture.onFrame = null;
      tracks[0]?.stop();
      void written.then(async () => {
        await invoke('remote_save_finish', { id }).catch(() => {});
        onEnd(path, failed);
      });
    };
    recorder.start(PIECE_MS);
    return new Recording(recorder, path);
  }

  stop() {
    if (this.recorder.state !== 'inactive') this.recorder.stop();
  }
}
