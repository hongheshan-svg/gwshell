import React, { useCallback, useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { Row, SectionTitle, Toggle } from './SettingsControls';

interface HostStatus {
  enabled: boolean;
  code: string;
  password: string;
  sync_clipboard: boolean;
  allow_files: boolean;
  error: string | null;
  controller: string | null;
  permissions: { screen: boolean; input: boolean };
  supported: boolean;
}

/** Lets other devices control this computer. Off until the user turns it on. */
export const RemoteHostSection: React.FC = () => {
  const { t } = useTranslation();
  const [status, setStatus] = useState<HostStatus | null>(null);
  const [password, setPassword] = useState('');
  const [reveal, setReveal] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(() => {
    invoke<HostStatus>('remote_host_status')
      .then(setStatus)
      .catch((e) => setError(String(e)));
  }, []);

  useEffect(() => {
    refresh();
    const off = listen('remote-host-changed', refresh);
    return () => {
      void off.then((unlisten) => unlisten());
    };
  }, [refresh]);

  const run = async (work: () => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    try {
      await work();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
      refresh();
    }
  };

  if (!status) return error ? <div className="settings-desc">{error}</div> : null;

  const configure = (
    patch: Partial<{
      enabled: boolean;
      password: string;
      syncClipboard: boolean;
      allowFiles: boolean;
    }>,
  ) =>
    run(() =>
      invoke('remote_host_configure', {
        enabled: status.enabled,
        password: null,
        syncClipboard: status.sync_clipboard,
        allowFiles: status.allow_files,
        ...patch,
      }),
    );
  const missing = !status.permissions.screen || !status.permissions.input;

  return (
    <>
      <SectionTitle>{t('remote_host_title')}</SectionTitle>
      {!status.supported && <div className="settings-desc">{t('remote_host_unsupported')}</div>}
      {status.supported && (
        <>
          <Row label={t('remote_host_enable')} desc={t('remote_host_enable_desc')}>
            <Toggle
              value={status.enabled}
              onChange={(enabled) => {
                if (!busy) void configure({ enabled });
              }}
            />
          </Row>
          <Row label={t('remote_code')}>
            <code style={{ fontSize: 16, userSelect: 'text' }}>
              {status.code.replace(/(\d{3})(?=\d)/g, '$1 ')}
            </code>
          </Row>
          <Row label={t('remote_password')} desc={t('remote_host_password_desc')}>
            <code style={{ userSelect: 'text' }}>{reveal ? status.password : '••••••••'}</code>
            <button
              type="button"
              className="btn"
              style={{ marginLeft: 8 }}
              onClick={() => setReveal(!reveal)}
            >
              {t(reveal ? 'remote_hide' : 'remote_show')}
            </button>
          </Row>
          <Row label={t('remote_host_new_password')}>
            <input
              className="settings-input"
              type="password"
              style={{ width: 180 }}
              value={password}
              onChange={(e) => setPassword(e.target.value)}
            />
            <button
              type="button"
              className="btn"
              style={{ marginLeft: 8 }}
              disabled={busy || [...password].length < 8}
              onClick={() => {
                void configure({ password });
                setPassword('');
              }}
            >
              {t('ssh_save')}
            </button>
          </Row>
          <Row label={t('remote_host_clipboard')} desc={t('remote_host_clipboard_desc')}>
            <Toggle
              value={status.sync_clipboard}
              onChange={(syncClipboard) => {
                if (!busy) void configure({ syncClipboard });
              }}
            />
          </Row>
          <Row label={t('remote_host_files')} desc={t('remote_host_files_desc')}>
            <Toggle
              value={status.allow_files}
              onChange={(allowFiles) => {
                if (!busy) void configure({ allowFiles });
              }}
            />
          </Row>
          {missing && (
            <Row label={t('remote_host_permissions')} desc={t('remote_host_permissions_desc')}>
              <button
                type="button"
                className="btn"
                disabled={busy}
                onClick={() => void run(() => invoke('remote_host_request_permissions'))}
              >
                {t('remote_host_grant')}
              </button>
            </Row>
          )}
          {status.controller && (
            <Row label={t('remote_host_controlled_by', { name: status.controller })}>
              <button
                type="button"
                className="btn"
                onClick={() => void run(() => invoke('remote_host_disconnect'))}
              >
                {t('remote_host_disconnect')}
              </button>
            </Row>
          )}
        </>
      )}
      {(error ?? status.error) && (
        <div className="settings-desc" role="alert">
          {error ?? status.error}
        </div>
      )}
    </>
  );
};
