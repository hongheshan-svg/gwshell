import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { open } from '@tauri-apps/plugin-dialog';
import { FolderUp, Mic, MonitorUp, Upload, X } from 'lucide-react';
import { useAppStore } from '../../stores/appStore';
import { useFileDrop } from '../../lib/remoteDesktop/drop';
import '../../styles/remote.css';

const SAID_MS = 4000;

interface Visitor {
  /** Who controls this computer. */
  name: string | null;
  watchers: string[];
  /** They have access to files, so we can send some. */
  files: boolean;
  /** Lock the app while they are here. */
  lock: boolean;
  /** Their microphone is on and played here. */
  mic: boolean;
}

/** Shown while somebody controls this computer: send them files, or stop it. */
export function RemoteVisitor() {
  const { t } = useTranslation();
  const [name, setName] = useState<string | null>(null);
  const [watchers, setWatchers] = useState<string[]>([]);
  const [files, setFiles] = useState(false);
  const [mic, setMic] = useState(false);
  const locked = useAppStore((s) => s.vaultLocked);
  const setLocked = useAppStore((s) => s.setVaultLocked);
  const [said, setSaid] = useState<string | null>(null);

  useEffect(() => {
    let latest = 0;
    let known: string | null = null;
    const refresh = async () => {
      const turn = ++latest;
      const next = await invoke<Visitor | null>('remote_host_controller').catch(() => null);
      if (turn !== latest) return;
      const arrived = next && next.name !== null && next.name !== known;
      known = next?.name ?? null;
      setName(known);
      setWatchers(next?.watchers ?? []);
      setFiles(next?.files === true);
      setMic(next?.mic === true);
      if (arrived) setSaid(null);
      // Once, so the user can unlock it for a visitor they trust.
      if (arrived && next.lock && (await invoke<boolean>('vault_is_enabled'))) setLocked(true);
    };
    void refresh();
    const off = listen('remote-host-changed', () => void refresh());
    return () => {
      latest = -1;
      void off.then((unlisten) => unlisten());
    };
  }, [setLocked]);

  useEffect(() => {
    if (said === null) return;
    const timer = setTimeout(() => setSaid(null), SAID_MS);
    return () => clearTimeout(timer);
  }, [said]);

  const send = async (pick: () => Promise<string[] | null>) => {
    try {
      const paths = await pick();
      if (!paths?.length) return;
      await invoke('remote_host_offer', { paths });
      setSaid(t('remote_visitor_sent', { count: paths.length }));
    } catch (error) {
      setSaid(String(error));
    }
  };
  const canSend = files && !locked;
  const pick = (directory: boolean) => send(() => open({ multiple: true, directory }));
  useFileDrop(canSend ? '.remote-visitor' : null, (paths) => {
    void send(() => Promise.resolve(paths));
  });

  if (name === null && watchers.length === 0) return null;
  const who =
    name === null
      ? t('remote_visitor_watched', { count: watchers.length, names: watchers.join(', ') })
      : watchers.length === 0
        ? t('remote_host_controlled_by', { name })
        : t('remote_visitor_both', { name, count: watchers.length });
  return (
    <div className="remote-visitor" role="status">
      <MonitorUp size={14} />
      <span title={watchers.join('\n')}>{said ?? who}</span>
      {mic && (
        <span className="remote-visitor-mic" title={t('remote_visitor_mic_title')}>
          <Mic size={14} />
          {t('remote_visitor_mic')}
        </span>
      )}
      {canSend && (
        <>
          <button type="button" title={t('remote_visitor_files')} onClick={() => void pick(false)}>
            <Upload size={14} />
          </button>
          <button type="button" title={t('remote_visitor_folders')} onClick={() => void pick(true)}>
            <FolderUp size={14} />
          </button>
        </>
      )}
      <button
        type="button"
        title={t('remote_host_disconnect')}
        onClick={() => void invoke('remote_host_disconnect')}
      >
        <X size={14} />
      </button>
    </div>
  );
}
