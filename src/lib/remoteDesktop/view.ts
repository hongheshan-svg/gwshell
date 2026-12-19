// The picture of one display in a window of its own. The connection belongs to
// the main window; this only takes part in it.

import { Channel, invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import type { TranslationKeys } from '../../i18n';
import { cursorCss, type RemoteCursor, type RemoteMessage } from './input';
import { CONTROLLING, Outbox } from './outbox';
import { RemotePicture, supportsHevc } from './picture';
import { bitrateFor, parsePrefs, prefsKey } from './prefs';
import type { RemoteDisplay } from './session';
import { sameDisplay, type ViewSetup } from './windows';

/** Wide enough for the mini window on a sharp screen. */
const MINI_EDGE = 1280;

export interface ViewState {
  /** The number of this picture, or null while there is none. */
  view: number | null;
  hasPicture: boolean;
  fps: number;
  problem: TranslationKeys | null;
}

type HostEvent =
  | { t: 'displays'; displays: RemoteDisplay[] }
  | { t: 'modes'; display: number }
  | { t: 'cursor'; cursor: RemoteCursor }
  | { t: 'other' };

export class RemoteView {
  readonly picture = new RemotePicture(
    () => this.state.view !== null && this.send({ t: 'request_keyframe', view: this.state.view }),
    () => !this.state.hasPicture && this.update({ hasPicture: true }),
  );
  private state: ViewState = { view: null, hasPicture: false, fps: 0, problem: null };
  private readonly subscribers = new Set<() => void>();
  private readonly outbox: Outbox;
  private viewOnly: boolean;
  /** Displays are numbered anew on every connection. */
  private shown: number;
  private unlisten: UnlistenFn[] = [];
  private timer: ReturnType<typeof setInterval> | null = null;
  /** Bumped on every attempt, so late callbacks can tell. */
  private attempt = 0;

  constructor(private readonly setup: ViewSetup) {
    this.outbox = new Outbox(setup.tabId);
    this.viewOnly = setup.viewOnly;
    this.shown = setup.display.id;
  }

  subscribe = (notify: () => void) => {
    this.subscribers.add(notify);
    return () => {
      this.subscribers.delete(notify);
    };
  };

  snapshot = () => this.state;

  private update(patch: Partial<ViewState>) {
    this.state = { ...this.state, ...patch };
    this.subscribers.forEach((notify) => notify());
  }

  send = (message: RemoteMessage) => {
    if (this.state.view === null) return;
    if (this.viewOnly && CONTROLLING.has(message.t)) return;
    this.outbox.send(message);
  };

  async start() {
    const { tabId } = this.setup;
    const attempt = ++this.attempt;
    const unlisten = await Promise.all([
      listen<HostEvent>(`remote-event-${tabId}`, (e) => {
        const event = e.payload;
        if (event.t === 'cursor') this.picture.canvas.style.cursor = cursorCss(event.cursor);
        // The main window has the connection back.
        else if (event.t === 'displays') {
          const display = sameDisplay(this.setup.display, event.displays);
          if (display) {
            this.shown = display.id;
            void this.open(display.id);
          } else this.lose('remote_view_gone');
        }
        // It has another resolution or place now.
        else if (event.t === 'modes' && event.display === this.shown) void this.open(this.shown);
      }),
      listen(`remote-exit-${tabId}`, () => this.lose('remote_view_lost')),
      listen<boolean>(`remote-view-only-${tabId}`, (e) => {
        if (e.payload) this.send({ t: 'release_all' });
        this.viewOnly = e.payload;
      }),
    ]);
    if (attempt !== this.attempt) {
      unlisten.forEach((off) => off());
      return;
    }
    this.unlisten = unlisten;
    this.timer = setInterval(() => {
      const fps = this.state.view === null ? 0 : this.picture.tick();
      if (fps !== this.state.fps) this.update({ fps });
    }, 1000);
    await this.open(this.setup.display.id);
  }

  stop() {
    this.attempt += 1;
    this.unlisten.forEach((off) => off());
    this.unlisten = [];
    if (this.timer) clearInterval(this.timer);
    this.timer = null;
    this.picture.reset();
  }

  private lose(problem: TranslationKeys) {
    this.attempt += 1;
    this.picture.reset();
    this.outbox.clear();
    this.update({ view: null, hasPicture: false, problem });
  }

  private async open(display: number) {
    const attempt = ++this.attempt;
    const current = () => attempt === this.attempt;
    this.picture.reset();
    const { tabId, sessionId, mini } = this.setup;
    try {
      const hevc = await supportsHevc();
      const frames = new Channel<ArrayBuffer>();
      frames.onmessage = (buffer) => {
        if (current()) this.picture.push(buffer);
      };
      if (!current()) return;
      const view = await invoke<number>('remote_view_open', { tabId, frames });
      if (!current()) return;
      this.update({ view, hasPicture: false, problem: null });
      const prefs = parsePrefs(localStorage.getItem(prefsKey(sessionId)));
      const maxEdge =
        mini && (prefs.maxEdge === 0 || prefs.maxEdge > MINI_EDGE) ? MINI_EDGE : prefs.maxEdge;
      this.send({
        t: 'start_video',
        view,
        display,
        max_fps: prefs.fps,
        max_bitrate_kbps: bitrateFor({ maxEdge, bitrateKbps: mini ? null : prefs.bitrateKbps }),
        max_edge: maxEdge,
        hevc: hevc && !prefs.h264Only,
      });
    } catch (error) {
      console.error('Remote view failed to open:', error);
      if (current()) {
        this.lose(String(error) === 'too_many_views' ? 'remote_view_too_many' : 'remote_view_lost');
      }
    }
  }
}
