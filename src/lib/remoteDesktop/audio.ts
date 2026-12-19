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

/** While the app is hidden, its sound must not give it away. */
let hushed = false;
const players = new Set<AudioPlayer>();

export function hushAll(on: boolean) {
  hushed = on;
  players.forEach((player) => player.applyVolume());
}

export class AudioPlayer {
  private context: AudioContext | null = null;
  private gain: GainNode | null = null;
  private tap: MediaStreamAudioDestinationNode | null = null;
  private volume = 1;
  private queuedUntil = 0;

  /** Browsers only start sound after a user gesture: call this from one. */
  resume() {
    if (this.context?.state === 'suspended') void this.context.resume();
  }

  setVolume(volume: number) {
    this.volume = volume;
    this.applyVolume();
  }

  applyVolume() {
    // Squared, as ears judge loudness that way.
    if (this.gain) this.gain.gain.value = hushed ? 0 : this.volume ** 2;
  }

  private open() {
    const context = (this.context ??= new AudioContext({
      sampleRate: RATE,
      latencyHint: 'interactive',
    }));
    const gain = this.gain ?? context.createGain();
    if (!this.gain) {
      this.gain = gain;
      gain.connect(context.destination);
      players.add(this);
      this.applyVolume();
    }
    return { context, gain };
  }

  /** The sound as it comes in, at full volume, for a recording. */
  stream(): MediaStream {
    const { context } = this.open();
    if (!this.tap) {
      this.tap = context.createMediaStreamDestination();
      // Silence that flows: a recorder may wait for ever for a sound track
      // in which there is nothing at all.
      const silence = context.createConstantSource();
      silence.offset.value = 0;
      silence.connect(this.tap);
      silence.start();
    }
    return this.tap.stream;
  }

  push(buffer: ArrayBuffer) {
    if (buffer.byteLength <= HEADER) return;
    const { context, gain } = this.open();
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
    source.connect(gain);
    if (this.tap) source.connect(this.tap);
    source.start(at);
    this.queuedUntil = at + piece.duration;
  }

  close() {
    void this.context?.close();
    this.context = null;
    this.gain = null;
    this.tap = null;
    players.delete(this);
    this.queuedUntil = 0;
  }
}
