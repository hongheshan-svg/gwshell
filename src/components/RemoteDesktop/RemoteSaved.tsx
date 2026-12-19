import React, { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import type { RemoteSession, RemoteState } from '../../lib/remoteDesktop/session';

const SHOWN_MS = 8000;

/** Says where a screenshot or recording went. */
export const RemoteSaved: React.FC<{
  session: RemoteSession;
  saved: NonNullable<RemoteState['saved']>;
}> = ({ session, saved }) => {
  const { t } = useTranslation();
  const [error, setError] = useState<string | null>(null);
  const { path } = saved;
  const problem = error ?? saved.error;

  useEffect(() => {
    if (problem !== null) return;
    const timer = setTimeout(() => session.dismissSaved(), SHOWN_MS);
    return () => clearTimeout(timer);
  }, [session, path, problem]);

  return (
    <div className="remote-notice" role="status">
      {problem === null
        ? t('remote_saved', { name: path.split(/[\\/]/).pop() })
        : t('remote_save_failed', { error: problem })}
      {path && (
        <button
          type="button"
          onClick={() => {
            invoke('remote_reveal', { path }).catch((e) => setError(String(e)));
          }}
        >
          {t('remote_files_reveal')}
        </button>
      )}
      <button type="button" onClick={() => session.dismissSaved()}>
        {t('common.dismiss')}
      </button>
    </div>
  );
};
