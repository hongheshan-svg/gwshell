// A live remote desktop connection. Sessions live outside React, like terminal
// instances, so layout changes can move the picture without reconnecting.

import { Channel, invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { codecString, parseFrame, type RemoteFrame } from './video';
import { AUDIO_KIND, AudioPlayer } from './audio';
import { cursorCss, enqueue, type RemoteCursor, type RemoteMessage } from './input';

export interface RemoteDisplay {
  id: number;
  name: string;
  width: number;
  height: number;
  primary: boolean;
}

export interface VideoPrefs {
  display: number | null;
  fps: number;
  bitrateKbps: number;
  /** Long-edge cap; 0 keeps the native resolution. */
  maxEdge: number;
}

export interface RemoteState {
  status: 'connecting' | 'connected' | 'closed' | 'failed';
  error: string | null;
  notice: string | null;
  peerName: string;
  remoteMac: boolean;
  remoteWindows: boolean;
  displays: RemoteDisplay[];
  prefs: VideoPrefs;
  stats: { fps: number; kbps: number; rttMs: number | null; codec: string };
  hasPicture: boolean;
  sound: boolean;
  privacy: boolean;
  /** Through a relay server, which is slower; null until known. */
  relayed: boolean | null;
}

type HostEvent =
  | { t: 'displays'; displays: RemoteDisplay[]; os: string }
  | { t: 'error'; message: string }
  | { t: 'pong'; sent_us: number }
  | { t: 'cursor'; cursor: RemoteCursor }
  | { t: 'privacy'; on: boolean }
  | { t: 'route'; relayed: boolean }
  | { t: 'other' };

/** Frames the decoder may hold before we jump ahead to a fresh keyframe. */
const MAX_DECODE_QUEUE = 8;
const KEYFRAME_RETRY_MS = 1000;

const DEFAULT_PREFS: VideoPrefs = { display: null, fps: 60, bitrateKbps: 40_000, maxEdge: 0 };

async function supportsHevc(): Promise<boolean> {
  if (typeof VideoDecoder === 'undefined') return false;
  try {
    const support = await VideoDecoder.isConfigSupported({
      codec: 'hvc1.1.6.L153.B0',
      codedWidth: 3840,
      codedHeight: 2160,
      optimizeForLatency: true,
    });
    return support.supported === true;
  } catch {
    return false;
  }
}

export class RemoteSession {
  readonly canvas = document.createElement('canvas');
  state: RemoteState = {
    status: 'connecting',
    error: null,
    notice: null,
    peerName: '',
    remoteMac: false,
    remoteWindows: false,
    displays: [],
    prefs: DEFAULT_PREFS,
    stats: { fps: 0, kbps: 0, rttMs: null, codec: '' },
    hasPicture: false,
    sound: true,
    privacy: false,
    relayed: null,
  };
  readonly audio = new AudioPlayer();

  private readonly context = this.canvas.getContext('2d', { alpha: false, desynchronized: true });
  private readonly subscribers = new Set<() => void>();
  private unlisten: UnlistenFn[] = [];
  private decoder: VideoDecoder | null = null;
  private codec = '';
  private hevc = false;
  private nextSequence: number | null = null;
  private needKeyframe = true;
  private keyframeAskedAt = 0;
  private latest: VideoFrame | null = null;
  private paintScheduled = false;
  private queue: RemoteMessage[] = [];
  private sending = false;
  private timer: ReturnType<typeof setInterval> | null = null;
  private painted = 0;
  private bytes = 0;
  /** Bumped on every connect and close, so late callbacks can tell. */
  private generation = 0;

  constructor(
    private readonly tabId: string,
    private readonly sessionId: string,
    private readonly onConnected: (connected: boolean) => void,
  ) {}

  subscribe = (notify: () => void) => {
    this.subscribers.add(notify);
    return () => {
      this.subscribers.delete(notify);
    };
  };

  snapshot = () => this.state;

  private update(patch: Partial<RemoteState>) {
    this.state = { ...this.state, ...patch };
    this.subscribers.forEach((notify) => notify());
  }

  async connect(password?: string): Promise<void> {
    this.teardown();
    const generation = this.generation;
    const current = () => generation === this.generation;
    this.update({
      status: 'connecting',
      error: null,
      notice: null,
      hasPicture: false,
      privacy: false,
      relayed: null,
    });
    if (typeof VideoDecoder === 'undefined') {
      this.update({ status: 'failed', error: 'no_decoder' });
      return;
    }
    try {
      this.hevc = await supportsHevc();
      const unlisten = await Promise.all([
        listen<HostEvent>(`remote-event-${this.tabId}`, (e) => {
          if (current()) this.handleEvent(e.payload);
        }),
        listen(`remote-exit-${this.tabId}`, () => {
          if (current()) this.handleExit();
        }),
      ]);
      if (!current()) {
        unlisten.forEach((off) => off());
        return;
      }
      this.unlisten = unlisten;
      const frames = new Channel<ArrayBuffer>();
      frames.onmessage = (buffer) => {
        if (current()) this.handleFrame(buffer);
      };
      const peerName = await invoke<string>('remote_connect', {
        tabId: this.tabId,
        sessionId: this.sessionId,
        password: password ?? null,
        frames,
      });
      if (!current()) return;
      this.update({ status: 'connected', peerName });
      this.onConnected(true);
      this.startVideo();
      this.send({ t: 'set_audio', on: this.state.sound });
      this.timer = setInterval(() => this.tick(), 1000);
    } catch (error) {
      if (!current()) return;
      this.teardown();
      this.update({ status: 'failed', error: String(error) });
    }
  }

  setPrefs(patch: Partial<VideoPrefs>) {
    this.update({ prefs: { ...this.state.prefs, ...patch } });
    this.startVideo();
  }

  setSound(on: boolean) {
    this.update({ sound: on });
    this.send({ t: 'set_audio', on });
    if (!on) this.audio.close();
  }

  setPrivacy(on: boolean) {
    // Shown as on only once the host says so.
    this.send({ t: 'privacy', on });
  }

  private startVideo() {
    const { displays, prefs, status } = this.state;
    if (status !== 'connected' || displays.length === 0) return;
    const display =
      displays.find((d) => d.id === prefs.display) ??
      displays.find((d) => d.primary) ??
      displays[0];
    // Frames of the previous stream may still arrive; only a keyframe of the
    // new one restarts decoding.
    this.needKeyframe = true;
    this.send({
      t: 'start_video',
      display: display.id,
      max_fps: prefs.fps,
      max_bitrate_kbps: prefs.bitrateKbps,
      max_edge: prefs.maxEdge,
      hevc: this.hevc,
    });
  }

  /** Send now if idle; otherwise batch with whatever piles up meanwhile. */
  send(message: RemoteMessage) {
    if (this.state.status !== 'connected') return;
    enqueue(this.queue, message);
    if (!this.sending) void this.flush();
  }

  private async flush() {
    this.sending = true;
    try {
      while (this.queue.length > 0) {
        const messages = this.queue;
        this.queue = [];
        await invoke('remote_send', { tabId: this.tabId, messages });
      }
    } catch {
      // The exit event reports the lost connection.
      this.queue = [];
    } finally {
      this.sending = false;
    }
  }

  private handleEvent(event: HostEvent) {
    if (event.t === 'displays') {
      this.update({
        displays: event.displays,
        remoteMac: event.os === 'macos',
        remoteWindows: event.os === 'windows',
      });
      this.startVideo();
    } else if (event.t === 'cursor') {
      this.canvas.style.cursor = cursorCss(event.cursor);
    } else if (event.t === 'privacy') {
      this.update({ privacy: event.on });
    } else if (event.t === 'route') {
      if (event.relayed !== this.state.relayed) this.update({ relayed: event.relayed });
    } else if (event.t === 'error') {
      this.update({ notice: event.message });
    } else if (event.t === 'pong') {
      const rttMs = Math.max(0, performance.now() - event.sent_us / 1000);
      this.update({ stats: { ...this.state.stats, rttMs } });
    }
  }

  private handleExit() {
    const { notice } = this.state;
    this.teardown();
    this.update({ status: 'closed', error: notice });
  }

  private handleFrame(buffer: ArrayBuffer) {
    if (new Uint8Array(buffer, 0, 1)[0] === AUDIO_KIND) {
      this.bytes += buffer.byteLength;
      if (this.state.sound) this.audio.push(buffer);
      return;
    }
    const frame = parseFrame(buffer);
    if (!frame) return;
    this.bytes += buffer.byteLength;
    const expected = this.nextSequence;
    this.nextSequence = (frame.sequence + 1) >>> 0;
    if (expected !== null && expected !== frame.sequence) this.needKeyframe = true;
    if (this.decoder && this.decoder.decodeQueueSize > MAX_DECODE_QUEUE) this.needKeyframe = true;
    if (this.needKeyframe && !frame.keyframe) {
      this.askForKeyframe();
      return;
    }
    try {
      if (frame.keyframe) this.prepareDecoder(frame);
      this.decoder?.decode(
        new EncodedVideoChunk({
          type: frame.keyframe ? 'key' : 'delta',
          timestamp: frame.captureUs,
          data: frame.data,
        }),
      );
      this.needKeyframe = false;
    } catch (error) {
      console.error('Remote frame failed to decode:', error);
      this.resetDecoder();
      this.askForKeyframe();
    }
  }

  private askForKeyframe() {
    const now = performance.now();
    if (now - this.keyframeAskedAt < KEYFRAME_RETRY_MS) return;
    this.keyframeAskedAt = now;
    this.send({ t: 'request_keyframe' });
  }

  private prepareDecoder(frame: RemoteFrame) {
    const codec = codecString(frame.codec, frame.data);
    if (!codec) throw new Error('keyframe without parameter sets');
    const key = `${codec} ${frame.width}x${frame.height}`;
    const behind = (this.decoder?.decodeQueueSize ?? 0) > MAX_DECODE_QUEUE;
    if (this.decoder?.state === 'configured' && key === this.codec && !behind) return;
    this.resetDecoder();
    const decoder = new VideoDecoder({
      output: (picture) => {
        if (this.decoder === decoder) this.present(picture);
        else picture.close();
      },
      error: (error) => {
        if (this.decoder !== decoder) return;
        console.error('Remote video decoder failed:', error);
        this.resetDecoder();
        this.askForKeyframe();
      },
    });
    // No `description`: the stream is Annex-B with in-band parameter sets.
    decoder.configure({
      codec,
      codedWidth: frame.width,
      codedHeight: frame.height,
      optimizeForLatency: true,
    });
    this.decoder = decoder;
    this.codec = key;
  }

  private resetDecoder() {
    const decoder = this.decoder;
    this.decoder = null;
    this.needKeyframe = true;
    if (decoder && decoder.state !== 'closed') decoder.close();
  }

  /** Only the newest decoded picture is painted; older ones are skipped. */
  private present(picture: VideoFrame) {
    this.latest?.close();
    this.latest = picture;
    if (this.paintScheduled) return;
    this.paintScheduled = true;
    requestAnimationFrame(() => {
      this.paintScheduled = false;
      const frame = this.latest;
      this.latest = null;
      if (!frame) return;
      const { displayWidth: width, displayHeight: height } = frame;
      if (this.canvas.width !== width || this.canvas.height !== height) {
        this.canvas.width = width;
        this.canvas.height = height;
      }
      this.context?.drawImage(frame, 0, 0);
      frame.close();
      this.painted += 1;
      if (!this.state.hasPicture) this.update({ hasPicture: true });
    });
  }

  private tick() {
    this.update({
      stats: {
        ...this.state.stats,
        fps: this.painted,
        kbps: Math.round((this.bytes * 8) / 1000),
        codec: this.codec,
      },
    });
    this.painted = 0;
    this.bytes = 0;
    if (this.needKeyframe && this.state.displays.length > 0) this.askForKeyframe();
    this.send({ t: 'ping', sent_us: Math.round(performance.now() * 1000) });
  }

  private teardown() {
    this.generation += 1;
    this.unlisten.forEach((off) => off());
    this.unlisten = [];
    if (this.timer) clearInterval(this.timer);
    this.timer = null;
    this.resetDecoder();
    this.audio.close();
    this.latest?.close();
    this.latest = null;
    this.queue = [];
    this.nextSequence = null;
    this.keyframeAskedAt = 0;
    this.onConnected(false);
    invoke('remote_disconnect', { tabId: this.tabId }).catch(() => {});
  }

  close() {
    this.teardown();
    this.subscribers.clear();
  }
}

const sessions = new Map<string, RemoteSession>();

export function remoteSession(
  tabId: string,
  sessionId: string,
  onConnected: (connected: boolean) => void,
): RemoteSession {
  let session = sessions.get(tabId);
  if (!session) {
    session = new RemoteSession(tabId, sessionId, onConnected);
    sessions.set(tabId, session);
    void session.connect();
  }
  return session;
}

export function closeRemoteSession(tabId: string): void {
  sessions.get(tabId)?.close();
  sessions.delete(tabId);
}
