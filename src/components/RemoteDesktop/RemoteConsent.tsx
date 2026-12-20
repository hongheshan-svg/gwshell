import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import '../ConfirmDialog/confirm.css';

interface Request {
  id: number;
  name: string;
  temporary: boolean;
  watch: boolean;
  /** A computer asks to join My devices. */
  join?: boolean;
  /** One of the user's own devices, connecting without a password. */
  member?: boolean;
  /** Joining by account: the code that must be the same on both screens. */
  compare?: string;
  /** Milliseconds left to answer. */
  left: number;
}

/** Keeps a click or key meant for something else from letting a stranger in. */
const SETTLE_MS = 800;

/** Asks whether someone may control this computer. No answer means no. */
export function RemoteConsent() {
  const { t } = useTranslation();
  const [request, setRequest] = useState<Request | null>(null);
  const [seconds, setSeconds] = useState(0);
  const [ready, setReady] = useState(false);
  const id = request?.id;

  useEffect(() => {
    let latest = 0;
    const refresh = async () => {
      const turn = ++latest;
      const next = await invoke<Request | null>('remote_host_request').catch(() => null);
      if (turn === latest) setRequest(next ?? null);
    };
    void refresh();
    const off = listen('remote-host-changed', () => void refresh());
    return () => {
      latest = -1;
      void off.then((unlisten) => unlisten());
    };
  }, []);

  const left = request?.left ?? 0;
  useEffect(() => {
    if (id === undefined) return;
    const until = performance.now() + left;
    const count = () => setSeconds(Math.max(0, Math.ceil((until - performance.now()) / 1000)));
    count();
    setReady(false);
    const settle = setTimeout(() => setReady(true), SETTLE_MS);
    const timer = setInterval(count, 250);
    return () => {
      clearTimeout(settle);
      clearInterval(timer);
    };
  }, [id, left]);

  if (!request) return null;
  const answer = (accept: boolean) => {
    setRequest(null);
    void invoke('remote_host_answer', { id: request.id, accept });
  };
  return (
    <div className="confirm-overlay" role="presentation">
      <div
        className="confirm-dialog"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="remote-consent-title"
      >
        <div id="remote-consent-title" className="confirm-title">
          {t(
            request.join
              ? 'remote_consent_join_title'
              : request.watch
                ? 'remote_consent_watch_title'
                : 'remote_consent_title',
          )}
        </div>
        <div className="confirm-message">
          {t(
            request.join
              ? request.compare
                ? 'remote_consent_join_account'
                : 'remote_consent_join'
              : request.watch
                ? 'remote_consent_watch'
                : request.member
                  ? 'remote_consent_member'
                  : request.temporary
                    ? 'remote_consent_temporary'
                    : 'remote_consent_permanent',
            { name: request.name },
          )}
        </div>
        {request.join && request.compare && (
          <div className="confirm-message">
            <code style={{ fontSize: 22, userSelect: 'text' }}>{request.compare}</code>
          </div>
        )}
        <div className="confirm-actions">
          <button type="button" className="confirm-btn" onClick={() => answer(false)}>
            {t('remote_consent_decline', { count: seconds })}
          </button>
          <button
            type="button"
            className="confirm-btn confirm-btn--danger"
            disabled={!ready}
            onClick={() => answer(true)}
          >
            {t('remote_consent_accept')}
          </button>
        </div>
      </div>
    </div>
  );
}
