import React, { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { useTranslation } from 'react-i18next';
import {
  AppWindow,
  Camera,
  EyeOff,
  FolderOpen,
  Gamepad2,
  Lock,
  Maximize2,
  Mic,
  MicOff,
  Minimize2,
  Network,
  PictureInPicture2,
  Power,
  RefreshCw,
  SlidersHorizontal,
  SquareTerminal,
  Volume2,
  VolumeX,
} from 'lucide-react';
import { getCurrentWindow } from '@tauri-apps/api/window';
import type { TabInfo } from '../../types';
import type { TranslationKeys } from '../../i18n';
import { useConfirm } from '../../hooks/useConfirm';
import { useAppStore } from '../../stores/appStore';
import { remoteSession, type RemoteState } from '../../lib/remoteDesktop/session';
import { PadTracker } from '../../lib/remoteDesktop/gamepad';
import { comboLabel, loadCombos, saveCombos } from '../../lib/remoteDesktop/combos';
import { RemoteCombos } from './RemoteCombos';
import { RemoteFilePanel } from './RemoteFilePanel';
import { RemoteOffers } from './RemoteOffers';
import { FPS_CHOICES, nextZoom, SIZES } from '../../lib/remoteDesktop/prefs';
import { RemoteMenu } from './RemoteMenu';
import { RemoteAppsPanel } from './RemoteAppsPanel';
import { RemotePortsPanel } from './RemotePortsPanel';
import { RemoteTerminalPanel } from './RemoteTerminalPanel';
import { RemoteUnlockBar } from './RemoteUnlockBar';
import { PenTools } from './RemotePen';
import { DEFAULT_PEN, type Pen } from '../../lib/remoteDesktop/strokes';
import { RemoteShortcuts } from './RemoteShortcuts';
import { loadShortcuts, saveShortcuts, type Action } from '../../lib/remoteDesktop/shortcuts';
import { useFileDrop } from '../../lib/remoteDesktop/drop';
import { RemoteSaved } from './RemoteSaved';
import { clock } from '../../lib/remoteDesktop/clock';
import { LOCAL_WINDOWS } from '../../lib/remoteDesktop/input';
import { RemoteStage } from './RemoteStage';

const ERROR_KEYS: Record<string, TranslationKeys> = {
  wrong_password: 'remote_err_wrong_password',
  too_many_attempts: 'remote_err_too_many_attempts',
  busy: 'remote_err_busy',
  declined: 'remote_err_declined',
  no_answer: 'remote_err_no_answer',
  taken_over: 'remote_err_taken_over',
  idle: 'remote_err_idle',
  watch_refused: 'remote_err_watch_refused',
  watch_full: 'remote_err_watch_full',
  notes_full: 'remote_err_notes_full',
  device_not_found: 'remote_err_not_found',
  lookup_timeout: 'remote_err_lookup',
  host_unverified: 'remote_err_host_unverified',
  not_member: 'remote_err_not_member',
  member_unknown: 'remote_err_member_unknown',
  password_required: 'remote_err_password_required',
  clipboard_files_too_large: 'remote_err_clipboard_files',
  no_gamepad_driver: 'remote_err_gamepad_driver',
  no_gamepad_permission: 'remote_err_gamepad_permission',
  no_gamepad_support: 'remote_err_gamepad_support',
  password_not_saved: 'remote_err_password_not_saved',
  being_controlled: 'remote_err_presence_controlled',
  presence_failed: 'remote_err_presence',
  needs_unattended: 'remote_locked_stuck',
  sas_unattended: 'remote_err_sas_unattended',
  sas_forbidden: 'remote_err_sas_forbidden',
  no_silence: 'remote_err_silence',
  shell_disabled: 'remote_err_shell',
  apps_disabled: 'remote_err_apps',
  apps_locked: 'remote_err_apps_locked',
  app_unknown: 'remote_err_app_unknown',
  no_privacy_screen: 'remote_err_privacy',
  wayland_declined: 'remote_err_wayland_declined',
  wayland_timeout: 'remote_err_wayland_timeout',
  wayland_failed: 'remote_err_wayland_failed',
  wayland_pipewire: 'remote_err_wayland_failed',
  wayland_format: 'remote_err_wayland_failed',
  wayland_dmabuf: 'remote_err_wayland_failed',
  wayland_closed: 'remote_err_wayland_closed',
  wayland_no_portal: 'remote_err_wayland_portal',
  wayland_no_pipewire: 'remote_err_wayland_pipewire',
  wayland_no_input: 'remote_err_wayland_input',
  no_decoder: 'remote_err_no_decoder',
  slow_decoder: 'remote_slow_decoder',
  weak_network: 'remote_weak_network',
  mic_denied: 'remote_mic_denied',
  mic_failed: 'remote_mic_failed',
};
const WAITING: Partial<Record<RemoteState['status'], TranslationKeys>> = {
  asking: 'remote_asking',
  connected: 'remote_waiting_picture',
};
const ASK_PASSWORD = new Set(['wrong_password', 'password_required']);

const SIZE_LABELS: Record<number, TranslationKeys | null> = {
  0: 'remote_quality_native',
  1920: 'remote_quality_balanced',
  1280: 'remote_quality_saver',
};
const SIZE_NAMES: Record<number, string> = { 3840: '4K', 2560: '2K', 854: '480p' };

/** Combinations the local system would swallow, as physical key codes. */
const SPECIAL_KEYS: { label: string; mac: string[] | null; other: string[] | null }[] = [
  { label: 'Ctrl+Alt+Del', mac: null, other: ['ControlLeft', 'AltLeft', 'Delete'] },
  { label: 'Alt+Tab', mac: null, other: ['AltLeft', 'Tab'] },
  { label: 'Win', mac: null, other: ['MetaLeft'] },
  { label: 'Win+D', mac: null, other: ['MetaLeft', 'KeyD'] },
  { label: '⌘ Tab', mac: ['MetaLeft', 'Tab'], other: null },
  { label: '⌘ Space', mac: ['MetaLeft', 'Space'], other: null },
  { label: '⌘ Q', mac: ['MetaLeft', 'KeyQ'], other: null },
  { label: 'Esc', mac: ['Escape'], other: ['Escape'] },
];

export const RemoteDesktopView: React.FC<{
  tab: TabInfo;
  isActive: boolean;
  visible?: boolean;
}> = ({ tab, isActive, visible = isActive }) => {
  const { t } = useTranslation();
  const updateTabConnected = useAppStore((s) => s.updateTabConnected);
  const vaultLocked = useAppStore((s) => s.vaultLocked);
  const session = remoteSession(tab.id, tab.sessionId, (connected) =>
    // Deferred: the first call can happen while this component renders.
    queueMicrotask(() => updateTabConnected(tab.id, connected)),
  );
  const state = useSyncExternalStore(session.subscribe, session.snapshot);
  const { canvas } = session.picture;
  const resumeAudio = () => session.audio.resume();
  const rootRef = useRef<HTMLDivElement>(null);
  const stageRef = useRef<HTMLDivElement>(null);
  const confirm = useConfirm();
  const [password, setPassword] = useState('');
  const [fullscreen, setFullscreen] = useState(false);
  const [captureFailed, setCaptureFailed] = useState(false);
  const [captured, setCaptured] = useState(false);
  const [ownCombos, setOwnCombos] = useState(loadCombos);
  const [pen, setPen] = useState<Pen | null>(null);
  const [shortcuts, setShortcuts] = useState(loadShortcuts);
  const [zoom, setZoom] = useState(1);
  const [wakeError, setWakeError] = useState<string | null>(null);
  const [panel, setPanel] = useState<'files' | 'terminal' | 'ports' | 'apps' | 'menu' | null>(null);
  /** From the first use on, terminals stay until the session ends. */
  const [terminals, setTerminals] = useState(false);
  const toggle = (name: typeof panel) => setPanel(panel === name ? null : name);
  /** Files dropped on the picture, on their way to the file panel. */
  const [dropped, setDropped] = useState<string[]>([]);
  const inControl = state.status === 'connected' && !state.watching;
  const here = isActive && inControl;
  useFileDrop(here ? '.remote-desktop' : null, (paths) => {
    setDropped(paths);
    setPanel('files');
  });

  // Locking GWShell takes the microphone away.
  useEffect(() => {
    if (vaultLocked && state.micOn) void session.setMic(false);
  }, [vaultLocked, state.micOn, session]);

  // Back from a broken connection, keys still belong to an open terminal.
  const inTerminal = panel === 'terminal';
  useEffect(() => session.setActive(isActive), [session, isActive]);

  useEffect(() => {
    if (isActive && state.status === 'connected' && !inTerminal) stageRef.current?.focus();
  }, [isActive, state.status, inTerminal]);

  useEffect(() => {
    const onChange = () => setFullscreen(document.fullscreenElement === rootRef.current);
    document.addEventListener('fullscreenchange', onChange);
    return () => document.removeEventListener('fullscreenchange', onChange);
  }, []);

  // Controllers have no events for their buttons: they must be polled.
  useEffect(() => {
    if (!isActive || state.status !== 'connected' || !navigator.getGamepads) return;
    const tracker = new PadTracker();
    const poll = () => {
      tracker.poll(navigator.getGamepads(), document.hasFocus()).forEach((m) => session.send(m));
      frame = requestAnimationFrame(poll);
    };
    let frame = requestAnimationFrame(poll);
    return () => {
      cancelAnimationFrame(frame);
      tracker.poll([], false).forEach((m) => session.send(m));
    };
  }, [session, isActive, state.status]);

  useEffect(() => {
    const onChange = () => setCaptured(document.pointerLockElement === stageRef.current);
    document.addEventListener('pointerlockchange', onChange);
    return () => document.removeEventListener('pointerlockchange', onChange);
  }, []);

  const confined = here && LOCAL_WINDOWS && state.prefs.confinePointer;
  useEffect(() => {
    if (!confined) return;
    const win = getCurrentWindow();
    const grab = (on: boolean) => void win.setCursorGrab(on).catch(console.error);
    // The area is fixed when asked for, so follow the window.
    const hold = () => grab(document.hasFocus());
    const release = () => grab(false);
    hold();
    window.addEventListener('focus', hold);
    window.addEventListener('resize', hold);
    window.addEventListener('blur', release);
    const moved = win.onMoved(hold);
    return () => {
      window.removeEventListener('focus', hold);
      window.removeEventListener('resize', hold);
      window.removeEventListener('blur', release);
      void moved.then((off) => off());
      release();
    };
  }, [confined]);

  const pressCombo = (codes: string[]) => {
    codes.forEach((code) => session.send({ t: 'key', code, down: true }));
    [...codes].reverse().forEach((code) => session.send({ t: 'key', code, down: false }));
    stageRef.current?.focus();
  };

  const toggleFullscreen = () => {
    if (document.fullscreenElement) void document.exitFullscreen();
    else void rootRef.current?.requestFullscreen();
  };

  // Games read raw movement, which an absolute position cannot express.
  const capturePointer = async () => {
    stageRef.current?.focus();
    try {
      await stageRef.current?.requestPointerLock();
    } catch (error) {
      console.warn('Pointer lock refused:', error);
      setCaptureFailed(true);
    }
  };

  const ask = async (title: string, message: string) => {
    // The dialog lives outside the element that is shown full screen.
    if (document.fullscreenElement) await document.exitFullscreen();
    return confirm({ title, message, danger: true });
  };

  const lock = async () => {
    const stuck = state.remoteWindows && !state.unattended;
    if (stuck && !(await ask(t('remote_lock'), t('remote_lock_confirm')))) return;
    session.send({ t: 'lock' });
  };

  const wake = async () => {
    try {
      setWakeError(null);
      await session.wake();
    } catch (error) {
      setWakeError(String(error));
    }
  };

  const wakeSummary = ({ local, helpers }: { local: boolean; helpers: number | null }) => {
    if (helpers === null) return t('remote_wake_asking');
    if (helpers === 0) return t(local ? 'remote_wake_no_helper' : 'remote_wake_nothing');
    return t(local ? 'remote_wake_via' : 'remote_wake_via_only', { count: helpers });
  };

  const errorText = (code: string) => {
    if (ERROR_KEYS[code]) return t(ERROR_KEYS[code]);
    // Some carry a reason after a colon, which only the log needs.
    const wayland = code.startsWith('wayland_') ? ERROR_KEYS[code.split(':')[0]] : undefined;
    if (wayland) return t(wayland);
    if (code.startsWith('lookup_failed')) return `${t('remote_err_lookup')} (${code.slice(15)})`;
    if (code.startsWith('power_failed')) return t('remote_err_power', { reason: code.slice(14) });
    if (code.startsWith('resolution_failed')) return t('remote_error_resolution');
    return code;
  };
  const { stats, prefs } = state;
  const act = (action: Action) => {
    if (state.status !== 'connected') return;
    if (action === 'fullscreen') toggleFullscreen();
    else if (action === 'toolbar') session.setPrefs({ hideToolbar: !prefs.hideToolbar });
    else if (action === 'view_only') session.setViewOnly(!state.viewOnly);
    else if (action === 'pen') setPen(pen || !state.notes ? null : DEFAULT_PEN);
    else if (action === 'mini') toggleMini();
    else if (action === 'next_display') session.nextDisplay();
    else setZoom(nextZoom(zoom, action === 'zoom_in' ? 1 : -1));
  };
  const title = state.peerName || tab.title;
  const toggleMini = () =>
    session.mini ? session.closeWindows(true) : void session.openWindow(null, title);
  // One picture pixel per screen pixel, whatever the window's scaling; or
  // enlarged from what fits.
  useEffect(() => {
    const { style } = canvas;
    const stage = stageRef.current;
    if (!stage || (!prefs.actualSize && zoom === 1)) {
      style.width = '';
      style.height = '';
      return;
    }
    const fitted = Math.min(stage.clientWidth / canvas.width, stage.clientHeight / canvas.height);
    const scale = zoom * (prefs.actualSize ? 1 / (window.devicePixelRatio || 1) : fitted);
    style.width = `${canvas.width * scale}px`;
    style.height = `${canvas.height * scale}px`;
  }, [canvas, prefs.actualSize, zoom, stats, state.hasPicture]);
  const combos = SPECIAL_KEYS.flatMap((k) => {
    const codes = state.remoteMac ? k.mac : k.other;
    // Windows ignores this one when a program types it.
    if (state.remoteWindows && k.label === 'Ctrl+Alt+Del') return [];
    return codes ? [{ label: k.label, codes }] : [];
  });
  for (const codes of ownCombos) {
    const label = comboLabel(codes, state.remoteMac);
    if (!combos.some((k) => k.label === label)) combos.push({ label, codes });
  }
  const ended = state.status === 'failed' || state.status === 'closed';
  const askPassword = ended && state.error !== null && ASK_PASSWORD.has(state.error);

  // The end is cut off where there is little room, so the latency comes first.
  const numbers =
    state.status === 'connected'
      ? [
          stats.rttMs !== null && `${Math.round(stats.rttMs)} ms`,
          `${stats.fps} FPS`,
          `${(stats.kbps / 1000).toFixed(1)} Mbps`,
          `${canvas.width}×${canvas.height}`,
        ]
          .filter(Boolean)
          .join(' · ')
      : '';

  return (
    <div
      ref={rootRef}
      className="remote-desktop"
      data-bar-hidden={prefs.hideToolbar ? '' : undefined}
      style={{ display: visible || isActive ? 'flex' : 'none' }}
    >
      <div className="remote-toolbar">
        <span className="remote-peer">{state.peerName || tab.title}</span>
        {state.watching && (
          <span className="remote-stats remote-route" title={t('remote_watching_hint')}>
            {t('remote_watching')}
          </span>
        )}
        {state.displays.length > 1 && (
          <select
            aria-label={t('remote_display')}
            value={prefs.display ?? state.displays.find((d) => d.primary)?.id ?? ''}
            onChange={(e) => session.setPrefs({ display: Number(e.target.value) })}
          >
            {state.displays.map((d) => (
              <option
                key={d.id}
                value={d.id}
                disabled={state.windows.some((w) => w.display === d.id)}
              >
                {`${d.name} (${d.width}×${d.height})`}
              </option>
            ))}
          </select>
        )}
        <select
          aria-label={t('remote_quality')}
          disabled={state.watching}
          value={state.slowEdge ?? prefs.maxEdge}
          onChange={(e) => session.setPrefs({ maxEdge: Number(e.target.value) })}
        >
          {SIZES.map(({ maxEdge }) => {
            const label = SIZE_LABELS[maxEdge];
            return (
              <option key={maxEdge} value={maxEdge}>
                {label ? t(label) : SIZE_NAMES[maxEdge]}
              </option>
            );
          })}
        </select>
        <select
          aria-label={t('remote_fps')}
          disabled={state.watching}
          value={prefs.fps}
          onChange={(e) => session.setPrefs({ fps: Number(e.target.value) })}
        >
          {FPS_CHOICES.map((fps) => (
            <option key={fps} value={fps}>{`${fps} FPS`}</option>
          ))}
        </select>
        <select
          aria-label={t('remote_send_keys')}
          disabled={state.watching}
          value=""
          onChange={(e) => {
            const combo = combos.find((k) => k.label === e.target.value);
            if (combo) pressCombo(combo.codes);
          }}
        >
          <option value="">{t('remote_send_keys')}</option>
          {combos.map((k) => (
            <option key={k.label}>{k.label}</option>
          ))}
        </select>
        {state.status === 'connected' && state.relayed !== null && (
          <span
            className="remote-stats remote-route"
            title={t(state.relayed ? 'remote_relayed_hint' : 'remote_direct_hint')}
          >
            {t(state.relayed ? 'remote_relayed' : 'remote_direct')}
          </span>
        )}
        {state.recording !== null && (
          <button
            type="button"
            className="remote-recording"
            onClick={() => void session.record(false)}
            title={t('remote_record_stop')}
          >
            {`● ${clock(performance.now() - state.recording)}`}
          </button>
        )}
        <span className="remote-stats" title={numbers}>
          {numbers}
        </span>
        <button
          type="button"
          onClick={() => {
            session.setSound(!state.sound);
            session.audio.resume();
          }}
          aria-pressed={state.sound}
          title={t(state.sound ? 'remote_mute' : 'remote_unmute')}
        >
          {state.sound ? <Volume2 size={14} /> : <VolumeX size={14} />}
        </button>
        {state.status === 'connected' && !state.watching && state.micName !== '' && (
          <button
            type="button"
            className={state.micOn ? 'remote-mic-on' : undefined}
            disabled={!state.mic || vaultLocked}
            onClick={() => void session.setMic(!state.micOn)}
            aria-pressed={state.micOn}
            title={
              !state.mic
                ? t('remote_mic_missing', { name: state.micName })
                : state.micOn
                  ? t('remote_mic_on', { name: state.micName })
                  : t('remote_mic_off', { name: state.micName })
            }
          >
            {state.micOn ? <Mic size={14} /> : <MicOff size={14} />}
          </button>
        )}
        <button
          type="button"
          disabled={!inControl}
          onClick={() => void capturePointer()}
          aria-pressed={captured}
          title={t('remote_game_mouse')}
        >
          <Gamepad2 size={14} />
        </button>
        <button
          type="button"
          disabled={state.status !== 'connected' || !state.hasPicture || session.mini}
          onClick={() => void session.screenshot()}
          title={t('remote_screenshot')}
        >
          <Camera size={14} />
        </button>
        <PenTools
          pen={pen}
          disabled={state.status !== 'connected' || !state.notes}
          onChange={setPen}
          onClear={() => session.send({ t: 'clear_strokes' })}
        />
        <button
          type="button"
          disabled={state.status !== 'connected'}
          onClick={toggleMini}
          aria-pressed={session.mini}
          title={t('remote_mini')}
        >
          <PictureInPicture2 size={14} />
        </button>
        <button
          type="button"
          disabled={!inControl}
          onClick={() => session.setPrivacy(!state.privacy)}
          aria-pressed={state.privacy}
          title={t('remote_privacy')}
        >
          <EyeOff size={14} />
        </button>
        <button
          type="button"
          disabled={!inControl}
          onClick={() => void lock()}
          title={t('remote_lock')}
        >
          <Lock size={14} />
        </button>
        <button
          type="button"
          disabled={!inControl}
          onClick={() => toggle('files')}
          aria-pressed={panel === 'files'}
          title={t('remote_files')}
        >
          <FolderOpen size={14} />
        </button>
        <button
          type="button"
          disabled={state.status !== 'connected' || !state.shell}
          onClick={() => {
            setTerminals(true);
            toggle('terminal');
          }}
          aria-pressed={panel === 'terminal'}
          title={t(state.shell ? 'remote_terminal' : 'remote_err_shell')}
        >
          <SquareTerminal size={14} />
        </button>
        <button
          type="button"
          disabled={state.status !== 'connected' || !state.shell}
          onClick={() => toggle('ports')}
          aria-pressed={panel === 'ports'}
          title={t(state.shell ? 'remote_ports' : 'remote_err_shell')}
        >
          <Network size={14} />
        </button>
        <button
          type="button"
          disabled={!inControl || !state.apps}
          onClick={() => toggle('apps')}
          aria-pressed={panel === 'apps'}
          title={t(state.apps ? 'remote_apps' : 'remote_err_apps')}
        >
          <AppWindow size={14} />
        </button>
        <button
          type="button"
          disabled={state.status !== 'connected'}
          onClick={() => toggle('menu')}
          aria-pressed={panel === 'menu'}
          title={t('remote_more')}
        >
          <SlidersHorizontal size={14} />
        </button>
        <button
          type="button"
          onClick={toggleFullscreen}
          title={t(fullscreen ? 'remote_exit_fullscreen' : 'remote_fullscreen')}
        >
          {fullscreen ? <Minimize2 size={14} /> : <Maximize2 size={14} />}
        </button>
      </div>
      {state.stalled && state.status === 'connected' && (
        <div className="remote-notice" role="status">
          {t('remote_stalled')}
        </div>
      )}
      {state.notice && !state.stalled && state.status === 'connected' && (
        <div className="remote-notice" role="status">
          {errorText(state.notice)}
          <button type="button" onClick={() => session.dismissNotice()}>
            {t('common.dismiss')}
          </button>
        </div>
      )}
      {state.locked && inControl && <RemoteUnlockBar session={session} state={state} />}
      {state.offers.length > 0 && state.status === 'connected' && (
        <RemoteOffers session={session} offers={state.offers} onSaving={() => setPanel('files')} />
      )}
      {state.saved && <RemoteSaved session={session} saved={state.saved} />}
      {captureFailed && (
        <div className="remote-notice" role="status">
          {t('remote_game_mouse_failed')}
        </div>
      )}
      <RemoteStage
        stageRef={stageRef}
        canvas={canvas}
        view={0}
        remoteMac={session.keysAsMac}
        actualSize={prefs.actualSize || zoom !== 1}
        label={tab.title}
        pen={pen}
        shortcuts={shortcuts}
        send={session.send}
        onPress={resumeAudio}
        onAction={act}
      />
      {prefs.hideToolbar && prefs.showNetwork && state.status === 'connected' && (
        <div className="remote-network">
          {`${stats.rttMs === null ? '–' : Math.round(stats.rttMs)} ms · ${stats.fps} FPS · ${(
            stats.kbps / 1000
          ).toFixed(1)} Mbps`}
        </div>
      )}
      {panel === 'files' && state.status === 'connected' && (
        <RemoteFilePanel
          session={session}
          tabId={tab.id}
          dropped={dropped}
          onDropTaken={() => setDropped([])}
          ask={ask}
          onClose={() => {
            setDropped([]);
            setPanel(null);
          }}
        />
      )}
      {terminals && state.shell && (state.status === 'connected' || state.retry > 0) && (
        <RemoteTerminalPanel
          tabId={tab.id}
          visible={panel === 'terminal' && state.status === 'connected'}
          onClose={() => setPanel(null)}
          onEmpty={() => {
            setTerminals(false);
            setPanel(null);
          }}
        />
      )}
      {state.shell && state.status === 'connected' && (
        <RemotePortsPanel
          tabId={tab.id}
          sessionId={tab.sessionId}
          visible={panel === 'ports'}
          onClose={() => setPanel(null)}
        />
      )}
      {panel === 'apps' && inControl && state.apps && (
        <RemoteAppsPanel
          tabId={tab.id}
          sessionId={tab.sessionId}
          explain={errorText}
          onClose={() => setPanel(null)}
        />
      )}
      {panel === 'menu' && state.status === 'connected' && (
        <RemoteMenu
          session={session}
          state={state}
          title={title}
          zoom={zoom}
          onZoom={(by) => setZoom(nextZoom(zoom, by))}
          ask={ask}
        >
          <RemoteShortcuts
            shortcuts={shortcuts}
            onChange={(next) => {
              saveShortcuts(next);
              setShortcuts(next);
            }}
          />
          <RemoteCombos
            combos={ownCombos}
            remoteMac={state.remoteMac}
            onChange={(next) => {
              saveCombos(next);
              setOwnCombos(next);
            }}
          />
        </RemoteMenu>
      )}
      {session.mini && state.status === 'connected' && (
        <div className="remote-overlay">
          <form
            onSubmit={(e) => {
              e.preventDefault();
              session.closeWindows(true);
            }}
          >
            <span>{t('remote_mini_open')}</span>
            <button type="submit" className="btn">
              {t('remote_mini_back')}
            </button>
          </form>
        </div>
      )}
      {(ended || (!state.hasPicture && !session.mini)) && (
        <div className="remote-overlay">
          {!ended && (
            <form
              onSubmit={(e) => {
                e.preventDefault();
                session.cancel();
              }}
            >
              <span role="status">
                {state.waking && state.status === 'connecting'
                  ? t('remote_waking')
                  : state.retry > 0 && state.status === 'connecting'
                    ? t('remote_reconnecting', { count: state.retry })
                    : t(WAITING[state.status] ?? 'remote_connecting')}
              </span>
              {state.waking && state.status === 'connecting' && state.wakeSent && (
                <span role="status">{wakeSummary(state.wakeSent)}</span>
              )}
              {(state.retry > 0 || state.status === 'asking') && (
                <button type="submit" className="btn">
                  {t('remote_cancel')}
                </button>
              )}
            </form>
          )}
          {ended && (
            <form
              onSubmit={(e) => {
                e.preventDefault();
                void session.connect(password || undefined);
                setPassword('');
              }}
            >
              <span>{state.error ? errorText(state.error) : t('remote_session_ended')}</span>
              {askPassword && (
                <input
                  type="password"
                  autoFocus
                  value={password}
                  placeholder={t('remote_password')}
                  onChange={(e) => setPassword(e.target.value)}
                />
              )}
              <button type="submit" className="btn btn-primary">
                <RefreshCw size={14} /> {t('remote_reconnect')}
              </button>
              {state.error === 'busy' && (
                <>
                  <button type="button" className="btn" onClick={() => void session.watch()}>
                    {t('remote_watch')}
                  </button>
                  <button type="button" className="btn" onClick={() => void session.takeOver()}>
                    {t('remote_take_over')}
                  </button>
                </>
              )}
              {!askPassword && session.wakeAddresses().length > 0 && (
                <button
                  type="button"
                  className="btn"
                  title={t('remote_wake_hint')}
                  onClick={() => void wake()}
                >
                  <Power size={14} /> {t('remote_wake')}
                </button>
              )}
              {wakeError && <span role="status">{wakeError}</span>}
            </form>
          )}
        </div>
      )}
    </div>
  );
};
