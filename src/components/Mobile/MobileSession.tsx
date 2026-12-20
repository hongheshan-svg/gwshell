import React, { useCallback, useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { useTranslation } from 'react-i18next';
import { RefreshCw } from 'lucide-react';
import type { TranslationKeys } from '../../i18n';
import {
  closeRemoteSession,
  remoteSession,
  type RemoteState,
} from '../../lib/remoteDesktop/session';
import type { RemoteMessage } from '../../lib/remoteDesktop/input';
import { prefsKey } from '../../lib/remoteDesktop/prefs';
import { readQuality } from '../../lib/remoteDesktop/mobile';
import {
  combo,
  consumeSticky,
  cycleSticky,
  NO_STICKY,
  textMessages,
  type InputIntent,
  type Modifier,
  type Sticky,
} from '../../lib/remoteDesktop/mobileKeys';
import { remoteErrorText } from '../../lib/remoteDesktop/errors';
import type { TouchMode } from '../../lib/remoteDesktop/touch';
import { MobileKeyboard } from './MobileKeyboard';
import { MobileStage } from './MobileStage';
import { MobileToolbar } from './MobileToolbar';

const WAITING: Partial<Record<RemoteState['status'], TranslationKeys>> = {
  asking: 'remote_asking',
  connected: 'remote_waiting_picture',
};
const ASK_PASSWORD = new Set(['wrong_password', 'password_required']);

/** The remote screen on a phone, with touch control and a toolbar. */
export const MobileSession: React.FC<{
  sessionId: string;
  title: string;
  onExit: () => void;
}> = ({ sessionId, title, onExit }) => {
  const { t } = useTranslation();
  const tabId = useRef(crypto.randomUUID()).current;
  const session = remoteSession(tabId, sessionId, () => {});
  const state = useSyncExternalStore(session.subscribe, session.snapshot);
  const [mode, setMode] = useState<TouchMode>('touchpad');
  const [folded, setFolded] = useState(false);
  const [keyboard, setKeyboard] = useState(false);
  const [sticky, setSticky] = useState<Sticky>(NO_STICKY);
  const [zoom, setZoom] = useState(1);
  const [resetZoom, setResetZoom] = useState(0);
  const [password, setPassword] = useState('');
  const stickyRef = useRef(sticky);
  stickyRef.current = sticky;

  // A first visit starts with the quality chosen in the settings.
  useEffect(() => {
    if (localStorage.getItem(prefsKey(sessionId)) === null) {
      session.setPrefs({ maxEdge: readQuality() });
    }
  }, [session, sessionId]);

  const setHeld = useCallback((next: Sticky) => {
    stickyRef.current = next;
    setSticky(next);
  }, []);
  const sendAll = useCallback(
    (messages: RemoteMessage[]) => messages.forEach(session.send),
    [session],
  );

  const onSticky = (mod: Modifier) => {
    const { sticky: next, messages } = cycleSticky(stickyRef.current, mod);
    setHeld(next);
    sendAll(messages);
  };
  const used = useCallback(() => {
    const { sticky: next, messages } = consumeSticky(stickyRef.current);
    if (messages.length === 0) return;
    setHeld(next);
    sendAll(messages);
  }, [sendAll, setHeld]);
  const tapKey = useCallback(
    (code: string) => {
      sendAll(combo([code]));
      used();
    },
    [sendAll, used],
  );
  const onIntent = useCallback(
    (intent: NonNullable<InputIntent>) => {
      if (intent.kind === 'key') tapKey(intent.code);
      else {
        sendAll(textMessages(intent.text, stickyRef.current));
        used();
      }
    },
    [sendAll, tapKey, used],
  );

  // Nothing stays held when the connection is gone.
  const connected = state.status === 'connected';
  useEffect(() => {
    if (!connected) {
      setHeld(NO_STICKY);
      setKeyboard(false);
    }
  }, [connected, setHeld]);

  const leave = () => {
    session.send({ t: 'release_all' });
    closeRemoteSession(tabId);
    onExit();
  };

  const ended = state.status === 'failed' || state.status === 'closed';
  const askPassword = ended && state.error !== null && ASK_PASSWORD.has(state.error);
  const errorText = (code: string) => remoteErrorText(t, code);

  return (
    <div className="mob-session" data-view-only={state.viewOnly ? '' : undefined}>
      <MobileStage
        canvas={session.picture.canvas}
        mode={mode}
        viewOnly={state.viewOnly || state.watching}
        send={session.send}
        onUsed={used}
        onRelease={() => setHeld(NO_STICKY)}
        onZoom={setZoom}
        resetZoom={resetZoom}
        onTouch={() => session.audio.resume()}
      />
      <MobileKeyboard open={keyboard} onIntent={onIntent} onClose={() => setKeyboard(false)} />
      {state.notice && connected && (
        <div className="mob-notice" role="status" onClick={() => session.dismissNotice()}>
          {errorText(state.notice)}
        </div>
      )}
      {state.stalled && connected && (
        <div className="mob-notice" role="status">
          {t('remote_stalled')}
        </div>
      )}
      {connected && (
        <MobileToolbar
          folded={folded}
          onFold={setFolded}
          mode={mode}
          onMode={setMode}
          keyboard={keyboard}
          onKeyboard={() => setKeyboard(!keyboard)}
          sticky={sticky}
          remoteMac={state.remoteMac}
          onSticky={onSticky}
          onKey={tapKey}
          onCombo={(codes) => {
            sendAll(combo(codes));
            used();
          }}
          sound={state.sound}
          onSound={() => {
            session.setSound(!state.sound);
            session.audio.resume();
          }}
          viewOnly={state.viewOnly}
          onViewOnly={() => session.setViewOnly(!state.viewOnly)}
          displays={state.displays.length}
          onDisplay={() => session.nextDisplay()}
          zoomed={zoom > 1}
          onResetZoom={() => setResetZoom(resetZoom + 1)}
          onDisconnect={leave}
        />
      )}
      {(ended || !state.hasPicture) && (
        <div className="mob-overlay">
          <form
            onSubmit={(e) => {
              e.preventDefault();
              if (!ended) session.cancel();
              else {
                void session.connect(password || undefined);
                setPassword('');
              }
            }}
          >
            <strong>{title}</strong>
            <span role="status">
              {ended
                ? state.error
                  ? errorText(state.error)
                  : t('remote_session_ended')
                : state.retry > 0 && state.status === 'connecting'
                  ? t('remote_reconnecting', { count: state.retry })
                  : t(WAITING[state.status] ?? 'remote_connecting')}
            </span>
            {askPassword && (
              <input
                className="mob-input"
                type="password"
                autoFocus
                value={password}
                placeholder={t('remote_password')}
                onChange={(e) => setPassword(e.target.value)}
              />
            )}
            {ended && (
              <button type="submit" className="mob-btn mob-primary">
                <RefreshCw size={16} /> {t('remote_reconnect')}
              </button>
            )}
            {ended && state.error === 'busy' && (
              <>
                <button type="button" className="mob-btn" onClick={() => void session.watch()}>
                  {t('remote_watch')}
                </button>
                <button type="button" className="mob-btn" onClick={() => void session.takeOver()}>
                  {t('remote_take_over')}
                </button>
              </>
            )}
            {!ended && (state.retry > 0 || state.status === 'asking') && (
              <button type="submit" className="mob-btn">
                {t('remote_cancel')}
              </button>
            )}
            <button type="button" className="mob-btn" onClick={leave}>
              {t('remote_mobile_back')}
            </button>
          </form>
        </div>
      )}
    </div>
  );
};
