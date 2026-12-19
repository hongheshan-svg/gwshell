// Plays the host's sound: 48 kHz stereo samples from `receive_audio` in
// src-tauri/src/remote/manager.rs.

export const AUDIO_KIND = 3;
const RATE = 48_000;
const HEADER = 8;
/** Samples per channel for each sequence number, see host/audio.rs. */
const PACKET = 240;
/** Sound held back to ride out uneven arrival: as little as the way allows. */
const MIN_LEAD_S = 0.02;
const MAX_LEAD_S = 0.12;
/** Past this, after the app stood still for example, pieces are dropped. */
const LIMIT_S = 0.4;
const ANEW_S = 0.2;
/** How long to watch before deciding that less would do. */
const WATCH_S = 1;
/** How long without a gap before trying with less, at first and at most. */
const CALM_S = 4;
const MAX_CALM_S = 60;
/** The clock of an output that has just started jumps while it fills up. */
const SETTLE_S = 1;

/** Decides when each piece of sound plays. Times are in seconds. */
export class Pacer {
  lead = MIN_LEAD_S;
  private queuedUntil = 0;
  private lowest = Infinity;
  private watchedSince = 0;
  private calmSince = 0;
  private calm = CALM_S;
  private begun: number | null = null;
  private excess = 0;
  private untilNext = 0;

  /**
   * `gap`: the silence since the last piece. Below zero the sound started
   * anew. Returns when to play it and whether to play it in half the time, or
   * null to drop it.
   */
  next(now: number, duration: number, gap: number): { at: number; short: boolean } | null {
    // After a long silence the two clocks need not agree any more.
    const anew = gap < 0 || gap > ANEW_S;
    const slot = this.queuedUntil + (anew ? 0 : gap);
    const spare = slot - now;
    if (spare <= 0) {
      // It came too late, unless there was just nothing to hear.
      this.begun ??= now;
      if (gap === 0 && now - this.begun > SETTLE_S) this.raise(now);
      this.calmSince = now;
      this.watch(now);
      this.excess = 0;
      const at = now + this.lead;
      this.queuedUntil = at + duration;
      return { at, short: false };
    }
    if (spare > LIMIT_S) return null;
    this.lowest = Math.min(this.lowest, spare);
    if (now - this.watchedSince >= WATCH_S) {
      // What was never needed only delays the sound.
      this.excess = Math.max(0, this.lowest - this.lead);
      this.watch(now);
      if (now - this.calmSince >= this.calm) {
        this.lead = Math.max(this.lead * 0.8, MIN_LEAD_S);
        this.calmSince = now;
      }
    }
    // One in four, as more would be heard.
    const short = this.excess >= duration / 2 && --this.untilNext < 0;
    const at = slot;
    if (short) {
      this.untilNext = 3;
      this.excess -= duration / 2;
      // Measured before this, so it would be taken off twice.
      this.watch(now);
    }
    this.queuedUntil = at + (short ? duration / 2 : duration);
    return { at, short };
  }

  private raise(now: number) {
    this.lead = Math.min(this.lead * 1.5, MAX_LEAD_S);
    this.calm = Math.min(this.calm * 2, MAX_CALM_S);
    this.calmSince = now;
  }

  private watch(now: number) {
    this.lowest = Infinity;
    this.watchedSince = now;
  }
}

/** Half as long, fading from its first half to its second: both ends still fit. */
export function shorten(samples: Float32Array): Float32Array {
  const length = samples.length >> 1;
  const rest = samples.length - length;
  return Float32Array.from({ length }, (_, i) => {
    const part = length > 1 ? i / (length - 1) : 1;
    return samples[i] * (1 - part) + samples[rest + i] * part;
  });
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
  private pacer = new Pacer();
  private nextSequence: number | null = null;

  /** Get ready, as opening the sound output takes a while. */
  start() {
    this.open();
    this.resume();
  }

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
    let [left, right] = splitChannels(buffer);
    const sequence = new DataView(buffer).getUint32(4);
    const gap = this.nextSequence === null ? 0 : (sequence - this.nextSequence) | 0;
    this.nextSequence = (sequence + Math.round(left.length / PACKET)) >>> 0;
    const turn = this.pacer.next(context.currentTime, left.length / RATE, (gap * PACKET) / RATE);
    if (!turn) return;
    if (turn.short) [left, right] = [shorten(left), shorten(right)];
    const piece = context.createBuffer(2, left.length, RATE);
    piece.getChannelData(0).set(left);
    piece.getChannelData(1).set(right);
    const source = context.createBufferSource();
    source.buffer = piece;
    source.connect(gain);
    if (this.tap) source.connect(this.tap);
    source.start(turn.at);
  }

  close() {
    void this.context?.close();
    this.context = null;
    this.gain = null;
    this.tap = null;
    players.delete(this);
    this.pacer = new Pacer();
    this.nextSequence = null;
  }
}
