import React, { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Lock } from 'lucide-react';
import type { RemoteSession, RemoteState } from '../../lib/remoteDesktop/session';

/** Shown while the host's screen is locked. */
export const RemoteUnlockBar: React.FC<{ session: RemoteSession; state: RemoteState }> = ({
  session,
  state,
}) => {
  const { t } = useTranslation();
  const [password, setPassword] = useState('');
  const [remember, setRemember] = useState(false);
  const { unlocking, unlockSaved, unlockAuth, presence } = state;
  // The saved password is not offered while it cannot be confirmed.
  const savedUsable = unlockSaved && unlockAuth !== 'unavailable' && unlockAuth !== 'controlled';

  // Windows itself keeps programs of the user away from its sign-in screen.
  if (state.remoteWindows && !state.unattended) {
    return (
      <div className="remote-unlock" role="status">
        <Lock size={14} /> <span>{t('remote_locked_stuck')}</span>
      </div>
    );
  }
  return (
    <form
      className="remote-unlock"
      onSubmit={(e) => {
        e.preventDefault();
        void session.unlock(password, remember);
        setPassword('');
      }}
    >
      <Lock size={14} />
      <span role="status">
        {t(
          unlocking === 'working'
            ? 'remote_unlocking'
            : unlocking === 'failed'
              ? 'remote_unlock_failed'
              : unlockAuth === 'cancelled' || unlockAuth === 'failed' || unlockAuth === 'timeout'
                ? 'remote_unlock_not_confirmed'
                : unlockAuth
                  ? 'remote_unlock_cannot_confirm'
                  : 'remote_locked',
        )}
      </span>
      <input
        type="password"
        autoComplete="off"
        value={password}
        placeholder={t(savedUsable ? 'remote_unlock_saved' : 'remote_unlock_password')}
        aria-label={t('remote_unlock_password')}
        onChange={(e) => setPassword(e.target.value)}
      />
      <label title={t('remote_unlock_remember_hint')}>
        <input type="checkbox" checked={remember} onChange={(e) => setRemember(e.target.checked)} />
        {t('remote_unlock_remember')}
      </label>
      <button type="submit" disabled={unlocking === 'working' || (!password && !savedUsable)}>
        {t('remote_unlock')}
      </button>
      {unlockSaved && (
        <button type="button" onClick={() => void session.forgetUnlock()}>
          {t('remote_unlock_forget')}
        </button>
      )}
      {unlockSaved && presence.kind && (
        <label>
          <input
            type="checkbox"
            checked={presence.enabled}
            onChange={(e) => void session.setPresence(e.target.checked)}
          />
          {t(
            presence.kind === 'hello' ? 'remote_unlock_confirm_hello' : 'remote_unlock_confirm_mac',
          )}
        </label>
      )}
    </form>
  );
};
