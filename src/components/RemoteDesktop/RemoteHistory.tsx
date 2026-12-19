import React, { useSyncExternalStore } from 'react';
import { useTranslation } from 'react-i18next';
import { Download, FolderOpen, Upload } from 'lucide-react';
import { formatSize } from '../../lib/sftpUtils';
import type { History } from '../../lib/remoteDesktop/history';

/** What was sent and fetched before, also in earlier sessions. */
export const RemoteHistory: React.FC<{
  history: History;
  onReveal: (path: string) => void;
}> = ({ history, onReveal }) => {
  const { t, i18n } = useTranslation();
  const list = useSyncExternalStore(history.subscribe, history.snapshot);
  const time = new Intl.DateTimeFormat(i18n.language, { dateStyle: 'short', timeStyle: 'short' });
  if (list.length === 0) return <p className="remote-files-empty">{t('remote_history_empty')}</p>;
  return (
    <ul>
      {list.map((x) => (
        <li key={x.id}>
          {x.upload ? <Upload size={12} /> : <Download size={12} />}
          <span title={x.savedTo ?? x.name}>{x.name}</span>
          <small>{`${formatSize(x.size)} · ${time.format(x.at)}`}</small>
          {x.savedTo && (
            <button
              type="button"
              title={t('remote_files_reveal')}
              onClick={() => x.savedTo && onReveal(x.savedTo)}
            >
              <FolderOpen size={12} />
            </button>
          )}
        </li>
      ))}
      <li>
        <small>{t('remote_history_desc')}</small>
        <button type="button" onClick={() => history.clear()}>
          {t('remote_log_clear')}
        </button>
      </li>
    </ul>
  );
};
