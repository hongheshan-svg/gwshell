// Takes the microphone here and passes it on to remote_mic_send in
// src-tauri/src/commands/remote.rs: 16-bit little-endian mono samples at
// 48 kHz, as `remote/mic.rs` expects them.

import { invoke } from '@tauri-apps/api/core';

const RATE = 48_000;
/** 10 ms: the least that a script processor takes, and short enough. */
const CHUNK = 512;

/** Whether the microphone button is there and works. */
export function canUseMic(state: {
  mic: boolean;
  watching: boolean;
  viewOnly: boolean;
  status: string;
}): boolean {
  return state.mic && !state.watching && !state.viewOnly && state.status === 'connected';
}

/** What the controller's samples (-1 to 1) become on the wire. */
export function floatToPcm(samples: Float32Array): Uint8Array {
  const bytes = new Uint8Array(samples.length * 2);
  const view = new DataView(bytes.buffer);
  samples.forEach((sample, i) => {
    const clipped = Math.max(-1, Math.min(1, sample));
    view.setInt16(i * 2, Math.round(clipped < 0 ? clipped * 32768 : clipped * 32767), true);
  });
  return bytes;
}

/** Asks for the microphone only when started, which a click must cause. */
export class MicCapture {
  private context: AudioContext | null = null;
  private stream: MediaStream | null = null;
  private node: ScriptProcessorNode | null = null;
  private sending = 0;
  /** Counts starts and stops, so that a late answer to the prompt is noticed. */
  private turn = 0;

  get running() {
    return this.context !== null;
  }

  async start(tabId: string): Promise<boolean> {
    this.stop();
    const { turn } = this;
    // Made during the click, or it may not be allowed to run.
    const context = new AudioContext({ sampleRate: RATE, latencyHint: 'interactive' });
    this.context = context;
    // The system's own echo cancelling, so the host's sound playing on our
    // loudspeakers is not sent back.
    let stream: MediaStream;
    try {
      stream = await navigator.mediaDevices.getUserMedia({
        audio: {
          echoCancellation: true,
          noiseSuppression: true,
          autoGainControl: true,
          channelCount: 1,
        },
      });
    } catch (error) {
      if (turn !== this.turn) return false;
      this.stop();
      throw error;
    }
    // Stopped meanwhile: the microphone must not stay on.
    if (turn !== this.turn) {
      stream.getTracks().forEach((track) => track.stop());
      return false;
    }
    this.stream = stream;
    void context.resume();
    const source = context.createMediaStreamSource(stream);
    const node = context.createScriptProcessor(CHUNK, 1, 1);
    this.node = node;
    node.onaudioprocess = (event) => {
      // Behind by more than a few pieces: this one is too late to be heard.
      if (this.sending > 4) return;
      this.sending += 1;
      const bytes = floatToPcm(event.inputBuffer.getChannelData(0));
      invoke('remote_mic_send', bytes, { headers: { 'tab-id': tabId } })
        .catch(() => {})
        .finally(() => {
          this.sending -= 1;
        });
    };
    // A processor only runs when it leads somewhere; nothing is heard of it.
    const mute = context.createGain();
    mute.gain.value = 0;
    source.connect(node);
    node.connect(mute);
    mute.connect(context.destination);
    return true;
  }

  stop() {
    this.turn += 1;
    if (this.node) this.node.onaudioprocess = null;
    this.node?.disconnect();
    this.stream?.getTracks().forEach((track) => track.stop());
    void this.context?.close();
    this.node = null;
    this.stream = null;
    this.context = null;
    this.sending = 0;
  }
}
