import React, { useCallback, useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { Row, SectionTitle } from './SettingsControls';

interface Visit {
  id: string;
  name: string;
  watch: boolean;
  temporary: boolean;
  /** Seconds since 1970. */
  from: number;
  to: number | null;
}

const SHOWN = 10;

/** Who has been connected to this computer. */
export const RemoteLog: React.FC<{ guarded: boolean }> = ({ guarded }) => {
  const { t, i18n } = useTranslation();
  const [visits, setVisits] = useState<Visit[]>([]);
  const [all, setAll] = useState(false);
  const [refused, setRefused] = useState(false);

  const refresh = useCallback(() => {
    invoke<Visit[] | null>('remote_host_log').then((v) => setVisits(v ?? []), console.error);
  }, []);
  useEffect(() => {
    refresh();
    const off = listen('remote-host-changed', refresh);
    return () => {
      void off.then((unlisten) => unlisten());
    };
  }, [refresh]);

  if (visits.length === 0) return null;
  const time = new Intl.DateTimeFormat(i18n.language, { dateStyle: 'medium', timeStyle: 'short' });
  const describe = ({ watch, temporary, from, to }: Visit) =>
    [
      time.format(from * 1000),
      to !== null && t('remote_log_minutes', { count: Math.max(1, Math.round((to - from) / 60)) }),
      t(watch ? 'remote_log_watched' : 'remote_log_controlled'),
      temporary && t('remote_host_temporary'),
    ]
      .filter(Boolean)
      .join(' · ');
  const clear = () =>
    invoke('remote_host_log_clear').then(refresh, (e) =>
      setRefused(String(e) === 'being_controlled'),
    );
  return (
    <>
      <SectionTitle>{t('remote_log')}</SectionTitle>
      {visits.slice(0, all ? undefined : SHOWN).map((visit) => (
        <Row key={visit.id} label={visit.name} desc={describe(visit)}>
          {null}
        </Row>
      ))}
      <Row
        label={t('remote_log_count', { count: visits.length })}
        desc={t(refused ? 'remote_host_guarded' : 'remote_log_desc')}
      >
        {visits.length > SHOWN && !all && (
          <button type="button" className="btn" onClick={() => setAll(true)}>
            {t('remote_log_all')}
          </button>
        )}
        {!guarded && (
          <button type="button" className="btn" onClick={() => void clear()}>
            {t('remote_log_clear')}
          </button>
        )}
      </Row>
    </>
  );
};
