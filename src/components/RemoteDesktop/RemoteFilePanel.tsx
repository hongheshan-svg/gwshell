import React, { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Channel, invoke } from '@tauri-apps/api/core';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { open, save } from '@tauri-apps/plugin-dialog';
import { ArrowUp, Download, File, Folder, FolderUp, RefreshCw, Upload, X } from 'lucide-react';
import { formatSize } from '../../lib/sftpUtils';

interface Entry {
  name: string;
  path: string;
  dir: boolean;
  size: number;
}

interface Listing {
  path: string;
  parent: string | null;
  entries: Entry[];
}

interface Transfer {
  id: string;
  name: string;
  upload: boolean;
  done: number;
  /** Unknown for uploads: the dialog only returns paths. */
  size: number | null;
  status: 'running' | 'finished' | 'failed';
  error?: string;
}

const baseName = (path: string) => path.split(/[\\/]/).pop() ?? path;

/** Browse the host's files and copy them either way. */
export const RemoteFilePanel: React.FC<{
  tabId: string;
  isActive: boolean;
  onClose: () => void;
}> = ({ tabId, isActive, onClose }) => {
  const { t } = useTranslation();
  const [listing, setListing] = useState<Listing | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [transfers, setTransfers] = useState<Transfer[]>([]);
  const request = useRef(0);
  const panelRef = useRef<HTMLElement>(null);

  const errorText = (e: string) => (e === 'files_disabled' ? t('remote_files_disabled') : e);

  const browse = useCallback(
    async (path: string | null) => {
      const turn = ++request.current;
      try {
        const next = await invoke<Listing>('remote_file_list', { tabId, path });
        if (turn !== request.current) return;
        setListing(next);
        setError(null);
      } catch (e) {
        if (turn === request.current) setError(String(e));
      }
    },
    [tabId],
  );

  useEffect(() => {
    void browse(null);
  }, [browse]);

  const run = useCallback(
    async (
      start: Pick<Transfer, 'name' | 'upload' | 'size'>,
      work: (id: string, progress: Channel<number>) => Promise<unknown>,
    ) => {
      const id = crypto.randomUUID();
      const patch = (change: Partial<Transfer>) =>
        setTransfers((all) => all.map((x) => (x.id === id ? { ...x, ...change } : x)));
      setTransfers((all) => [...all, { ...start, id, done: 0, status: 'running' }]);
      const progress = new Channel<number>();
      progress.onmessage = (done) => patch({ done });
      try {
        await work(id, progress);
        patch({ status: 'finished' });
      } catch (e) {
        patch({ status: 'failed', error: String(e) });
      }
    },
    [],
  );

  const directory = listing?.path;
  const upload = useCallback(
    async (paths: string[]) => {
      if (!directory) return;
      // One at a time: parallel uploads only compete with the video.
      for (const localPath of paths) {
        await run({ name: baseName(localPath), upload: true, size: null }, (id, progress) =>
          invoke('remote_file_upload', {
            tabId,
            transferId: id,
            localPath,
            remoteDir: directory,
            progress,
          }),
        );
      }
      void browse(directory);
    },
    [browse, directory, run, tabId],
  );

  useEffect(() => {
    if (!isActive) return;
    const off = getCurrentWebview().onDragDropEvent((event) => {
      if (event.payload.type !== 'drop') return;
      const rect = panelRef.current?.getBoundingClientRect();
      const { x, y } = event.payload.position.toLogical(window.devicePixelRatio);
      // The SFTP panel listens too, so only take what lands here.
      if (rect && x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom) {
        void upload(event.payload.paths);
      }
    });
    return () => {
      void off.then((unlisten) => unlisten());
    };
  }, [isActive, upload]);

  const pickUploads = async (folder: boolean) => {
    const picked = await open({ multiple: true, directory: folder });
    if (picked) await upload(picked);
  };

  const downloadFolder = async (entry: Entry) => {
    const localDir = await open({ directory: true });
    if (!localDir) return;
    await run({ name: entry.name, upload: false, size: null }, (id, progress) =>
      invoke('remote_dir_download', {
        tabId,
        transferId: id,
        remotePath: entry.path,
        name: entry.name,
        localDir,
        progress,
      }),
    );
  };

  const download = async (entry: Entry) => {
    const localPath = await save({ defaultPath: entry.name });
    if (!localPath) return;
    await run({ name: entry.name, upload: false, size: entry.size }, (id, progress) =>
      invoke('remote_file_download', {
        tabId,
        transferId: id,
        remotePath: entry.path,
        localPath,
        progress,
      }),
    );
  };

  return (
    <aside ref={panelRef} className="remote-files" aria-label={t('remote_files')}>
      <header>
        <button
          type="button"
          disabled={!listing?.parent}
          onClick={() => void browse(listing?.parent ?? null)}
          title={t('remote_files_up')}
        >
          <ArrowUp size={14} />
        </button>
        <button
          type="button"
          onClick={() => void browse(directory ?? null)}
          title={t('remote_files_refresh')}
        >
          <RefreshCw size={14} />
        </button>
        <button
          type="button"
          disabled={!listing}
          onClick={() => void pickUploads(false)}
          title={t('remote_files_upload')}
        >
          <Upload size={14} />
        </button>
        <button
          type="button"
          disabled={!listing}
          onClick={() => void pickUploads(true)}
          title={t('remote_files_upload_folder')}
        >
          <FolderUp size={14} />
        </button>
        <span title={directory}>{directory}</span>
        <button type="button" onClick={onClose} title={t('common.dismiss')}>
          <X size={14} />
        </button>
      </header>
      {error && (
        <p className="remote-files-error" role="alert">
          {errorText(error)}
        </p>
      )}
      <ul>
        {listing?.entries.map((entry) => (
          <li key={entry.path}>
            <button
              type="button"
              onClick={() => void (entry.dir ? browse(entry.path) : download(entry))}
            >
              {entry.dir ? <Folder size={14} /> : <File size={14} />}
              <span title={entry.name}>{entry.name}</span>
              {!entry.dir && <small>{formatSize(entry.size)}</small>}
              {!entry.dir && <Download size={12} aria-label={t('remote_files_download')} />}
            </button>
            {entry.dir && (
              <button
                type="button"
                onClick={() => void downloadFolder(entry)}
                title={t('remote_files_download')}
              >
                <Download size={12} />
              </button>
            )}
          </li>
        ))}
      </ul>
      {transfers.length > 0 && (
        <ul className="remote-transfers">
          {transfers.map((x) => (
            <li key={x.id}>
              {x.upload ? <Upload size={12} /> : <Download size={12} />}
              <span title={x.error ?? x.name}>{x.name}</span>
              <small>
                {x.status === 'running' &&
                  (x.size ? `${Math.floor((x.done / x.size) * 100)}%` : formatSize(x.done))}
                {x.status === 'finished' && t('remote_files_done')}
                {x.status === 'failed' && errorText(x.error ?? '')}
              </small>
              <button
                type="button"
                title={t('common.dismiss')}
                onClick={() => {
                  if (x.status === 'running') {
                    void invoke('remote_file_cancel', { transferId: x.id });
                  } else setTransfers((all) => all.filter((other) => other.id !== x.id));
                }}
              >
                <X size={12} />
              </button>
            </li>
          ))}
        </ul>
      )}
    </aside>
  );
};
