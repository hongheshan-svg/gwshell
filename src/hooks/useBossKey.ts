import { useEffect } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { hushAll } from '../lib/remoteDesktop/audio';
import { useSettingsStore } from '../stores/settingsStore';
import { useToastStore } from '../stores/toastStore';

/** Keeps the key that hides every window in line with the settings. */
export function useBossKey() {
  const { t } = useTranslation();
  const key = useSettingsStore((s) => (s.settings.bossKeyEnabled ? s.settings.bossKey : null));

  useEffect(() => {
    invoke('boss_key_set', { key }).catch((e) =>
      useToastStore
        .getState()
        .pushToast({ kind: 'warning', title: t('settings_boss_failed', { error: String(e) }) }),
    );
  }, [key, t]);

  useEffect(() => {
    const hidden = listen('app-hidden', () => hushAll(true));
    // However the window came back.
    const back = () => hushAll(false);
    window.addEventListener('focus', back);
    return () => {
      window.removeEventListener('focus', back);
      void hidden.then((off) => off());
    };
  }, []);
}
