import React, { useCallback, useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { useTranslation } from 'react-i18next';
import {
  EyeOff,
  FolderOpen,
  Gamepad2,
  Lock,
  Maximize2,
  Minimize2,
  RefreshCw,
  Volume2,
  VolumeX,
} from 'lucide-react';
import type { TabInfo } from '../../types';
import type { TranslationKeys } from '../../i18n';
import { useConfirm } from '../../hooks/useConfirm';
import { useAppStore } from '../../stores/appStore';
import { remoteSession } from '../../lib/remoteDesktop/session';
import { RemoteFilePanel } from './RemoteFilePanel';
import { keyMessages, pointerPosition, wheelLines } from '../../lib/remoteDesktop/input';

const LOCAL_MAC = navigator.userAgent.includes('Mac');
const BUTTONS = ['left', 'middle', 'right', 'back', 'forward'] as const; // eslint-disable-line no-restricted-syntax -- literal tuple

const ERROR_KEYS: Record<string, TranslationKeys> = {
  wrong_password: 'remote_err_wrong_password',
  too_many_attempts: 'remote_err_too_many_attempts',
  busy: 'remote_err_busy',
  declined: 'remote_err_declined',
  host_unverified: 'remote_err_host_unverified',
  password_required: 'remote_err_password_required',
  clipboard_files_too_large: 'remote_err_clipboard_files',
  no_privacy_screen: 'remote_err_privacy',
  no_decoder: 'remote_err_no_decoder',
};
const ASK_PASSWORD = new Set(['wrong_password', 'password_required']);

const QUALITY: { id: string; label: TranslationKeys; maxEdge: number; bitrateKbps: number }[] = [
  { id: 'native', label: 'remote_quality_native', maxEdge: 0, bitrateKbps: 40_000 },
  { id: 'balanced', label: 'remote_quality_balanced', maxEdge: 1920, bitrateKbps: 15_000 },
  { id: 'saver', label: 'remote_quality_saver', maxEdge: 1280, bitrateKbps: 4_000 },
];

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
  const rootRef = useRef<HTMLDivElement>(null);
  const stageRef = useRef<HTMLDivElement>(null);
  const confirm = useConfirm();
  const [password, setPassword] = useState('');
  const [fullscreen, setFullscreen] = useState(false);
  const [captureFailed, setCaptureFailed] = useState(false);
  const [captured, setCaptured] = useState(false);
  const [showFiles, setShowFiles] = useState(false);

  useEffect(() => {
    const stage = stageRef.current;
    if (!stage) return;
    stage.appendChild(session.canvas);
    return () => {
      if (session.canvas.parentElement === stage) stage.removeChild(session.canvas);
    };
  }, [session]);

  useEffect(() => {
    if (isActive && state.status === 'connected') stageRef.current?.focus();
  }, [isActive, state.status]);

  useEffect(() => {
    const onChange = () => setFullscreen(document.fullscreenElement === rootRef.current);
    document.addEventListener('fullscreenchange', onChange);
    return () => document.removeEventListener('fullscreenchange', onChange);
  }, []);

  // Native listeners: React registers wheel as passive, and preventDefault is
  // needed to keep the page from scrolling or zooming.
  useEffect(() => {
    const stage = stageRef.current;
    if (!stage) return;
    const onWheel = (e: WheelEvent) => {
      e.preventDefault();
      session.send({
        t: 'scroll',
        dx: wheelLines(e.deltaX, e.deltaMode),
        dy: wheelLines(e.deltaY, e.deltaMode),
      });
    };
    stage.addEventListener('wheel', onWheel, { passive: false });
    return () => stage.removeEventListener('wheel', onWheel);
  }, [session]);

  useEffect(() => {
    const onChange = () => setCaptured(document.pointerLockElement === stageRef.current);
    document.addEventListener('pointerlockchange', onChange);
    return () => document.removeEventListener('pointerlockchange', onChange);
  }, []);

  const move = useCallback(
    (e: React.PointerEvent) => {
      const stage = stageRef.current;
      if (!stage) return;
      if (document.pointerLockElement === stage) {
        if (e.movementX !== 0 || e.movementY !== 0) {
          session.send({ t: 'mouse_delta', dx: e.movementX, dy: e.movementY });
        }
        return;
      }
      const at = pointerPosition(
        e.clientX,
        e.clientY,
        stage.getBoundingClientRect(),
        session.canvas,
      );
      if (at) session.send({ t: 'mouse_move', ...at });
    },
    [session],
  );

  const press = (e: React.PointerEvent, down: boolean) => {
    const button = BUTTONS[e.button];
    if (!button) return;
    e.preventDefault();
    if (down) {
      session.audio.resume();
      stageRef.current?.focus();
      // Keep receiving the drag, and its release, outside the picture.
      if (!captured) stageRef.current?.setPointerCapture(e.pointerId);
    }
    move(e);
    session.send({ t: 'mouse_button', button, down });
  };

  const key = (e: React.KeyboardEvent, down: boolean) => {
    e.preventDefault();
    e.stopPropagation();
    const messages = keyMessages(
      { code: e.code, down, metaKey: e.metaKey },
      LOCAL_MAC,
      state.remoteMac,
    );
    messages.forEach((message) => session.send(message));
  };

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

  const lock = async () => {
    if (state.remoteWindows) {
      // The dialog lives outside the element that is shown full screen.
      if (document.fullscreenElement) await document.exitFullscreen();
      const ok = await confirm({
        title: t('remote_lock'),
        message: t('remote_lock_confirm'),
        danger: true,
      });
      if (!ok) return;
    }
    session.send({ t: 'lock' });
  };

  const errorText = (code: string) => (ERROR_KEYS[code] ? t(ERROR_KEYS[code]) : code);
  const { stats, prefs } = state;
  const quality = QUALITY.find((q) => q.maxEdge === prefs.maxEdge) ?? QUALITY[0];
  const combos = SPECIAL_KEYS.flatMap((k) => {
    const codes = state.remoteMac ? k.mac : k.other;
    // Windows ignores this one when a program types it.
    if (state.remoteWindows && k.label === 'Ctrl+Alt+Del') return [];
    return codes ? [{ label: k.label, codes }] : [];
  });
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
              <option key={d.id} value={d.id}>
                {`${d.name} (${d.width}×${d.height})`}
              </option>
            ))}
          </select>
        )}
        <select
          aria-label={t('remote_quality')}
          value={quality.id}
          onChange={(e) => {
            const next = QUALITY.find((q) => q.id === e.target.value);
            if (next) session.setPrefs({ maxEdge: next.maxEdge, bitrateKbps: next.bitrateKbps });
          }}
        >
          {QUALITY.map((q) => (
            <option key={q.id} value={q.id}>
              {t(q.label)}
            </option>
          ))}
        </select>
        <select
          aria-label={t('remote_fps')}
          value={prefs.fps}
          onChange={(e) => session.setPrefs({ fps: Number(e.target.value) })}
        >
          {[30, 60, 120, 144].map((fps) => (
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
            `${session.canvas.width}×${session.canvas.height} · ${stats.fps} FPS · ${(
              stats.kbps / 1000
            ).toFixed(1)} Mbps${stats.rttMs === null ? '' : ` · ${Math.round(stats.rttMs)} ms`}`}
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
          onClick={() => setShowFiles(!showFiles)}
          aria-pressed={showFiles}
          title={t('remote_files')}
        >
          <FolderOpen size={14} />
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
        </div>
      )}
      {captureFailed && (
        <div className="remote-notice" role="status">
          {t('remote_game_mouse_failed')}
        </div>
      )}
      <div
        ref={stageRef}
        className="remote-stage"
        data-remote-input
        tabIndex={0}
        role="application"
        aria-label={tab.title}
        onPointerMove={move}
        onPointerDown={(e) => press(e, true)}
        onPointerUp={(e) => press(e, false)}
        onContextMenu={(e) => e.preventDefault()}
        onKeyDown={(e) => key(e, true)}
        onKeyUp={(e) => key(e, false)}
        onBlur={() => session.send({ t: 'release_all' })}
      />
      {showFiles && state.status === 'connected' && (
        <RemoteFilePanel tabId={tab.id} isActive={isActive} onClose={() => setShowFiles(false)} />
      )}
      {(ended || !state.hasPicture) && (
        <div className="remote-overlay">
          {!ended && (
            <span>
              {t(state.status === 'connected' ? 'remote_waiting_picture' : 'remote_connecting')}
            </span>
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
            </form>
          )}
        </div>
      )}
    </div>
  );
};
