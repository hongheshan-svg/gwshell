import React, { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { Row, Toggle } from './SettingsControls';
import { showDimRow, type DimStatus } from './remoteDim';

/** Windows only: also lower the backlight during the privacy screen. */
export const RemoteDimRow: React.FC = () => {
  const { t } = useTranslation();
  const [status, setStatus] = useState<DimStatus | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    invoke<DimStatus>('remote_dim_status')
      .then(setStatus)
      .catch(() => setStatus(null));
  }, []);

  if (!showDimRow(status) || !status) return null;
  return (
    <>
      <Row label={t('remote_host_dim')} desc={t('remote_host_dim_desc')}>
        <Toggle
          value={status.enabled}
          onChange={(on) => {
            invoke('remote_dim_set', { on })
              .then(() => {
                setStatus({ ...status, enabled: on });
                setError(null);
              })
              .catch((e) => setError(String(e)));
          }}
        />
      </Row>
      {error && <div className="settings-desc">{error}</div>}
    </>
  );
};
