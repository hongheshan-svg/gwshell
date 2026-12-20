import React from 'react';
import { useTranslation } from 'react-i18next';
import { Monitor, Trash2 } from 'lucide-react';
import { useConfirm } from '../../hooks/useConfirm';
import { useAppStore } from '../../stores/appStore';
import { isMemberHost } from '../../lib/remoteDesktop/devices';

/** Saved remote desktop sessions. The devices of My devices have their own list. */
export const MobileSaved: React.FC<{ onOpen: (sessionId: string, title: string) => void }> = ({
  onOpen,
}) => {
  const { t } = useTranslation();
  const confirm = useConfirm();
  const sessions = useAppStore((s) => s.sessions);
  const removeSession = useAppStore((s) => s.removeSession);
  const saved = sessions.filter((s) => s.session_type === 'remotedesktop' && !isMemberHost(s.host));

  return (
    <section className="mob-section">
      <h1>{t('remote_mobile_saved')}</h1>
      {saved.length === 0 && <p className="mob-hint">{t('remote_mobile_saved_none')}</p>}
      <ul className="mob-list">
        {saved.map((session) => (
          <li key={session.id}>
            <button
              type="button"
              className="mob-row"
              onClick={() => onOpen(session.id, session.name)}
            >
              <Monitor size={22} />
              <span className="mob-row-text">
                <strong>{session.name}</strong>
                <small>{session.host}</small>
              </span>
            </button>
            <button
              type="button"
              className="mob-btn mob-icon"
              aria-label={t('remote_devices_remove')}
              onClick={() =>
                void confirm({
                  title: t('remote_devices_remove_title', { name: session.name }),
                  message: t('remote_mobile_saved_delete'),
                  danger: true,
                  confirmLabel: t('remote_devices_remove'),
                }).then((sure) => sure && removeSession(session.id))
              }
            >
              <Trash2 size={18} />
            </button>
          </li>
        ))}
      </ul>
    </section>
  );
};
