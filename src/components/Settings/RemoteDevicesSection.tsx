import React, { useCallback, useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { useConfirm } from '../../hooks/useConfirm';
import {
  addedBy,
  deviceErrorKey,
  groupPairing,
  pairingComplete,
  type Device,
} from '../../lib/remoteDesktop/devices';
import { Row, SectionTitle, Toggle } from './SettingsControls';

interface View {
  in_group: boolean;
  name: string;
  devices: Device[];
  pairing: { code: string; left: number } | null;
  allow: boolean;
  guarded: boolean;
  service: boolean;
  keys_kept: boolean;
}

/** The user's own computers: paired once, they control each other without a password. */
export const RemoteDevicesSection: React.FC = () => {
  const { t, i18n } = useTranslation();
  const confirm = useConfirm();
  const [view, setView] = useState<View | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [entered, setEntered] = useState('');
  /** When the code on show runs out, by this window's clock. */
  const [until, setUntil] = useState(0);
  const [now, setNow] = useState(() => Date.now());
  const [copied, setCopied] = useState(false);

  const refresh = useCallback(() => {
    invoke<View>('remote_devices')
      .then((next) => {
        setView(next);
        setUntil(next.pairing ? Date.now() + next.pairing.left * 1000 : 0);
      })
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

  const showing = view?.pairing != null;
  useEffect(() => {
    if (!showing) return;
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [showing]);
  // The code ran out, or was used: the backend says which.
  const left = Math.max(0, Math.ceil((until - now) / 1000));
  useEffect(() => {
    if (showing && left === 0) refresh();
  }, [showing, left, refresh]);

  const describe = (e: unknown) => {
    const text = String(e);
    const key = deviceErrorKey(text);
    return key ? t(key) : text;
  };
  const run = async (work: () => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    try {
      await work();
    } catch (e) {
      setError(describe(e));
    } finally {
      setBusy(false);
      refresh();
    }
  };

  if (!view) return error ? <div className="settings-desc">{error}</div> : null;
  if (view.guarded) {
    return (
      <>
        <SectionTitle>{t('remote_devices_title')}</SectionTitle>
        <div className="settings-desc">{t('remote_devices_guarded')}</div>
      </>
    );
  }

  const copy = async (code: string) => {
    try {
      await navigator.clipboard.writeText(code);
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    } catch (e) {
      setError(String(e));
    }
  };

  const remove = async (device: Device) => {
    const children = addedBy(view.devices, device.name);
    const message = [
      t('remote_devices_remove_body'),
      children.length
        ? t('remote_devices_remove_added', { names: children.map((d) => d.name).join(', ') })
        : '',
    ]
      .filter(Boolean)
      .join('\n\n');
    const sure = await confirm({
      title: t('remote_devices_remove_title', { name: device.name }),
      message,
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

  return (
    <>
      <SectionTitle>{t('remote_devices_title')}</SectionTitle>
      <div className="settings-desc">{t('remote_devices_intro')}</div>
      {view.service && <div className="settings-desc">{t('remote_devices_service')}</div>}
      {view.in_group ? (
        view.devices.map((device) => (
          <Row
            key={device.member}
            label={device.me ? `${device.name} · ${t('remote_devices_this')}` : device.name}
            desc={[
              device.added_by ? t('remote_devices_added_by', { name: device.added_by }) : '',
              device.last_seen
                ? t('remote_devices_seen', {
                    time: new Date(device.last_seen * 1000).toLocaleString(i18n.language),
                  })
                : '',
            ]
              .filter(Boolean)
              .join(' · ')}
          >
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => void (device.me ? leave() : remove(device))}
            >
              {t(device.me ? 'remote_devices_leave' : 'remote_devices_remove')}
            </button>
          </Row>
        ))
      ) : (
        <div className="settings-desc">{t('remote_devices_none')}</div>
      )}
      {view.in_group && (
        <Row label={t('remote_devices_allow')} desc={t('remote_devices_allow_desc')}>
          <Toggle
            value={view.allow}
            onChange={(allow) => {
              if (!busy) void run(() => invoke('remote_devices_allow', { allow }));
            }}
          />
        </Row>
      )}
      {view.in_group && (
        <Row label={t('remote_devices_sync')}>
          <button
            type="button"
            className="btn"
            disabled={busy}
            onClick={() => void run(() => invoke('remote_devices_sync'))}
          >
            {t('remote_devices_sync')}
          </button>
        </Row>
      )}
      {view.pairing ? (
        <Row label={t('remote_devices_code')} desc={t('remote_devices_code_left', { count: left })}>
          <code style={{ fontSize: 16, userSelect: 'text' }}>{view.pairing.code}</code>
          <button
            type="button"
            className="btn"
            style={{ marginLeft: 8 }}
            onClick={() => void copy(view.pairing?.code ?? '')}
          >
            {t(copied ? 'remote_devices_copied' : 'remote_devices_copy')}
          </button>
          <button
            type="button"
            className="btn"
            style={{ marginLeft: 8 }}
            disabled={busy}
            onClick={() => void run(() => invoke('remote_devices_pairing_stop'))}
          >
            {t('remote_devices_cancel')}
          </button>
        </Row>
      ) : (
        <Row label={t('remote_devices_add')} desc={t('remote_devices_add_desc')}>
          <button
            type="button"
            className="btn"
            disabled={busy}
            onClick={() => void run(() => invoke('remote_devices_pairing_start'))}
          >
            {t('remote_devices_show_code')}
          </button>
        </Row>
      )}
      {!view.in_group && (
        <Row label={t('remote_devices_enter')} desc={t('remote_devices_enter_desc')}>
          <input
            className="settings-input"
            style={{ width: 220 }}
            inputMode="numeric"
            placeholder="0000 0000 0000 0000 0000"
            value={entered}
            onChange={(e) => setEntered(e.target.value)}
            // Not while typing: rewriting the text loses fast keys and the caret.
            onBlur={() => setEntered(groupPairing(entered))}
          />
          <button
            type="button"
            className="btn"
            style={{ marginLeft: 8 }}
            disabled={busy || !pairingComplete(entered)}
            onClick={() =>
              void run(async () => {
                await invoke('remote_devices_pair', { code: entered });
                setEntered('');
              })
            }
          >
            {t('remote_devices_join')}
          </button>
        </Row>
      )}
      {error && (
        <div className="settings-desc" role="alert">
          {error}
        </div>
      )}
    </>
  );
};
