import React from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { open } from '@tauri-apps/plugin-dialog';
import { Download } from 'lucide-react';
import type { Offered, RemoteSession } from '../../lib/remoteDesktop/session';
import { freeName } from '../../lib/remoteDesktop/transfers';

const SHOWN = 3;

/** Files the host's user wants us to have. Nothing is fetched unasked. */
export const RemoteOffers: React.FC<{
  session: RemoteSession;
  offers: Offered[];
  onSaving: () => void;
}> = ({ session, offers, onSaving }) => {
  const { t } = useTranslation();
  const { transfers } = session;

  const save = async () => {
    const parent = await open({ directory: true });
    if (!parent) return;
    session.dismissOffers();
    onSaving();
    // Waiting downloads have no file yet that would show their name is taken.
    const taken = transfers.snapshot().flatMap((x) => (x.status === 'finished' ? [] : [x.name]));
    for (const { name: wanted, path: remotePath, dir } of offers) {
      const name = freeName(wanted, taken);
      taken.push(name);
      try {
        if (dir) {
          const into = await invoke<string>('remote_local_dir', { parent, name });
          transfers.add(name, { kind: 'download_dir', remotePath, into });
        } else {
          const localPath = await invoke<string>('remote_local_file', { parent, name });
          transfers.add(name, { kind: 'download', remotePath, localPath });
        }
      } catch (error) {
        session.report(`${name}: ${String(error)}`);
      }
    }
  };

  const names = offers.slice(0, SHOWN).map((o) => o.name);
  return (
    <div className="remote-unlock" role="status">
      <Download size={14} />
      <span title={offers.map((o) => o.name).join('\n')}>
        {t('remote_offer', { count: offers.length, names: names.join(', ') })}
        {offers.length > SHOWN && '…'}
      </span>
      <button type="button" onClick={() => void save()}>
        {t('remote_offer_save')}
      </button>
      <button type="button" onClick={() => session.dismissOffers()}>
        {t('remote_offer_ignore')}
      </button>
    </div>
  );
};
