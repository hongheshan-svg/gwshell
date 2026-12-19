import React, { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { useTranslation } from 'react-i18next';
import {
  EyeOff,
  FolderOpen,
  Gamepad2,
  Lock,
  Maximize2,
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
import type { TabInfo } from '../../types';
import type { TranslationKeys } from '../../i18n';
import { useConfirm } from '../../hooks/useConfirm';
import { useAppStore } from '../../stores/appStore';
import { remoteSession, type RemoteState } from '../../lib/remoteDesktop/session';
import { PadTracker } from '../../lib/remoteDesktop/gamepad';
import { comboLabel, loadCombos, saveCombos } from '../../lib/remoteDesktop/combos';
import { RemoteCombos } from './RemoteCombos';
import { RemoteFilePanel } from './RemoteFilePanel';
import { FPS_CHOICES, SIZES } from '../../lib/remoteDesktop/prefs';
import { RemoteMenu } from './RemoteMenu';
import { RemotePortsPanel } from './RemotePortsPanel';
import { RemoteTerminalPanel } from './RemoteTerminalPanel';
import { RemoteUnlockBar } from './RemoteUnlockBar';
import { PenTools, type Pen } from './RemotePen';
import { RemoteStage } from './RemoteStage';

const ERROR_KEYS: Record<string, TranslationKeys> = {
  wrong_password: 'remote_err_wrong_password',
  too_many_attempts: 'remote_err_too_many_attempts',
  busy: 'remote_err_busy',
  declined: 'remote_err_declined',
  no_answer: 'remote_err_no_answer',
  notes_full: 'remote_err_notes_full',
  device_not_found: 'remote_err_not_found',
  lookup_timeout: 'remote_err_lookup',
  host_unverified: 'remote_err_host_unverified',
  password_required: 'remote_err_password_required',
  clipboard_files_too_large: 'remote_err_clipboard_files',
  no_gamepad_driver: 'remote_err_gamepad_driver',
  no_gamepad_permission: 'remote_err_gamepad_permission',
  no_gamepad_support: 'remote_err_gamepad_support',
  password_not_saved: 'remote_err_password_not_saved',
  needs_unattended: 'remote_locked_stuck',
  no_silence: 'remote_err_silence',
  shell_disabled: 'remote_err_shell',
  no_privacy_screen: 'remote_err_privacy',
  no_decoder: 'remote_err_no_decoder',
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
  const [waking, setWaking] = useState<string | null>(null);
  const [panel, setPanel] = useState<'files' | 'terminal' | 'ports' | 'menu' | null>(null);
  const toggle = (name: typeof panel) => setPanel(panel === name ? null : name);

  useEffect(() => {
    if (isActive && state.status === 'connected') stageRef.current?.focus();
  }, [isActive, state.status]);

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
      await invoke('remote_wake', { addresses: session.wakeAddresses() });
      setWaking(t('remote_wake_sent'));
    } catch (error) {
      setWaking(String(error));
    }
  };

  const errorText = (code: string) => {
    if (ERROR_KEYS[code]) return t(ERROR_KEYS[code]);
    if (code.startsWith('lookup_failed')) return `${t('remote_err_lookup')} (${code.slice(15)})`;
    if (code.startsWith('power_failed')) return t('remote_err_power', { reason: code.slice(14) });
    return code;
  };
  const { stats, prefs } = state;
  const title = state.peerName || tab.title;
  // One picture pixel per screen pixel, whatever the window's scaling.
  useEffect(() => {
    const { style } = canvas;
    const scale = window.devicePixelRatio || 1;
    style.width = prefs.actualSize ? `${canvas.width / scale}px` : '';
    style.height = prefs.actualSize ? `${canvas.height / scale}px` : '';
  }, [canvas, prefs.actualSize, stats, state.hasPicture]);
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

  return (
    <div
      ref={rootRef}
      className="remote-desktop"
      style={{ display: visible || isActive ? 'flex' : 'none' }}
    >
      <div className="remote-toolbar">
        <span className="remote-peer">{state.peerName || tab.title}</span>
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
          value={prefs.maxEdge}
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
          value={prefs.fps}
          onChange={(e) => session.setPrefs({ fps: Number(e.target.value) })}
        >
          {FPS_CHOICES.map((fps) => (
            <option key={fps} value={fps}>{`${fps} FPS`}</option>
          ))}
        </select>
        <select
          aria-label={t('remote_send_keys')}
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
            className="remote-stats"
            title={t(state.relayed ? 'remote_relayed_hint' : 'remote_direct_hint')}
          >
            {t(state.relayed ? 'remote_relayed' : 'remote_direct')}
          </span>
        )}
        <span className="remote-stats">
          {state.status === 'connected' &&
            `${canvas.width}×${canvas.height} · ${stats.fps} FPS · ${(stats.kbps / 1000).toFixed(
              1,
            )} Mbps${stats.rttMs === null ? '' : ` · ${Math.round(stats.rttMs)} ms`}`}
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
        <button
          type="button"
          disabled={state.status !== 'connected'}
          onClick={() => void capturePointer()}
          aria-pressed={captured}
          title={t('remote_game_mouse')}
        >
          <Gamepad2 size={14} />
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
          onClick={() =>
            session.mini ? session.closeWindows(true) : void session.openWindow(null, title)
          }
          aria-pressed={session.mini}
          title={t('remote_mini')}
        >
          <PictureInPicture2 size={14} />
        </button>
        <button
          type="button"
          disabled={state.status !== 'connected'}
          onClick={() => session.setPrivacy(!state.privacy)}
          aria-pressed={state.privacy}
          title={t('remote_privacy')}
        >
          <EyeOff size={14} />
        </button>
        <button
          type="button"
          disabled={state.status !== 'connected'}
          onClick={() => void lock()}
          title={t('remote_lock')}
        >
          <Lock size={14} />
        </button>
        <button
          type="button"
          disabled={state.status !== 'connected'}
          onClick={() => toggle('files')}
          aria-pressed={panel === 'files'}
          title={t('remote_files')}
        >
          <FolderOpen size={14} />
        </button>
        <button
          type="button"
          disabled={state.status !== 'connected' || !state.shell}
          onClick={() => toggle('terminal')}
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
      {state.notice && state.status === 'connected' && (
        <div className="remote-notice" role="status">
          {errorText(state.notice)}
          <button type="button" onClick={() => session.dismissNotice()}>
            {t('common.dismiss')}
          </button>
        </div>
      )}
      {state.locked && state.status === 'connected' && (
        <RemoteUnlockBar session={session} state={state} />
      )}
      {captureFailed && (
        <div className="remote-notice" role="status">
          {t('remote_game_mouse_failed')}
        </div>
      )}
      <RemoteStage
        stageRef={stageRef}
        canvas={canvas}
        view={0}
        remoteMac={state.remoteMac}
        actualSize={prefs.actualSize}
        label={tab.title}
        pen={pen}
        send={session.send}
        onPress={resumeAudio}
      />
      {panel === 'files' && state.status === 'connected' && (
        <RemoteFilePanel
          session={session}
          tabId={tab.id}
          isActive={isActive}
          ask={ask}
          onClose={() => setPanel(null)}
        />
      )}
      {panel === 'terminal' && state.status === 'connected' && (
        <RemoteTerminalPanel tabId={tab.id} onClose={() => setPanel(null)} />
      )}
      {state.shell && state.status === 'connected' && (
        <RemotePortsPanel
          tabId={tab.id}
          sessionId={tab.sessionId}
          visible={panel === 'ports'}
          onClose={() => setPanel(null)}
        />
      )}
      {panel === 'menu' && state.status === 'connected' && (
        <RemoteMenu session={session} state={state} title={title} ask={ask}>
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
                {state.retry > 0 && state.status === 'connecting'
                  ? t('remote_reconnecting', { count: state.retry })
                  : t(WAITING[state.status] ?? 'remote_connecting')}
              </span>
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
              {waking && <span role="status">{waking}</span>}
            </form>
          )}
        </div>
      )}
    </div>
  );
};
