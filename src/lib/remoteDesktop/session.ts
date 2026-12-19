// A live remote desktop connection. Sessions live outside React, like terminal
// instances, so layout changes can move the picture without reconnecting.

import { Channel, invoke } from '@tauri-apps/api/core';
import { emit, listen, type UnlistenFn } from '@tauri-apps/api/event';
import { AUDIO_KIND, AudioPlayer } from './audio';
import {
  bitrateFor,
  DEFAULT_PREFS,
  parsePrefs,
  prefsKey,
  retryDelay,
  type VideoPrefs,
} from './prefs';
import { Transfers } from './transfers';
import { CONTROLLING, Outbox } from './outbox';
import { RemotePicture, supportsHevc } from './picture';
import type { ViewSetup, ViewWindow } from './windows';
import { cursorCss, type RemoteCursor, type RemoteMessage } from './input';

export interface RemoteDisplay {
  id: number;
  name: string;
  width: number;
  height: number;
  primary: boolean;
}

export interface RemoteStats {
  fps: number;
  kbps: number;
  rttMs: number | null;
  /** Over the whole connection. */
  rttAverage: number | null;
  rttMax: number | null;
  codec: string;
  /** From `performance.now()`. */
  since: number;
}

export interface RemoteState {
  /** `asking`: the host's user decides whether we may connect. */
  status: 'connecting' | 'asking' | 'connected' | 'closed' | 'failed';
  /** Getting a broken connection back: which attempt this is; 0 if not. */
  retry: number;
  error: string | null;
  notice: string | null;
  peerName: string;
  remoteMac: boolean;
  remoteWindows: boolean;
  /** Also reaches the sign-in screen, so locking is harmless. */
  unattended: boolean;
  displays: RemoteDisplay[];
  prefs: VideoPrefs;
  stats: RemoteStats;
  hasPicture: boolean;
  sound: boolean;
  privacy: boolean;
  /** The host's own speakers are muted. */
  silent: boolean;
  /** Only watching: nothing typed or clicked here goes out. */
  viewOnly: boolean;
  /** The host's screen is locked. */
  locked: boolean;
  unlocking: 'working' | 'failed' | null;
  /** Its system password is kept here, encrypted. */
  unlockSaved: boolean;
  /** The host can show drawings on its screens. */
  notes: boolean;
  /** Displays shown in windows of their own. */
  windows: ViewWindow[];
  /** The host allows terminals and forwarded ports. */
  shell: boolean;
  /** Through a relay server, which is slower; null until known. */
  relayed: boolean | null;
}

type HostEvent =
  | {
      t: 'displays';
      displays: RemoteDisplay[];
      os: string;
      wake?: string[];
      unattended?: boolean;
      shell?: boolean;
      notes?: boolean;
    }
  | { t: 'asking' }
  | { t: 'error'; message: string }
  | { t: 'pong'; sent_us: number }
  | { t: 'cursor'; cursor: RemoteCursor }
  | { t: 'privacy'; on: boolean }
  | { t: 'silence'; on: boolean }
  | { t: 'locked'; on: boolean }
  | { t: 'route'; relayed: boolean }
  | { t: 'other' };

/** Pings, one a second, before the connection counts as broken. */
const MAX_UNANSWERED = 12;
const UNLOCK_WAIT_MS = 10_000;
const NO_STATS: RemoteStats = {
  fps: 0,
  kbps: 0,
  rttMs: null,
  rttAverage: null,
  rttMax: null,
  codec: '',
  since: 0,
};
export class RemoteSession {
  readonly picture = new RemotePicture(
    () => this.state.displays.length > 0 && this.send({ t: 'request_keyframe', view: 0 }),
    () => !this.state.hasPicture && this.update({ hasPicture: true }),
  );
  state: RemoteState = {
    status: 'connecting',
    retry: 0,
    error: null,
    notice: null,
    peerName: '',
    remoteMac: false,
    remoteWindows: false,
    unattended: false,
    displays: [],
    prefs: DEFAULT_PREFS,
    stats: NO_STATS,
    hasPicture: false,
    sound: true,
    privacy: false,
    silent: false,
    viewOnly: false,
    shell: false,
    notes: false,
    windows: [],
    locked: false,
    unlocking: null,
    unlockSaved: false,
    relayed: null,
  };
  readonly audio = new AudioPlayer();
  readonly transfers: Transfers;
  /** Where the file panel was, for opening it again. */
  lastFolder: string | null = null;

  private readonly subscribers = new Set<() => void>();
  private unlisten: UnlistenFn[] = [];
  private hevc = false;
  private readonly outbox: Outbox;
  private timer: ReturnType<typeof setInterval> | null = null;
  private bytes = 0;
  /** Bumped on every connect and close, so late callbacks can tell. */
  private generation = 0;
  private rtts = { count: 0, sum: 0 };
  private password: string | undefined;
  private restarting = false;
  /** The lock state at the start has been dealt with. */
  private lockSeen = false;
  private unlockTimer: ReturnType<typeof setTimeout> | null = null;
  /** Pings sent since the last answer. */
  private unanswered = 0;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;

  constructor(
    private readonly tabId: string,
    private readonly sessionId: string,
    private readonly onConnected: (connected: boolean) => void,
  ) {
    this.outbox = new Outbox(tabId);
    this.transfers = new Transfers(tabId, () => this.state.status === 'connected');
    this.state.prefs = parsePrefs(localStorage.getItem(prefsKey(sessionId)));
  }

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

  /** The user's choice to connect, as opposed to getting a connection back. */
  async connect(password?: string): Promise<void> {
    this.password = password;
    this.restarting = false;
    this.update({ retry: 0, privacy: false, silent: false, unlocking: null });
    await this.open();
  }

  /** Try again later if that makes sense. */
  private retry(error: string | null): boolean {
    const delay = retryDelay(this.state.retry, error, this.restarting);
    if (delay === null) return false;
    this.teardown();
    this.update({ status: 'connecting', retry: this.state.retry + 1, hasPicture: false });
    this.retryTimer = setTimeout(() => void this.open(), delay);
    return true;
  }

  private async open(): Promise<void> {
    this.teardown();
    const generation = this.generation;
    const current = () => generation === this.generation;
    this.update({
      status: 'connecting',
      error: null,
      notice: null,
      hasPicture: false,
      relayed: null,
      locked: false,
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
        listen<'closed' | 'lost'>(`remote-exit-${this.tabId}`, (e) => {
          if (current()) this.handleExit(e.payload === 'lost');
        }),
        listen<ViewWindow[]>(`remote-windows-${this.tabId}`, (e) => {
          if (current()) this.handleWindows(e.payload);
        }),
      ]);
      if (!current()) {
        unlisten.forEach((off) => off());
        return;
      }
      this.unlisten = unlisten;
      // Some may have been closed while nothing was listening.
      const windows = await invoke<ViewWindow[]>('remote_windows', { tabId: this.tabId });
      if (!current()) return;
      this.update({ windows });
      const frames = new Channel<ArrayBuffer>();
      frames.onmessage = (buffer) => {
        if (current()) this.handleFrame(buffer);
      };
      const peerName = await invoke<string>('remote_connect', {
        tabId: this.tabId,
        sessionId: this.sessionId,
        password: this.password ?? null,
        frames,
      });
      if (!current()) return;
      this.update({ peerName });
      // The host may already have said that its user is being asked.
      if (this.state.status === 'connecting') this.begin();
    } catch (error) {
      if (!current()) return;
      if (this.state.retry > 0 && this.retry(String(error))) return;
      this.teardown();
      this.closeWindows(false);
      this.update({ status: 'failed', retry: 0, error: String(error) });
    }
  }

  /** The host serves us from here on. */
  private begin() {
    this.rtts = { count: 0, sum: 0 };
    this.unanswered = 0;
    this.lockSeen = false;
    this.update({ status: 'connected', stats: { ...NO_STATS, since: performance.now() } });
    this.onConnected(true);
    this.startVideo();
    // Before a broken connection these were on, so they belong back.
    const { privacy, silent, prefs } = this.state;
    if (privacy) this.send({ t: 'privacy', on: true });
    if (silent) this.send({ t: 'silence', on: true });
    if (prefs.lockAtEnd) this.send({ t: 'lock_at_end', on: true });
    this.send({ t: 'set_audio', on: this.state.sound });
    this.timer = setInterval(() => this.tick(), 1000);
    void this.transfers.pump();
  }

  setPrefs(patch: Partial<VideoPrefs>) {
    const before = this.state.prefs;
    const prefs = { ...before, ...patch };
    this.update({ prefs });
    localStorage.setItem(prefsKey(this.sessionId), JSON.stringify(prefs));
    if (prefs.lockAtEnd !== before.lockAtEnd) {
      this.send({ t: 'lock_at_end', on: prefs.lockAtEnd });
    }
    const picture = (p: VideoPrefs) => [p.display, p.fps, p.maxEdge, bitrateFor(p)].join();
    if (picture(prefs) !== picture(before)) this.startVideo();
  }

  setViewOnly(on: boolean) {
    // Let go of whatever is still held before going quiet.
    if (on) this.send({ t: 'release_all' });
    this.update({ viewOnly: on });
    void emit(`remote-view-only-${this.tabId}`, on);
  }

  setSilent(on: boolean) {
    this.send({ t: 'silence', on });
  }

  power(action: 'restart' | 'shutdown') {
    this.restarting = action === 'restart';
    this.send({ t: 'power', action });
  }

  /** Without a password, use the saved one. */
  async unlock(password: string, remember: boolean) {
    const { tabId, sessionId } = this;
    this.update({ unlocking: 'working' });
    if (this.unlockTimer) clearTimeout(this.unlockTimer);
    // The host cannot tell whether the password was right: it unlocks or not.
    this.unlockTimer = setTimeout(() => this.unlockFailed(), UNLOCK_WAIT_MS);
    try {
      const sent = await invoke<boolean>('remote_unlock', {
        tabId,
        sessionId,
        password: password || null,
        remember,
      });
      if (!sent) this.unlockFailed();
    } catch (error) {
      if (String(error) === 'password_not_saved') this.update({ notice: 'password_not_saved' });
      else this.unlockFailed();
    }
    await this.loadUnlockSaved();
  }

  private unlockFailed() {
    if (this.unlockTimer) clearTimeout(this.unlockTimer);
    this.unlockTimer = null;
    if (this.state.unlocking === 'working') this.update({ unlocking: 'failed' });
  }

  private async loadUnlockSaved() {
    const { sessionId } = this;
    const saved = await invoke<boolean>('remote_unlock_saved', { sessionId }).catch(() => false);
    this.update({ unlockSaved: saved === true });
  }

  async forgetUnlock() {
    await invoke('remote_unlock_forget', { sessionId: this.sessionId }).catch(() => {});
    await this.loadUnlockSaved();
  }

  private async handleLocked(on: boolean) {
    this.update({ locked: on });
    const first = !this.lockSeen;
    this.lockSeen = true;
    if (!on) {
      if (this.unlockTimer) clearTimeout(this.unlockTimer);
      this.unlockTimer = null;
      this.update({ unlocking: null });
      return;
    }
    const { generation } = this;
    await this.loadUnlockSaved();
    const { unlockSaved, unlocking, remoteWindows, unattended } = this.state;
    const possible = !remoteWindows || unattended;
    // Only once, and only if it was locked before we came: a wrong password
    // tried over and over would lock the account, and a user who just locked
    // the screen wants it locked.
    if (generation === this.generation && first && unlockSaved && possible && unlocking === null) {
      await this.unlock('', false);
    }
  }

  dismissNotice() {
    this.update({ notice: null });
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

  private get wakeKey() {
    return `gwshell-remote-wake-${this.sessionId}`;
  }

  /** Known once we were connected to this computer before. */
  wakeAddresses(): string[] {
    try {
      const saved: unknown = JSON.parse(localStorage.getItem(this.wakeKey) ?? '[]');
      return Array.isArray(saved) ? saved.filter((a) => typeof a === 'string') : [];
    } catch {
      return [];
    }
  }

  /** The display of the main picture. */
  shownDisplay(): RemoteDisplay | undefined {
    const { displays, prefs } = this.state;
    return (
      displays.find((d) => d.id === prefs.display) ?? displays.find((d) => d.primary) ?? displays[0]
    );
  }

  get mini(): boolean {
    return this.state.windows.some((w) => w.mini);
  }

  /** Show a display in a window of its own; without one, the mini window. */
  async openWindow(display: RemoteDisplay | null, title: string) {
    const shown = display ?? this.shownDisplay();
    if (!shown) return;
    const { remoteMac, viewOnly, notes } = this.state;
    const { tabId, sessionId } = this;
    const mini = display === null;
    const setup: ViewSetup = {
      tabId,
      sessionId,
      display: shown,
      mini,
      remoteMac,
      viewOnly,
      notes,
      theme: document.documentElement.dataset.theme ?? 'dark',
    };
    try {
      await invoke('remote_window_open', {
        tabId,
        display: shown.id,
        mini,
        title,
        aspect: shown.width / shown.height,
        setup,
      });
    } catch (error) {
      this.update({ notice: String(error) });
    }
  }

  closeWindows(miniOnly: boolean) {
    invoke('remote_windows_close', { tabId: this.tabId, miniOnly }).catch(() => {});
  }

  private handleWindows(windows: ViewWindow[]) {
    const before = this.mini;
    this.update({ windows });
    if (this.mini === before) return;
    // The mini window takes over the picture, and gives it back.
    if (this.mini) this.send({ t: 'stop_video', view: 0 });
    else this.startVideo();
  }

  private startVideo() {
    const { prefs, status } = this.state;
    const display = this.shownDisplay();
    // The same display cannot be captured twice.
    if (status !== 'connected' || !display || this.mini) return;
    this.picture.restart();
    this.send({
      t: 'start_video',
      view: 0,
      display: display.id,
      max_fps: prefs.fps,
      max_bitrate_kbps: bitrateFor(prefs),
      max_edge: prefs.maxEdge,
      hevc: this.hevc,
    });
  }

  send = (message: RemoteMessage) => {
    if (this.state.status !== 'connected') return;
    if (this.state.viewOnly && CONTROLLING.has(message.t)) return;
    this.outbox.send(message);
  };

  private handleEvent(event: HostEvent) {
    if (event.t === 'asking') {
      this.update({ status: 'asking' });
    } else if (event.t === 'displays') {
      this.update({
        displays: event.displays,
        remoteMac: event.os === 'macos',
        remoteWindows: event.os === 'windows',
        unattended: event.unattended === true,
        shell: event.shell === true,
        notes: event.notes === true,
        // Only now has a reconnection really worked.
        retry: 0,
      });
      this.restarting = false;
      if (event.wake?.length) localStorage.setItem(this.wakeKey, JSON.stringify(event.wake));
      if (this.state.status === 'asking') this.begin();
      else this.startVideo();
    } else if (event.t === 'cursor') {
      this.picture.canvas.style.cursor = cursorCss(event.cursor);
    } else if (event.t === 'privacy') {
      this.update({ privacy: event.on });
    } else if (event.t === 'locked') {
      void this.handleLocked(event.on);
    } else if (event.t === 'silence') {
      this.update({ silent: event.on });
    } else if (event.t === 'route') {
      if (event.relayed !== this.state.relayed) this.update({ relayed: event.relayed });
    } else if (event.t === 'error') {
      if (event.message.startsWith('power_failed')) this.restarting = false;
      // It was unlocked in the meantime, so there is nothing to report.
      if (event.message === 'not_locked') return;
      this.update({ notice: event.message });
    } else if (event.t === 'pong') {
      const rttMs = Math.max(0, performance.now() - event.sent_us / 1000);
      this.unanswered = 0;
      this.rtts.count += 1;
      this.rtts.sum += rttMs;
      const rttAverage = this.rtts.sum / this.rtts.count;
      const rttMax = Math.max(this.state.stats.rttMax ?? 0, rttMs);
      this.update({ stats: { ...this.state.stats, rttMs, rttAverage, rttMax } });
    }
  }

  private handleExit(lost: boolean) {
    const { notice, retry } = this.state;
    if ((lost || this.restarting || retry > 0) && this.retry(notice)) return;
    this.teardown();
    this.closeWindows(false);
    this.update({ status: 'closed', retry: 0, error: notice });
  }

  private handleFrame(buffer: ArrayBuffer) {
    if (new Uint8Array(buffer, 0, 1)[0] === AUDIO_KIND) {
      this.bytes += buffer.byteLength;
      if (this.state.sound) this.audio.push(buffer);
      return;
    }
    this.bytes += buffer.byteLength;
    this.picture.push(buffer);
  }

  private tick() {
    // Nothing is missing while the mini window has the picture.
    const fps = this.state.displays.length > 0 && !this.mini ? this.picture.tick() : 0;
    this.update({
      stats: {
        ...this.state.stats,
        fps,
        kbps: Math.round((this.bytes * 8) / 1000),
        codec: this.picture.codec,
      },
    });
    this.bytes = 0;
    // QUIC itself takes half a minute to notice.
    this.unanswered += 1;
    if (this.unanswered > MAX_UNANSWERED) {
      this.handleExit(true);
      return;
    }
    this.send({ t: 'ping', sent_us: Math.round(performance.now() * 1000) });
  }

  private teardown() {
    this.generation += 1;
    this.unlisten.forEach((off) => off());
    this.unlisten = [];
    if (this.unlockTimer) clearTimeout(this.unlockTimer);
    this.unlockTimer = null;
    if (this.retryTimer) clearTimeout(this.retryTimer);
    this.retryTimer = null;
    if (this.timer) clearInterval(this.timer);
    this.timer = null;
    this.picture.reset();
    this.audio.close();
    this.outbox.clear();
    this.onConnected(false);
    invoke('remote_disconnect', { tabId: this.tabId }).catch(() => {});
  }

  /** Stop trying to get a broken connection back. */
  cancel() {
    this.teardown();
    this.closeWindows(false);
    this.update({ status: 'closed', retry: 0, error: null });
  }

  close() {
    this.teardown();
    this.closeWindows(false);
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
