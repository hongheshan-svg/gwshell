import React, { useCallback, useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { Monitor, RefreshCw } from 'lucide-react';
import { useConfirm } from '../../hooks/useConfirm';
import { useAppStore } from '../../stores/appStore';
import { isDirectAddress } from '../../lib/remoteDesktop/prefs';
import type { SessionConfig } from '../../types';
import {
  addedBy,
  deviceErrorKey,
  groupPairing,
  pairingComplete,
  type Device,
} from '../../lib/remoteDesktop/devices';

interface View {
  in_group: boolean;
  devices: Device[];
}

/** The id the backend gives the saved session of a device of My devices. */
const deviceSession = (device: Device) => `device-${device.member}`;

/** My devices, joining them with a pairing code, and connecting by device code. */
export const MobileDevices: React.FC<{ onOpen: (sessionId: string, title: string) => void }> = ({
  onOpen,
}) => {
  const { t } = useTranslation();
  const confirm = useConfirm();
  const addSession = useAppStore((s) => s.addSession);
  const [view, setView] = useState<View | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [pairing, setPairing] = useState('');
  const [code, setCode] = useState('');
  const [address, setAddress] = useState('');
  const [password, setPassword] = useState('');

  const refresh = useCallback(() => {
    invoke<View>('remote_devices')
      .then(setView)
      .catch((e) => setError(String(e)));
  }, []);
  useEffect(() => {
    refresh();
    const offs = ['remote-devices-changed', 'remote-host-changed'].map((name) =>
      listen(name, refresh),
    );
    return () => {
      for (const off of offs) void off.then((unlisten) => unlisten());
    };
  }, [refresh]);

  const run = async (work: () => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    try {
      await work();
    } catch (e) {
      const key = deviceErrorKey(String(e));
      setError(key ? t(key) : String(e));
    } finally {
      setBusy(false);
      refresh();
    }
  };

  const remove = async (device: Device) => {
    const children = addedBy(view?.devices ?? [], device.name);
    const sure = await confirm({
      title: t('remote_devices_remove_title', { name: device.name }),
      message: [
        t('remote_devices_remove_body'),
        children.length
          ? t('remote_devices_remove_added', { names: children.map((d) => d.name).join(', ') })
          : '',
      ]
        .filter(Boolean)
        .join('\n\n'),
      danger: true,
      confirmLabel: t('remote_devices_remove'),
    });
    if (sure) await run(() => invoke('remote_devices_remove', { member: device.member }));
  };

  const leave = async () => {
    const sure = await confirm({
      title: t('remote_devices_leave'),
      message: t('remote_devices_leave_body'),
      danger: true,
      confirmLabel: t('remote_devices_leave'),
    });
    if (sure) await run(() => invoke('remote_devices_leave'));
  };

  const digits = code.replace(/\D/g, '');
  const addressValid = !address.trim() || isDirectAddress(address);
  const connect = () => {
    // Saved like on the computer: it is a normal remote desktop session.
    const config: SessionConfig = {
      id: crypto.randomUUID(),
      name: digits,
      session_type: 'remotedesktop',
      auth_method: 'password',
      host: digits,
      direct_address: address.trim() || undefined,
      password: password || undefined,
      created_at: new Date().toISOString().slice(0, 10),
    };
    addSession(config);
    setPassword('');
    onOpen(config.id, config.name);
  };

  return (
    <section className="mob-section">
      <h1>{t('remote_devices_title')}</h1>
      {view?.in_group ? (
        <ul className="mob-list">
          {view.devices
            .filter((device) => !device.me)
            .map((device) => (
              <li key={device.member}>
                <button
                  type="button"
                  className="mob-row"
                  onClick={() => onOpen(deviceSession(device), device.name)}
                >
                  <Monitor size={22} />
                  <span className="mob-row-text">
                    <strong>{device.name}</strong>
                    {device.last_seen !== null && (
                      <small>
                        {t('remote_devices_seen', {
                          time: new Date(device.last_seen * 1000).toLocaleString(),
                        })}
                      </small>
                    )}
                  </span>
                </button>
                <button
                  type="button"
                  className="mob-btn"
                  disabled={busy}
                  onClick={() => void remove(device)}
                >
                  {t('remote_devices_remove')}
                </button>
              </li>
            ))}
        </ul>
      ) : (
        <p className="mob-hint">{t('remote_mobile_devices_none')}</p>
      )}
      <div className="mob-actions">
        <button type="button" className="mob-btn" disabled={busy} onClick={refresh}>
          <RefreshCw size={16} /> {t('remote_devices_sync')}
        </button>
        {view?.in_group && (
          <button type="button" className="mob-btn" disabled={busy} onClick={() => void leave()}>
            {t('remote_devices_leave')}
          </button>
        )}
      </div>

      {view && !view.in_group && (
        <form
          className="mob-card"
          onSubmit={(e) => {
            e.preventDefault();
            void run(async () => {
              await invoke('remote_devices_pair', { code: pairing });
              setPairing('');
            });
          }}
        >
          <h2>{t('remote_devices_enter')}</h2>
          <p className="mob-hint">{t('remote_mobile_join_desc')}</p>
          <input
            className="mob-input"
            inputMode="numeric"
            autoComplete="off"
            placeholder="0000 0000 0000 0000 0000"
            aria-label={t('remote_devices_code')}
            value={pairing}
            onChange={(e) => setPairing(e.target.value)}
            onBlur={() => setPairing(groupPairing(pairing))}
          />
          <button
            type="submit"
            className="mob-btn mob-primary"
            disabled={busy || !pairingComplete(pairing)}
          >
            {t('remote_devices_join')}
          </button>
        </form>
      )}

      <form
        className="mob-card"
        onSubmit={(e) => {
          e.preventDefault();
          connect();
        }}
      >
        <h2>{t('remote_mobile_by_code')}</h2>
        <input
          className="mob-input"
          inputMode="numeric"
          autoComplete="off"
          placeholder={t('remote_code')}
          aria-label={t('remote_code')}
          value={code}
          onChange={(e) => setCode(e.target.value)}
        />
        <input
          className="mob-input"
          type="password"
          autoComplete="off"
          placeholder={t('remote_password')}
          aria-label={t('remote_password')}
          value={password}
          onChange={(e) => setPassword(e.target.value)}
        />
        <input
          className="mob-input"
          autoComplete="off"
          autoCapitalize="none"
          placeholder={t('remote_address')}
          aria-label={t('remote_address')}
          value={address}
          onChange={(e) => setAddress(e.target.value)}
        />
        {!addressValid && <span className="mob-error">{t('remote_address_invalid')}</span>}
        {code !== '' && digits.length !== 12 && (
          <span className="mob-error">{t('remote_code_invalid')}</span>
        )}
        <button
          type="submit"
          className="mob-btn mob-primary"
          disabled={digits.length !== 12 || password === '' || !addressValid}
        >
          {t('remote_reconnect')}
        </button>
      </form>
      {error && (
        <p className="mob-error" role="alert">
          {error}
        </p>
      )}
    </section>
  );
};
