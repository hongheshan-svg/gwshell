// A live remote desktop connection. Sessions live outside React, like terminal
// instances, so layout changes can move the picture without reconnecting.

import { Channel, invoke } from '@tauri-apps/api/core';
import { emit, listen, type UnlistenFn } from '@tauri-apps/api/event';
import { AUDIO_KIND, AudioPlayer } from './audio';
import { canUseMic, MicCapture } from './mic';
import {
  chooseSize,
  sizeName,
  bitrateFor,
  DEFAULT_PREFS,
  parsePrefs,
  Lasting,
  smallerEdge,
  prefsKey,
  retryDelay,
  type VideoPrefs,
} from './prefs';
import { History } from './history';
import { Recording, saveScreenshot, type Pointer } from './recording';
import { Transfers } from './transfers';
import { readyToStart, takeWish } from './apps';
import { mayUnlockAutomatically, presenceFailure, type PresenceFailure } from './presence';
import { CONTROLLING, Outbox } from './outbox';
import { colourAvailable } from './colour';
import { RemotePicture, supportsHevc } from './picture';
import type { ViewSetup, ViewWindow } from './windows';
import {
  cursorCss,
  LOCAL_MAC,
  type PowerAction,
  type RemoteCursor,
  type RemoteMessage,
  type ScreenSize,
} from './input';

export interface RemoteDisplay {
  id: number;
  name: string;
  width: number;
  height: number;
  primary: boolean;
}

/** A file or folder the host's user picked for us. */
export interface Offered {
  name: string;
  path: string;
  dir: boolean;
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
  /** No answer for some seconds, but the connection may come back. */
  stalled: boolean;
  error: string | null;
  notice: string | null;
  peerName: string;
  remoteMac: boolean;
  remoteWindows: boolean;
  /** Also reaches the sign-in screen, so locking is harmless. */
  unattended: boolean;
  displays: RemoteDisplay[];
  /** What the displays can be set to, by id; older hosts do not say. */
  modes: Record<number, { original: ScreenSize; sizes: ScreenSize[] } | undefined>;
  prefs: VideoPrefs;
  stats: RemoteStats;
  hasPicture: boolean;
  sound: boolean;
  privacy: boolean;
  /** The host's own speakers are muted. */
  silent: boolean;
  /** Only watching: nothing typed or clicked here goes out. */
  viewOnly: boolean;
  /** Next to someone else who controls the host, which accepts no input. */
  watching: boolean;
  /** The host's screen is locked. */
  locked: boolean;
  unlocking: 'working' | 'failed' | null;
  /** Its system password is kept here, encrypted. */
  unlockSaved: boolean;
  /** This computer can confirm (`touch_id`, `hello`), and if the saved password asks for it. */
  presence: { kind: string | null; enabled: boolean };
  /** Why the saved password was not used: the person must act or type it. */
  unlockAuth: PresenceFailure | null;
  /** The host can show drawings on its screens. */
  notes: boolean;
  /** The host can send the full colour of pictures that hold still. */
  colour: boolean;
  /** The host has a virtual microphone to play ours into. */
  mic: boolean;
  /** What programs there pick as microphone; without `mic`, what would give one. */
  micName: string;
  /** Our microphone is played there. Off at the start of every session. */
  micOn: boolean;
  /** The host can make a screen that is not there, as a second one for us. */
  extraScreen: boolean;
  /** The display made so; 'busy' while it comes or goes. */
  extraScreenOn: number | 'busy' | null;
  /** Displays shown in windows of their own. */
  windows: ViewWindow[];
  /** The host allows terminals and forwarded ports. */
  shell: boolean;
  /** The host can list and start its programs. */
  apps: boolean;
  /** Through a relay server, which is slower; null until known. */
  relayed: boolean | null;
  /** Share of the host's packets that get lost, in percent. */
  loss: number;
  offers: Offered[];
  /** When the host goes off, by `performance.now()`; unset if it cannot plan. */
  powerPlan: { action: PowerAction; at: number } | null | undefined;
  /** Size chosen for a decoder here that could not keep up. */
  slowEdge: number | null;
  /** The computer was told to wake up, and we wait for it. */
  waking: boolean;
  /** Where the wake-up signal went; `helpers` is null while others are asked. */
  wakeSent: { local: boolean; helpers: number | null } | null;
  /** When the recording began, by `performance.now()`. */
  recording: number | null;
  /** A screenshot or recording that was just made. */
  saved: { path: string; error: string | null } | null;
}

type HostEvent =
  | {
      t: 'displays';
      displays: RemoteDisplay[];
      os: string;
      wake?: string[];
      unattended?: boolean;
      shell?: boolean;
      apps?: boolean;
      notes?: boolean;
      colour?: boolean;
      watching?: boolean;
      mic?: boolean;
      mic_name?: string;
      extra_screen?: boolean;
    }
  | { t: 'extra_screen'; displays: RemoteDisplay[]; display: number | null }
  | { t: 'asking' }
  | { t: 'error'; message: string }
  | { t: 'pong'; sent_us: number }
  | { t: 'cursor'; cursor: RemoteCursor }
  | { t: 'privacy'; on: boolean }
  | { t: 'silence'; on: boolean }
  | { t: 'mic'; on: boolean }
  | { t: 'locked'; on: boolean }
  | { t: 'route'; relayed: boolean }
  | { t: 'offer'; entries: Offered[] }
  | { t: 'loss'; permille: number }
  | { t: 'power_plan'; action: PowerAction | null; left_s: number }
  | {
      t: 'modes';
      display: number;
      size: ScreenSize;
      original: ScreenSize;
      sizes: ScreenSize[];
    }
  | { t: 'other' };

/** Pings, one a second, before the connection counts as broken. */
const MAX_UNANSWERED = 12;
/** And before the user is told why nothing moves. */
const STALLED_AFTER = 3;
/** From here on it is no longer pleasant. */
const WEAK_RTT_MS = 150;
const WEAK_LOSS_PERCENT = 5;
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
    stalled: false,
    error: null,
    notice: null,
    peerName: '',
    remoteMac: false,
    remoteWindows: false,
    unattended: false,
    displays: [],
    modes: {},
    prefs: DEFAULT_PREFS,
    stats: NO_STATS,
    hasPicture: false,
    sound: true,
    privacy: false,
    silent: false,
    viewOnly: false,
    watching: false,
    shell: false,
    apps: false,
    notes: false,
    colour: false,
    mic: false,
    micName: '',
    micOn: false,
    extraScreen: false,
    extraScreenOn: null,
    windows: [],
    locked: false,
    unlocking: null,
    unlockSaved: false,
    presence: { kind: null, enabled: false },
    unlockAuth: null,
    relayed: null,
    loss: 0,
    offers: [],
    powerPlan: undefined,
    slowEdge: null,
    waking: false,
    wakeSent: null,
    recording: null,
    saved: null,
  };
  private recording: Recording | null = null;
  /** Where our pointer is on the host, for recordings. */
  private pointer: Pointer | null = null;
  private cursor: RemoteCursor | null = null;
  /** What the host said last about itself, which may be why it ends. */
  private reason: string | null = null;
  readonly audio = new AudioPlayer();
  private readonly microphone = new MicCapture();
  readonly transfers: Transfers;
  readonly history: History;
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
  /** End the session of whoever is there. Only once, or two would fight. */
  private takingOver = false;
  /** Only look. Unlike taking over, this lasts through reconnections. */
  private wantsToWatch = false;
  private readonly slow = new Lasting();
  private readonly weak = new Lasting();
  /** Said once per connection. */
  private weakSaid = false;
  /** The user insists on a size after we made it smaller. */
  private keepSize = false;
  /** The lock state at the start has been dealt with. */
  private lockSeen = false;
  private active = true;
  private unlockTimer: ReturnType<typeof setTimeout> | null = null;
  /** Pings sent since the last answer. */
  private unanswered = 0;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  /** A program to start once, as soon as this session is up. */
  private wish: string | null;

  constructor(
    private readonly tabId: string,
    private readonly sessionId: string,
    private readonly onConnected: (connected: boolean) => void,
  ) {
    this.outbox = new Outbox(tabId);
    this.wish = takeWish(tabId);
    this.history = new History(`gwshell-remote-transfers-${sessionId}`);
    this.transfers = new Transfers(
      tabId,
      () => this.state.status === 'connected',
      ({ id, name, upload, done, savedTo }) =>
        this.history.add({ id, name, upload, size: done, at: Date.now(), savedTo }),
    );
    this.state.prefs = parsePrefs(localStorage.getItem(prefsKey(sessionId)));
    this.audio.setVolume(this.state.prefs.volume);
    window.addEventListener('online', this.hurry);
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
  async connect(password?: string, how: 'control' | 'take_over' | 'watch' = 'control') {
    this.password = password;
    this.takingOver = how === 'take_over';
    this.wantsToWatch = how === 'watch';
    this.restarting = false;
    this.keepSize = false;
    this.update({ slowEdge: null, offers: [] });
    this.update({ retry: 0, privacy: false, silent: false, unlocking: null, waking: false });
    await this.open();
  }

  /** Wake the computer up, then keep trying to connect until it is there. */
  async wake() {
    const addresses = this.wakeAddresses();
    const local = invoke('remote_wake', { addresses }).then(
      () => true,
      (error: unknown) => error,
    );
    // Other computers of ours in that network may send it too; slower.
    const helpers = invoke<number>('remote_wake_helpers', {
      addresses,
      sessionId: this.sessionId,
    }).catch(() => 0);
    const sent = await local;
    if (sent !== true && (await helpers) === 0) throw sent;
    this.update({ wakeSent: { local: sent === true, helpers: null } });
    void helpers.then((count) => {
      this.update({ wakeSent: { local: sent === true, helpers: count } });
    });
    this.takingOver = false;
    this.restarting = false;
    this.keepSize = false;
    this.update({
      retry: 0,
      privacy: false,
      silent: false,
      unlocking: null,
      slowEdge: null,
      offers: [],
      waking: true,
    });
    this.retry(null);
  }

  /** The computer is busy: end the session of whoever controls it. */
  takeOver() {
    return this.connect(this.password, 'take_over');
  }

  /** The computer is busy: look at it next to whoever controls it. */
  watch() {
    return this.connect(this.password, 'watch');
  }

  /** Try again later if that makes sense. */
  private retry(error: string | null): boolean {
    const { waking } = this.state;
    const delay = retryDelay(this.state.retry, error, this.restarting || waking);
    if (delay === null) return false;
    // The first call may have been missed, so it is repeated now and then.
    if (waking && this.state.retry > 0) {
      invoke('remote_wake', { addresses: this.wakeAddresses() }).catch(() => {});
    }
    this.teardown(true);
    this.update({ status: 'connecting', retry: this.state.retry + 1, hasPicture: false });
    this.retryTimer = setTimeout(() => void this.open(), delay);
    return true;
  }

  /** The network is back, so there is no point in waiting for the next try. */
  private readonly hurry = () => {
    if (this.retryTimer) void this.open();
  };

  private async open(): Promise<void> {
    this.teardown(this.state.retry > 0);
    const generation = this.generation;
    const current = () => generation === this.generation;
    this.reason = null;
    this.pointer = null;
    this.update({
      status: 'connecting',
      error: null,
      notice: null,
      hasPicture: false,
      relayed: null,
      stalled: false,
      loss: 0,
      powerPlan: undefined,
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
        listen<'closed' | 'lost' | 'taken_over' | 'idle'>(`remote-exit-${this.tabId}`, (e) => {
          if (!current()) return;
          if (e.payload === 'taken_over' || e.payload === 'idle') {
            this.reason = e.payload;
          }
          this.handleExit(e.payload === 'lost');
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
      const how = {
        relay_only: this.state.prefs.relayOnly,
        direct_only: this.state.prefs.directOnly,
        take_over: this.takingOver,
        watch: this.wantsToWatch,
      };
      this.takingOver = false;
      const peerName = await invoke<string>('remote_connect', {
        tabId: this.tabId,
        sessionId: this.sessionId,
        password: this.password ?? null,
        how,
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

  /** Start the program asked for with the connection, once and only once. */
  private async startWished() {
    const id = this.wish;
    if (id === null || !readyToStart(this.state)) return;
    this.wish = null;
    try {
      await invoke('remote_apps_start', { tabId: this.tabId, id });
    } catch (error) {
      // Its lock state is not known yet: wait for the next change.
      if (String(error) === 'apps_locked') this.wish = id;
      else this.update({ notice: String(error) });
    }
  }

  /** The host serves us from here on. */
  private begin() {
    this.rtts = { count: 0, sum: 0 };
    this.weak.reset();
    this.weakSaid = false;
    this.unanswered = 0;
    this.lockSeen = false;
    this.update({
      waking: false,
      status: 'connected',
      stats: { ...NO_STATS, since: performance.now() },
    });
    this.onConnected(true);
    this.startVideo();
    // Before a broken connection these were on, so they belong back.
    const { privacy, silent, prefs } = this.state;
    this.send({ t: 'set_audio', on: this.state.sound });
    if (this.state.sound) this.audio.start();
    this.timer = setInterval(() => this.tick(), 1000);
    if (this.wantsToWatch) return;
    if (privacy) this.send({ t: 'privacy', on: true });
    if (silent) this.send({ t: 'silence', on: true });
    if (prefs.lockAtEnd) this.send({ t: 'lock_at_end', on: true });
    void this.transfers.pump();
    void this.startWished();
  }

  setPrefs(patch: Partial<VideoPrefs>) {
    const before = this.state.prefs;
    const prefs = { ...before, ...patch };
    const { slowEdge } = this.state;
    this.update({ prefs });
    if (patch.maxEdge !== undefined && slowEdge !== null) {
      this.keepSize = true;
      this.update({ slowEdge: null });
    }
    localStorage.setItem(prefsKey(this.sessionId), JSON.stringify(prefs));
    if (prefs.lockAtEnd !== before.lockAtEnd) {
      this.send({ t: 'lock_at_end', on: prefs.lockAtEnd });
    }
    const picture = (p: VideoPrefs) =>
      [p.display, p.fps, p.maxEdge, p.h264Only, p.trueColour, bitrateFor(p)].join();
    if (picture(prefs) !== picture(before) || slowEdge !== this.state.slowEdge) this.startVideo();
    if (prefs.hostSize !== before.hostSize || prefs.display !== before.display) this.applySize();
    // Which way to go is settled when connecting.
    const route = (p: VideoPrefs) => [p.relayOnly, p.directOnly].join();
    if (route(prefs) !== route(before) && this.state.status === 'connected') {
      void this.connect(this.password, this.wantsToWatch ? 'watch' : 'control');
    }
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

  /** Now, or after so many minutes even if this session is over by then. */
  power(action: PowerAction, minutes: number) {
    if (minutes > 0) {
      this.send({ t: 'power_timer', action, minutes });
      return;
    }
    this.restarting = action === 'restart';
    this.send({ t: 'power', action });
  }

  cancelPower() {
    this.send({ t: 'power_timer', action: null, minutes: 0 });
  }

  /** Without a password, use the saved one. */
  async unlock(password: string, remember: boolean) {
    const { tabId, sessionId } = this;
    this.update({ unlocking: 'working', unlockAuth: null });
    if (this.unlockTimer) clearTimeout(this.unlockTimer);
    this.unlockTimer = null;
    try {
      const sent = await invoke<boolean>('remote_unlock', {
        tabId,
        sessionId,
        password: password || null,
        remember,
      });
      // The host cannot tell whether the password was right: it unlocks or not.
      // Counted from here, as the person may take a while to confirm.
      if (!sent) this.unlockFailed();
      else if (this.state.locked && this.state.unlocking === 'working') {
        this.unlockTimer = setTimeout(() => this.unlockFailed(), UNLOCK_WAIT_MS);
      }
    } catch (error) {
      const refused = presenceFailure(error);
      if (String(error) === 'password_not_saved') this.update({ notice: 'password_not_saved' });
      else if (refused) this.unlockRefused(refused);
      else this.unlockFailed();
    }
    await this.loadUnlockSaved();
  }

  /** The confirmation before the saved password did not happen. */
  private unlockRefused(why: PresenceFailure) {
    if (this.unlockTimer) clearTimeout(this.unlockTimer);
    this.unlockTimer = null;
    this.update({ unlocking: null, unlockAuth: why });
  }

  /** Whether the person is looking at this tab right now. */
  setActive(active: boolean) {
    this.active = active;
  }

  async setPresence(enabled: boolean) {
    try {
      await invoke('remote_presence_set', { enabled });
    } catch (error) {
      const refused = presenceFailure(error);
      // Cancelling the confirmation just leaves things as they were.
      if (refused === 'controlled') this.update({ notice: 'being_controlled' });
      else if (refused !== 'cancelled') this.update({ notice: 'presence_failed' });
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
    const presence = await invoke<{ kind: string | null; enabled: boolean }>(
      'remote_presence',
    ).catch(() => ({ kind: null, enabled: false }));
    this.update({ unlockSaved: saved === true, presence });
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
      void this.startWished();
      return;
    }
    if (this.wantsToWatch) return;
    const { generation } = this;
    await this.loadUnlockSaved();
    const { unlockSaved, unlocking, remoteWindows, unattended } = this.state;
    const possible = !remoteWindows || unattended;
    // Only once, and only if it was locked before we came: a wrong password
    // tried over and over would lock the account, and a user who just locked
    // the screen wants it locked.
    const inFront = this.active && document.hasFocus() && document.visibilityState === 'visible';
    const may = mayUnlockAutomatically({
      first,
      saved: unlockSaved,
      possible,
      idle: unlocking === null,
      confirmOn: this.state.presence.enabled,
      inFront,
    });
    if (generation === this.generation && may) {
      await this.unlock('', false);
    }
  }

  report(notice: string) {
    this.update({ notice });
  }

  dismissNotice() {
    this.reason = null;
    this.update({ notice: null });
  }

  setSound(on: boolean) {
    this.update({ sound: on });
    this.send({ t: 'set_audio', on });
    if (on) this.audio.start();
    // A recording would wait for a sound track that is gone.
    if (!on && this.state.recording === null) this.audio.close();
  }

  /** Must be called from a click: the system asks for the microphone then. */
  async setMic(on: boolean) {
    if (!on) {
      this.microphone.stop();
      this.update({ micOn: false });
      this.send({ t: 'set_mic', on: false });
      return;
    }
    if (!canUseMic(this.state)) return;
    try {
      // False if it was switched off again or the session ended meanwhile.
      if (!(await this.microphone.start(this.tabId))) return;
    } catch (error) {
      const denied = error instanceof DOMException && error.name === 'NotAllowedError';
      this.update({ notice: denied ? 'mic_denied' : 'mic_failed' });
      return;
    }
    this.send({ t: 'set_mic', on: true });
  }

  /** Make a screen on the host to use as a second one, or take it away. */
  setExtraScreen(on: boolean) {
    const { extraScreen, extraScreenOn, watching } = this.state;
    if (!extraScreen || watching || extraScreenOn === 'busy') return;
    if (on === (extraScreenOn !== null)) return;
    this.update({ extraScreenOn: 'busy' });
    this.send({ t: 'set_extra_screen', on });
  }

  /** The displays after a screen came or went. Their numbers may have moved. */
  private handleExtraScreen(displays: RemoteDisplay[], made: number | null) {
    const before = this.shownDisplay();
    const same = (d: RemoteDisplay) =>
      d.name === before?.name && d.width === before.width && d.height === before.height;
    // The new one is shown; when it goes, the one shown before it.
    const shown = made ?? displays.find(same)?.id ?? displays.find((d) => d.primary)?.id;
    // Windows of their own would show whatever has their number now.
    this.closeWindows(false);
    this.update({ displays, modes: {}, extraScreenOn: made });
    const prefs = { ...this.state.prefs, display: shown ?? this.state.prefs.display };
    // Not kept for the next session, where the screen is gone.
    this.update({ prefs });
    this.startVideo();
  }

  async screenshot() {
    try {
      const path = await saveScreenshot(this.picture.canvas, this.state.peerName);
      this.update({ saved: { path, error: null } });
    } catch (e) {
      this.update({ saved: { path: '', error: String(e) } });
    }
  }

  async record(on: boolean) {
    if (!on) {
      this.recording?.stop();
      return;
    }
    if (this.state.recording !== null) return;
    const { generation } = this;
    this.update({ recording: performance.now(), saved: null });
    try {
      const recording = await Recording.start(
        this.picture,
        () => this.pointer,
        this.state.sound ? this.audio.stream() : null,
        this.state.peerName,
        bitrateFor(this.state.prefs) * 1000,
        (path, error) => {
          this.recording = null;
          if (!this.state.sound) this.audio.close();
          this.update({ recording: null, saved: { path, error } });
        },
      );
      this.recording = recording;
      // The connection may have ended while the file was being made.
      if (generation !== this.generation) recording.stop();
    } catch (e) {
      this.update({ recording: null, saved: { path: '', error: String(e) } });
    }
  }

  dismissSaved() {
    this.update({ saved: null });
  }

  setVolume(volume: number) {
    this.setPrefs({ volume });
    this.audio.setVolume(volume);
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

  /** Show the next display that has no window of its own. */
  nextDisplay() {
    const { displays, windows } = this.state;
    const at = displays.findIndex((d) => d.id === this.shownDisplay()?.id);
    const next = [...displays.slice(at + 1), ...displays.slice(0, at)].find(
      (d) => !windows.some((w) => w.display === d.id),
    );
    if (next && !this.mini) this.setPrefs({ display: next.id });
  }

  get mini(): boolean {
    return this.state.windows.some((w) => w.mini);
  }

  /** Show a display in a window of its own; without one, the mini window. */
  async openWindow(display: RemoteDisplay | null, title: string) {
    const shown = display ?? this.shownDisplay();
    if (!shown) return;
    const { notes, prefs } = this.state;
    const viewOnly = this.state.viewOnly || this.state.watching;
    const { tabId, sessionId } = this;
    const mini = display === null;
    const setup: ViewSetup = {
      tabId,
      sessionId,
      display: shown,
      mini,
      remoteMac: this.keysAsMac,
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
      if (mini && prefs.miniOpacity < 1) await this.setMiniOpacity(prefs.miniOpacity);
    } catch (error) {
      this.update({ notice: String(error) });
    }
  }

  async setMiniOpacity(opacity: number) {
    this.setPrefs({ miniOpacity: opacity });
    await invoke('remote_mini_opacity', { tabId: this.tabId, opacity });
  }

  /** Which layout keys are sent for. */
  get keysAsMac(): boolean {
    return this.state.prefs.keepModifiers ? LOCAL_MAC : this.state.remoteMac;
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

  /** Ask for the resolution picked for the display shown. */
  private applySize() {
    const display = this.shownDisplay();
    const modes = display && this.state.modes[display.id];
    if (!modes || this.state.watching || this.wantsToWatch) return;
    const { width, height } = window.screen;
    const scale = window.devicePixelRatio;
    const here: ScreenSize = [Math.round(width * scale), Math.round(height * scale)];
    const size = chooseSize(this.state.prefs.hostSize, modes, here);
    if (sizeName(size) === sizeName([display.width, display.height])) return;
    const back = sizeName(size) === sizeName(modes.original);
    this.send({ t: 'set_mode', display: display.id, size: back ? null : size });
  }

  private handleModes(id: number, size: ScreenSize, modes: RemoteState['modes'][number]) {
    const known = this.state.modes[id] !== undefined;
    const before = this.state.displays.find((d) => d.id === id);
    if (!before) return;
    const [width, height] = size;
    const moved = known || before.width !== width || before.height !== height;
    this.update({
      modes: { ...this.state.modes, [id]: modes },
      displays: this.state.displays.map((d) => (d.id === id ? { ...d, width, height } : d)),
    });
    if (this.shownDisplay()?.id !== id) return;
    // The picture still has the old size, and the pointer the old place.
    if (moved) this.startVideo();
    if (!known) this.applySize();
  }

  private startVideo() {
    const { prefs, status } = this.state;
    const display = this.shownDisplay();
    // The same display cannot be captured twice.
    if (status !== 'connected' || !display || this.mini) return;
    const maxEdge = this.state.slowEdge ?? prefs.maxEdge;
    this.slow.reset();
    this.picture.restart();
    // Smaller pictures have no more colour to give.
    const colour = this.state.colour && prefs.trueColour && maxEdge === 0 && colourAvailable();
    this.picture.setColour(colour);
    this.send({
      t: 'start_video',
      view: 0,
      display: display.id,
      max_fps: prefs.fps,
      max_bitrate_kbps: bitrateFor({ maxEdge, bitrateKbps: prefs.bitrateKbps }),
      max_edge: maxEdge,
      hevc: this.hevc && !prefs.h264Only,
      colour,
      halves: colour,
    });
  }

  send = (message: RemoteMessage) => {
    if (this.state.status !== 'connected') return;
    const { viewOnly, watching } = this.state;
    if ((viewOnly || watching || this.wantsToWatch) && CONTROLLING.has(message.t)) return;
    if (message.t === 'mouse_move' && message.view === 0) {
      const { x, y } = message;
      this.pointer = { x, y, width: this.shownDisplay()?.width ?? 0, cursor: this.cursor };
    }
    if (message.t === 'mouse_delta') {
      // A game draws its own, wherever that is.
      this.pointer = null;
      const { mouseSpeed } = this.state.prefs;
      this.outbox.send({
        ...message,
        dx: message.dx * mouseSpeed,
        dy: message.dy * mouseSpeed,
      });
      return;
    }
    this.outbox.send(message);
  };

  private handleEvent(event: HostEvent) {
    if (event.t === 'asking') {
      this.update({ status: 'asking' });
    } else if (event.t === 'displays') {
      this.update({
        displays: event.displays,
        modes: {},
        remoteMac: event.os === 'macos',
        remoteWindows: event.os === 'windows',
        unattended: event.unattended === true,
        shell: event.shell === true,
        apps: event.apps === true,
        notes: event.notes === true,
        colour: event.colour === true,
        watching: event.watching === true,
        mic: event.mic === true,
        micName: event.mic_name ?? '',
        // Each session, and each new connection, starts with it off.
        micOn: false,
        extraScreen: event.extra_screen === true,
        // The host takes it away with the connection.
        extraScreenOn: null,
        // Only now has a reconnection really worked.
        retry: 0,
      });
      this.restarting = false;
      this.microphone.stop();
      if (event.wake?.length) localStorage.setItem(this.wakeKey, JSON.stringify(event.wake));
      if (this.state.status === 'asking') this.begin();
      else this.startVideo();
      void this.startWished();
    } else if (event.t === 'cursor') {
      this.cursor = event.cursor;
      if (this.pointer) this.pointer = { ...this.pointer, cursor: event.cursor };
      this.picture.canvas.style.cursor = cursorCss(event.cursor);
    } else if (event.t === 'modes') {
      const { display, size, original, sizes } = event;
      this.handleModes(display, size, { original, sizes });
    } else if (event.t === 'privacy') {
      this.update({ privacy: event.on });
    } else if (event.t === 'locked') {
      void this.handleLocked(event.on);
    } else if (event.t === 'silence') {
      this.update({ silent: event.on });
    } else if (event.t === 'extra_screen') {
      this.handleExtraScreen(event.displays, event.display);
    } else if (event.t === 'mic') {
      // The host also ends it by itself.
      if (!event.on) this.microphone.stop();
      this.update({ micOn: event.on });
    } else if (event.t === 'route') {
      if (event.relayed !== this.state.relayed) this.update({ relayed: event.relayed });
    } else if (event.t === 'power_plan') {
      const { powerPlan: before } = this.state;
      const { action, left_s: left } = event;
      // Gone because its time has come, so expect what it does.
      if (action === null && before && before.at - performance.now() < 2000) {
        this.restarting = before.action === 'restart';
      }
      this.update({
        powerPlan: action === null ? null : { action, at: performance.now() + left * 1000 },
      });
    } else if (event.t === 'loss') {
      this.update({ loss: event.permille / 10 });
    } else if (event.t === 'offer') {
      const known = new Set(this.state.offers.map((o) => o.path));
      const added = event.entries.filter((o) => !known.has(o.path));
      this.update({ offers: [...this.state.offers, ...added] });
    } else if (event.t === 'error') {
      if (event.message.startsWith('power_failed')) this.restarting = false;
      // It was unlocked in the meantime, so there is nothing to report.
      if (event.message === 'not_locked') return;
      // Whatever was there is gone with a failure.
      if (event.message.includes('extra_screen')) this.update({ extraScreenOn: null });
      this.reason = event.message;
      this.update({ notice: event.message });
    } else if (event.t === 'pong') {
      const rttMs = Math.max(0, performance.now() - event.sent_us / 1000);
      this.unanswered = 0;
      if (this.state.stalled) this.update({ stalled: false });
      this.rtts.count += 1;
      this.rtts.sum += rttMs;
      const rttAverage = this.rtts.sum / this.rtts.count;
      const rttMax = Math.max(this.state.stats.rttMax ?? 0, rttMs);
      this.update({ stats: { ...this.state.stats, rttMs, rttAverage, rttMax } });
    }
  }

  private handleExit(lost: boolean) {
    const { reason } = this;
    if ((lost || this.restarting || this.state.retry > 0) && this.retry(reason)) return;
    this.teardown();
    this.closeWindows(false);
    this.update({ status: 'closed', retry: 0, error: reason });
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

  dismissOffers() {
    this.update({ offers: [] });
  }

  private watchNetwork() {
    const { stats, loss, notice } = this.state;
    const weak = this.weak.add((stats.rttMs ?? 0) > WEAK_RTT_MS || loss > WEAK_LOSS_PERCENT);
    if (!weak || this.weakSaid || notice !== null) return;
    this.weakSaid = true;
    this.update({ notice: 'weak_network' });
  }

  /** A smaller picture beats one that stutters. */
  private easeDecoder() {
    // The one in control decides about the picture.
    if (this.state.watching) return;
    if (!this.slow.add(this.picture.behind) || this.keepSize) return;
    const { width, height } = this.picture.canvas;
    const slowEdge = smallerEdge(Math.max(width, height));
    if (slowEdge === null) return;
    this.update({ slowEdge, notice: 'slow_decoder' });
    this.startVideo();
  }

  private tick() {
    this.watchNetwork();
    if (!this.mini && !document.hidden) this.easeDecoder();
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
    if (this.unanswered > STALLED_AFTER && !this.state.stalled) this.update({ stalled: true });
    this.send({ t: 'ping', sent_us: Math.round(performance.now() * 1000) });
  }

  /** `comingBack`: terminals on the host wait for the next connection. */
  private teardown(comingBack = false) {
    this.generation += 1;
    this.unlisten.forEach((off) => off());
    this.unlisten = [];
    if (this.unlockTimer) clearTimeout(this.unlockTimer);
    this.unlockTimer = null;
    if (this.retryTimer) clearTimeout(this.retryTimer);
    this.retryTimer = null;
    if (this.timer) clearInterval(this.timer);
    this.timer = null;
    this.recording?.stop();
    this.picture.reset();
    this.audio.close();
    this.microphone.stop();
    this.outbox.clear();
    this.onConnected(false);
    invoke('remote_disconnect', { tabId: this.tabId, comingBack }).catch(() => {});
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
    window.removeEventListener('online', this.hurry);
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
