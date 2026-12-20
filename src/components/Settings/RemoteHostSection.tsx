import React, { useCallback, useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import type { TranslationKeys } from '../../i18n';
import { useConfirm } from '../../hooks/useConfirm';
import { RemoteDimRow } from './RemoteDimRow';
import { RemoteLog } from './RemoteLog';
import { Row, SectionTitle, Sel, Toggle } from './SettingsControls';

const SERVICE_ERRORS: Record<string, TranslationKeys> = {
  elevation_declined: 'remote_unattended_declined',
  service_setup_failed: 'remote_unattended_failed',
  password_looks_temporary: 'remote_host_password_digits',
  being_controlled: 'remote_host_guarded',
  code_needs_digits: 'remote_host_code_digits',
  code_too_simple: 'remote_host_code_simple',
};

const HIDE_KEY = 'gwshell-remote-hide-code';

interface HostStatus {
  enabled: boolean;
  code: string;
  password: string;
  sync_clipboard: boolean;
  allow_files: boolean;
  allow_shell: boolean;
  keep_awake: boolean;
  error: string | null;
  controller: string | null;
  permissions: { screen: boolean; input: boolean };
  supported: boolean;
  unattended: boolean;
  temporary: boolean;
  temporary_only: boolean;
  ask_first: boolean;
  quit_on_close: boolean;
  lock_app: boolean;
  idle_minutes: number;
  lock_at_end: boolean;
  wake_helper: boolean;
  nearby: boolean;
  /** Somebody controls this computer, so there is nothing to see or change. */
  guarded: boolean;
  temporary_password: string | null;
  service: {
    supported: boolean;
    installed: boolean;
    running: boolean;
    outdated: boolean;
    controlled: boolean;
  };
}

type HostOptions = Pick<
  HostStatus,
  | 'enabled'
  | 'sync_clipboard'
  | 'allow_files'
  | 'allow_shell'
  | 'keep_awake'
  | 'unattended'
  | 'temporary'
  | 'temporary_only'
  | 'ask_first'
  | 'quit_on_close'
  | 'lock_app'
  | 'idle_minutes'
  | 'lock_at_end'
  | 'wake_helper'
  | 'nearby'
>;
type Switch = Exclude<keyof HostOptions, 'idle_minutes'>;

interface Servers {
  relay: string;
  lookup: string;
  proxy: string;
  login: string;
}

const SERVICE_POLL_MS = 2000;
const IDLE_CHOICES = [0, 10, 30, 60, 120];

/** Both computers need the same servers here. */
const RemoteServers: React.FC = () => {
  const { t } = useTranslation();
  const [servers, setServers] = useState<Servers | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    invoke<Servers | null>('remote_servers')
      .then(setServers)
      .catch((e) => setMessage(String(e)));
  }, []);

  const save = async () => {
    setBusy(true);
    try {
      await invoke('remote_set_servers', { servers });
      setMessage(t('remote_servers_saved'));
    } catch (e) {
      const error = String(e);
      if (error === 'bad_server_address') setMessage(t('remote_servers_bad'));
      else if (error === 'bad_proxy_address') setMessage(t('remote_proxy_bad'));
      else if (error === 'being_controlled') setMessage(t('remote_host_guarded'));
      else setMessage(error);
    } finally {
      setBusy(false);
    }
  };

  if (!servers) return null;
  const field = (key: keyof Servers) => (
    <input
      className="settings-input"
      style={{ width: 260 }}
      placeholder={
        key === 'proxy'
          ? t('remote_proxy_none')
          : key === 'login'
            ? t('remote_servers_login_none')
            : t('remote_servers_public')
      }
      value={servers[key]}
      onChange={(e) => setServers({ ...servers, [key]: e.target.value })}
    />
  );
  return (
    <>
      <SectionTitle>{t('remote_servers_title')}</SectionTitle>
      <Row label={t('remote_servers_relay')} desc={t('remote_servers_relay_desc')}>
        {field('relay')}
      </Row>
      <Row label={t('remote_servers_lookup')} desc={t('remote_servers_lookup_desc')}>
        {field('lookup')}
      </Row>
      <Row label={t('remote_proxy')} desc={t('remote_proxy_desc')}>
        {field('proxy')}
      </Row>
      <Row label={t('remote_servers_login')} desc={t('remote_servers_login_desc')}>
        {field('login')}
      </Row>
      <Row label={t('remote_servers_apply')} desc={message ?? t('remote_servers_apply_desc')}>
        <button type="button" className="btn" disabled={busy} onClick={() => void save()}>
          {t('ssh_save')}
        </button>
      </Row>
    </>
  );
};

/** Without it, a restart leaves this computer out of reach. */
const AutostartRow: React.FC = () => {
  const { t } = useTranslation();
  const [on, setOn] = useState<boolean | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(() => {
    invoke<boolean>('autostart_enabled')
      .then(setOn)
      .catch((e) => setError(String(e)));
  }, []);
  useEffect(refresh, [refresh]);

  const change = async (wanted: boolean) => {
    setError(null);
    try {
      await invoke('autostart_set', { on: wanted });
    } catch (e) {
      setError(String(e));
    }
    refresh();
  };
  return (
    <Row label={t('remote_autostart')} desc={error ?? t('remote_autostart_desc')}>
      <Toggle value={on === true} onChange={(wanted) => void change(wanted)} />
    </Row>
  );
};

/** Lets other devices control this computer. Off until the user turns it on. */
export const RemoteHostSection: React.FC = () => {
  const { t } = useTranslation();
  const [status, setStatus] = useState<HostStatus | null>(null);
  const [password, setPassword] = useState('');
  const [ownCode, setOwnCode] = useState('');
  const [codeError, setCodeError] = useState<string | null>(null);
  const [reveal, setReveal] = useState(false);
  /** For showing this screen to others. */
  const [covered, setCovered] = useState(() => localStorage.getItem(HIDE_KEY) === '1');
  const cover = () => {
    localStorage.setItem(HIDE_KEY, covered ? '0' : '1');
    setCovered(!covered);
  };
  const confirm = useConfirm();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [vault, setVault] = useState(false);
  useEffect(() => {
    invoke<boolean>('vault_is_enabled').then(setVault, console.error);
  }, []);

  const refresh = useCallback(() => {
    invoke<HostStatus>('remote_host_status')
      .then(setStatus)
      .catch((e) => setError(String(e)));
  }, []);

  // The service has no way to tell this window that somebody came.
  const served = status?.service.running === true;
  useEffect(() => {
    if (!served) return;
    const timer = setInterval(refresh, SERVICE_POLL_MS);
    return () => clearInterval(timer);
  }, [served, refresh]);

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
      const code = String(e);
      setError(SERVICE_ERRORS[code] ? t(SERVICE_ERRORS[code]) : code);
    } finally {
      setBusy(false);
      refresh();
    }
  };

  const newDeviceCode = async () => {
    const sure = await confirm({
      title: t('remote_host_new_code_title'),
      message: t('remote_host_new_code_message'),
      confirmLabel: t('remote_host_code_renew'),
    });
    if (sure) await run(() => invoke('remote_host_new_device_code'));
  };

  /** Says what is wrong right there: the page is long. */
  const chooseCode = async () => {
    try {
      await invoke('remote_host_choose_code', { code: ownCode });
      setCodeError(null);
      setOwnCode('');
      refresh();
    } catch (e) {
      const code = String(e);
      setCodeError(SERVICE_ERRORS[code] ? t(SERVICE_ERRORS[code]) : code);
    }
  };

  if (!status) return error ? <div className="settings-desc">{error}</div> : null;

  const configure = (patch: Partial<HostOptions>, newPassword: string | null = null) => {
    const { enabled, sync_clipboard, allow_files, allow_shell, keep_awake, unattended } = status;
    const {
      temporary,
      temporary_only,
      ask_first,
      quit_on_close,
      lock_app,
      idle_minutes,
      lock_at_end,
      wake_helper,
      nearby,
    } = status;
    const options: HostOptions = {
      enabled,
      sync_clipboard,
      allow_files,
      allow_shell,
      keep_awake,
      unattended,
      temporary,
      temporary_only,
      ask_first,
      quit_on_close,
      lock_app,
      idle_minutes,
      lock_at_end,
      wake_helper,
      nearby,
      ...patch,
    };
    return run(() => invoke('remote_host_configure', { options, password: newPassword }));
  };
  const option = (name: Switch, label: TranslationKeys, desc: TranslationKeys) => (
    <Row label={t(label)} desc={t(desc)}>
      <Toggle
        value={status[name]}
        onChange={(on) => {
          if (!busy) void configure({ [name]: on });
        }}
      />
    </Row>
  );
  if (status.guarded) {
    return (
      <>
        <SectionTitle>{t('remote_host_title')}</SectionTitle>
        {status.service.controlled ? (
          <>
            <div className="settings-desc">{t('remote_host_guarded_service')}</div>
            {option('enabled', 'remote_host_enable', 'remote_host_enable_desc')}
          </>
        ) : (
          <div className="settings-desc">{t('remote_host_guarded')}</div>
        )}
        {error && <div className="settings-desc">{error}</div>}
        <RemoteLog guarded={status.guarded} />
      </>
    );
  }
  const missing = !status.permissions.screen || !status.permissions.input;

  return (
    <>
      <SectionTitle>{t('remote_host_title')}</SectionTitle>
      {!status.supported && <div className="settings-desc">{t('remote_host_unsupported')}</div>}
      {status.supported && (
        <>
          {option('enabled', 'remote_host_enable', 'remote_host_enable_desc')}
          <Row label={t('remote_code')}>
            <code style={{ fontSize: 16, userSelect: 'text' }}>
              {covered ? '••• ••• ••• •••' : status.code.replace(/(\d{3})(?=\d)/g, '$1 ')}
            </code>
            <button type="button" className="btn" style={{ marginLeft: 8 }} onClick={cover}>
              {t(covered ? 'remote_show' : 'remote_hide')}
            </button>
            <button
              type="button"
              className="btn"
              style={{ marginLeft: 8 }}
              disabled={busy}
              onClick={() => void newDeviceCode()}
            >
              {t('remote_host_code_renew')}
            </button>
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
                void configure({}, password);
                setPassword('');
              }}
            >
              {t('ssh_save')}
            </button>
          </Row>
          {!status.unattended && (
            <>
              {option('temporary', 'remote_host_temporary', 'remote_host_temporary_desc')}
              {status.temporary_password && (
                <Row label={t('remote_host_code')} desc={t('remote_host_code_desc')}>
                  <code style={{ fontSize: 16, userSelect: 'text' }}>
                    {covered ? '••••••••' : status.temporary_password}
                  </code>
                  <button
                    type="button"
                    className="btn"
                    style={{ marginLeft: 8 }}
                    disabled={busy}
                    onClick={() => void run(() => invoke('remote_host_renew_code'))}
                  >
                    {t('remote_host_code_renew')}
                  </button>
                </Row>
              )}
              {status.temporary && (
                <>
                  {status.temporary_password && (
                    <Row
                      label={t('remote_host_own_code')}
                      desc={codeError ?? t('remote_host_own_code_desc')}
                    >
                      <input
                        className="settings-input"
                        style={{ width: 120 }}
                        inputMode="numeric"
                        maxLength={8}
                        value={ownCode}
                        onChange={(e) => setOwnCode(e.target.value.replace(/\D/g, ''))}
                      />
                      <button
                        type="button"
                        className="btn"
                        style={{ marginLeft: 8 }}
                        disabled={busy || ownCode.length !== 8}
                        onClick={() => void chooseCode()}
                      >
                        {t('ssh_save')}
                      </button>
                    </Row>
                  )}
                  {option(
                    'temporary_only',
                    'remote_host_temporary_only',
                    'remote_host_temporary_only_desc',
                  )}
                </>
              )}
              {option('ask_first', 'remote_host_ask', 'remote_host_ask_desc')}
            </>
          )}
          {option('sync_clipboard', 'remote_host_clipboard', 'remote_host_clipboard_desc')}
          {option('allow_files', 'remote_host_files', 'remote_host_files_desc')}
          {option('allow_shell', 'remote_host_shell', 'remote_host_shell_desc')}
          {option('keep_awake', 'remote_host_awake', 'remote_host_awake_desc')}
          {option('lock_at_end', 'remote_host_lock_at_end', 'remote_host_lock_at_end_desc')}
          <RemoteDimRow />
          {option('nearby', 'remote_host_nearby', 'remote_host_nearby_desc')}
          {!status.unattended &&
            option('wake_helper', 'remote_host_wake_helper', 'remote_host_wake_helper_desc')}
          {!status.unattended && (
            <Row label={t('remote_host_idle')} desc={t('remote_host_idle_desc')}>
              <Sel
                value={String(status.idle_minutes)}
                options={IDLE_CHOICES.map((minutes) => ({
                  value: String(minutes),
                  label: minutes
                    ? t('remote_log_minutes', { count: minutes })
                    : t('remote_host_idle_never'),
                }))}
                onChange={(minutes) => {
                  if (!busy) void configure({ idle_minutes: Number(minutes) });
                }}
              />
            </Row>
          )}
          <AutostartRow />
          {!status.unattended &&
            option(
              'lock_app',
              'remote_host_lock_app',
              vault ? 'remote_host_lock_app_desc' : 'remote_host_lock_app_needs',
            )}
          {!status.unattended && (
            <Row label={t('remote_host_tray')} desc={t('remote_host_tray_desc')}>
              <Toggle
                value={!status.quit_on_close}
                onChange={(stay) => {
                  if (!busy) void configure({ quit_on_close: !stay });
                }}
              />
            </Row>
          )}
          {status.service.supported && (
            <Row label={t('remote_unattended')} desc={t('remote_unattended_desc')}>
              {status.service.installed && (status.service.outdated || !status.service.running) && (
                <button
                  type="button"
                  className="btn"
                  style={{ marginRight: 8 }}
                  disabled={busy}
                  onClick={() => void configure({})}
                >
                  {t('remote_unattended_repair')}
                </button>
              )}
              <Toggle
                value={status.unattended}
                onChange={(unattended) => {
                  if (!busy) void configure({ unattended });
                }}
              />
            </Row>
          )}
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
          {!error && status.nearby && status.enabled && <div>{t('remote_host_nearby_only')}</div>}
        </div>
      )}
      <RemoteLog guarded={status.guarded} />
      <RemoteServers />
    </>
  );
};
