import { useEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { useTranslation } from 'react-i18next';
import { useAppStore } from '../../stores/appStore';
import { useToastStore } from '../../stores/toastStore';
import type { SessionConfig } from '../../types';

interface Change {
  added: { name: string; by: string }[];
  removed: string[];
  left: boolean;
  /** Learned from another computer, not done by the user here. */
  sync: boolean;
}

/**
 * Keeps the saved devices of "My devices" in the asset list, and says
 * plainly when the list changed without the user doing it here.
 */
export function RemoteDevicesWatcher() {
  const { t } = useTranslation();
  useEffect(() => {
    const off = listen<Change | null>('remote-devices-changed', (event) => {
      // The saved sessions are made by the backend; the list is read again.
      invoke<SessionConfig[]>('get_sessions')
        .then((sessions) => useAppStore.getState().setSessions(sessions))
        .catch(() => undefined);
      const change = event.payload;
      if (!change?.sync) return;
      const { pushToast } = useToastStore.getState();
      if (change.left) {
        pushToast({
          kind: 'warning',
          title: t('remote_devices_toast_left'),
          message: t('remote_devices_toast_left_body'),
          durationMs: 0,
        });
        return;
      }
      for (const device of change.added) {
        pushToast({
          kind: 'warning',
          title: t('remote_devices_toast_added', { name: device.name }),
          message: device.by
            ? t('remote_devices_toast_added_by', { by: device.by })
            : t('remote_devices_toast_added_body'),
          durationMs: 0,
        });
      }
      for (const name of change.removed) {
        pushToast({ kind: 'info', title: t('remote_devices_toast_removed', { name }) });
      }
    });
    return () => {
      void off.then((unlisten) => unlisten());
    };
  }, [t]);
  return null;
}
