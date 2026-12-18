// Plays the host's sound: 48 kHz stereo samples from `receive_audio` in
// src-tauri/src/remote/manager.rs.

export const AUDIO_KIND = 3;
const RATE = 48_000;
const HEADER = 8;
/** Held back to ride out uneven arrival. */
const LEAD_S = 0.04;
/** Past this the sound lags the picture, so a piece is dropped to catch up. */
const MAX_LEAD_S = 0.16;

/** When to start the next piece, or null to drop it. */
export function scheduleAt(now: number, queuedUntil: number): number | null {
  if (queuedUntil <= now) return now + LEAD_S;
  return queuedUntil - now > MAX_LEAD_S ? null : queuedUntil;
}

export function splitChannels(buffer: ArrayBuffer): [Float32Array, Float32Array] {
  const view = new DataView(buffer, HEADER);
  const frames = view.byteLength >> 2;
  const left = new Float32Array(frames);
  const right = new Float32Array(frames);
  for (let i = 0; i < frames; i++) {
    left[i] = view.getInt16(i * 4, true) / 32768;
    right[i] = view.getInt16(i * 4 + 2, true) / 32768;
  }
  return [left, right];
}

export class AudioPlayer {
  private context: AudioContext | null = null;
  private queuedUntil = 0;

  /** Browsers only start sound after a user gesture: call this from one. */
  resume() {
    if (this.context?.state === 'suspended') void this.context.resume();
  }

  push(buffer: ArrayBuffer) {
    if (buffer.byteLength <= HEADER) return;
    this.context ??= new AudioContext({ sampleRate: RATE, latencyHint: 'interactive' });
    const context = this.context;
    if (context.state !== 'running') {
      this.resume();
      return;
    }
    const at = scheduleAt(context.currentTime, this.queuedUntil);
    if (at === null) return;
    const [left, right] = splitChannels(buffer);
    const piece = context.createBuffer(2, left.length, RATE);
    piece.getChannelData(0).set(left);
    piece.getChannelData(1).set(right);
    const source = context.createBufferSource();
    source.buffer = piece;
    source.connect(context.destination);
    source.start(at);
    this.queuedUntil = at + piece.duration;
  }

  close() {
    void this.context?.close();
    this.context = null;
    this.queuedUntil = 0;
  }
}
