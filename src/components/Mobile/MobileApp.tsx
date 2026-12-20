import React, { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { Monitor, Settings as SettingsIcon, Star } from 'lucide-react';
import '../../styles/theme.css';
import '../../styles/global.css';
import '../../styles/mobile.css';
import i18n from '../../i18n';
import type { SessionConfig } from '../../types';
import { ConfirmDialog } from '../ConfirmDialog/ConfirmDialog';
import { useAppStore } from '../../stores/appStore';
import { useSettingsStore } from '../../stores/settingsStore';
import { LANG_MAP } from '../../hooks/useSettingsEffects';
import { MobileDevices } from './MobileDevices';
import { MobileSaved } from './MobileSaved';
import { MobileSession } from './MobileSession';
import { MobileSettings } from './MobileSettings';

type Tab = 'devices' | 'saved' | 'settings';
interface Open {
  sessionId: string;
  title: string;
}

/** The phone's whole app: lists of computers to connect to, and the session. */
export const MobileApp: React.FC = () => {
  const { t } = useTranslation();
  const [tab, setTab] = useState<Tab>('devices');
  const [open, setOpen] = useState<Open | null>(null);
  const setSessions = useAppStore((s) => s.setSessions);
  const load = useSettingsStore((s) => s.load);
  const { theme, language } = useSettingsStore((s) => s.settings);

  // Safe areas need `viewport-fit`, and the soft keyboard should shrink the page.
  useEffect(() => {
    const meta = document.querySelector('meta[name="viewport"]');
    meta?.setAttribute(
      'content',
      'width=device-width, initial-scale=1, maximum-scale=1, user-scalable=no, viewport-fit=cover, interactive-widget=resizes-content',
    );
  }, []);
  useEffect(() => {
    void load();
    invoke<SessionConfig[]>('get_sessions')
      .then(setSessions)
      .catch(() => {});
  }, [load, setSessions]);
  useEffect(() => {
    document.documentElement.setAttribute('data-theme', theme);
  }, [theme]);
  useEffect(() => {
    void i18n.changeLanguage(LANG_MAP[language] ?? 'en');
  }, [language]);

  if (open) {
    return (
      <>
        <MobileSession {...open} onExit={() => setOpen(null)} />
        <ConfirmDialog />
      </>
    );
  }
  const tabs: [Tab, React.ReactNode, string][] = [
    ['devices', <Monitor key="d" size={20} />, t('remote_devices_title')],
    ['saved', <Star key="s" size={20} />, t('remote_mobile_saved')],
    ['settings', <SettingsIcon key="c" size={20} />, t('remote_mobile_settings')],
  ];
  return (
    <div className="mob-app">
      <main className="mob-main">
        {tab === 'devices' && (
          <MobileDevices onOpen={(sessionId, title) => setOpen({ sessionId, title })} />
        )}
        {tab === 'saved' && (
          <MobileSaved onOpen={(sessionId, title) => setOpen({ sessionId, title })} />
        )}
        {tab === 'settings' && <MobileSettings />}
      </main>
      <nav className="mob-tabs">
        {tabs.map(([id, icon, label]) => (
          <button
            key={id}
            type="button"
            aria-current={tab === id ? 'page' : undefined}
            onClick={() => setTab(id)}
          >
            {icon}
            <span>{label}</span>
          </button>
        ))}
      </nav>
      <ConfirmDialog />
    </div>
  );
};
