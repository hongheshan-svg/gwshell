import React, { useCallback, useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { open, save } from '@tauri-apps/plugin-dialog';
import {
  ArrowUp,
  Download,
  File,
  Folder,
  FolderOpen,
  FolderPlus,
  FolderUp,
  History,
  Pause,
  Pencil,
  Play,
  RefreshCw,
  Trash2,
  Upload,
  X,
} from 'lucide-react';
import { formatSize } from '../../lib/sftpUtils';
import type { RemoteSession } from '../../lib/remoteDesktop/session';
import { RemoteHistory } from './RemoteHistory';
import { freeName, type Conflict, type Transfer } from '../../lib/remoteDesktop/transfers';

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

const baseName = (path: string) => path.split(/[\\/]/).pop() ?? path;

/** Browse the host's files and copy them either way. */
export const RemoteFilePanel: React.FC<{
  session: RemoteSession;
  tabId: string;
  /** Files from a drag, to go into the folder shown. */
  dropped: string[];
  onDropTaken: () => void;
  /** Asks first; resolves to whether the user agreed. */
  ask: (title: string, message: string) => Promise<boolean>;
  onClose: () => void;
}> = ({ session, tabId, dropped, onDropTaken, ask, onClose }) => {
  const { t } = useTranslation();
  const { transfers } = session;
  const list = useSyncExternalStore(transfers.subscribe, transfers.snapshot);
  const [listing, setListing] = useState<Listing | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [past, setPast] = useState(false);
  const [renaming, setRenaming] = useState<{ path: string; name: string } | null>(null);
  /** Local paths waiting for an answer, as some names are taken. */
  const [pending, setPending] = useState<{
    into: Listing;
    paths: string[];
    taken: string[];
  } | null>(null);
  const request = useRef(0);

  const errorText = (e: string) => {
    if (e === 'files_disabled') return t('remote_files_disabled');
    if (e === 'name_taken') return t('remote_files_taken');
    return e;
  };

  const browse = useCallback(
    async (path: string | null) => {
      const turn = ++request.current;
      try {
        const next = await invoke<Listing>('remote_file_list', { tabId, path });
        if (turn !== request.current) return null;
        setListing(next);
        setError(null);
        return next;
      } catch (e) {
        if (turn === request.current) setError(String(e));
        return null;
      }
    },
    [tabId],
  );

  useEffect(() => {
    void browse(session.lastFolder);
  }, [browse, session]);

  const directory = listing?.path;
  useEffect(() => {
    if (directory) session.lastFolder = directory;
  }, [directory, session]);

  const count = (...of: Transfer['status'][]) => list.filter((x) => of.includes(x.status)).length;
  const active = count('waiting', 'running');
  const stopped = count('paused', 'failed');
  const finished = count('finished');
  const uploaded = list.filter((x) => x.upload && x.status === 'finished').length;
  useEffect(() => {
    if (uploaded > 0) void browse(session.lastFolder);
  }, [uploaded, browse, session]);

  const enqueue = (into: Listing, paths: string[], conflict: Conflict) => {
    const names = new Set(into.entries.map((e) => e.name));
    for (const localPath of paths) {
      const original = baseName(localPath);
      const name = conflict === 'keep_both' ? freeName(original, names) : original;
      if (conflict === 'skip' && freeName(original, names) !== original) continue;
      names.add(name);
      transfers.add(name, { kind: 'upload', localPath, remoteDir: into.path, conflict });
    }
  };

  const upload = async (paths: string[]) => {
    // Names may have been taken since the folder was shown.
    const into = directory ? await browse(directory) : null;
    if (!into) return;
    const names = into.entries.map((e) => e.name);
    const taken = paths.map(baseName).filter((name) => freeName(name, names) !== name);
    if (taken.length > 0) setPending({ into, paths, taken });
    else enqueue(into, paths, 'keep_both');
  };
  const uploadRef = useRef(upload);
  useEffect(() => {
    uploadRef.current = upload;
  });

  useEffect(() => {
    if (dropped.length === 0 || !directory) return;
    onDropTaken();
    void uploadRef.current(dropped);
  }, [dropped, directory, onDropTaken]);

  const pickUploads = async (folder: boolean) => {
    const picked = await open({ multiple: true, directory: folder });
    if (picked) await uploadRef.current(picked);
  };

  /** Run a change on the host, then show the result. */
  const change = async (work: () => Promise<unknown>) => {
    try {
      await work();
      await browse(directory ?? null);
    } catch (e) {
      setError(String(e));
    }
  };

  const download = (entry: Entry) =>
    change(async () => {
      if (entry.dir) {
        const parent = await open({ directory: true });
        if (!parent) return;
        const into = await invoke<string>('remote_local_dir', { parent, name: entry.name });
        transfers.add(entry.name, { kind: 'download_dir', remotePath: entry.path, into });
      } else {
        const localPath = await save({ defaultPath: entry.name });
        if (!localPath) return;
        transfers.add(entry.name, { kind: 'download', remotePath: entry.path, localPath });
      }
    });

  const newFolder = () =>
    change(async () => {
      const name = t('remote_files_new_folder_name');
      const path = await invoke<string>('remote_file_make_dir', {
        tabId,
        remoteDir: directory,
        name,
      });
      setRenaming({ path, name: baseName(path) });
    });

  const finishRename = (entry: Entry) => {
    const name = renaming?.name.trim() ?? '';
    setRenaming(null);
    if (name && name !== entry.name) {
      void change(() => invoke('remote_file_rename', { tabId, path: entry.path, name }));
    }
  };

  const remove = async (entry: Entry) => {
    const message = t('remote_files_delete_confirm', { name: entry.name });
    if (!(await ask(t('remote_files_delete'), message))) return;
    await change(() => invoke('remote_file_delete', { tabId, path: entry.path }));
  };

  const reveal = (path: string) =>
    void invoke('remote_reveal', { path }).catch((e) => setError(String(e)));

  const stateText = (x: Transfer) => {
    if (x.status === 'finished') return t('remote_files_done');
    if (x.status === 'failed') return errorText(x.error ?? '');
    const part = x.total ? `${Math.floor((x.done / x.total) * 100)}%` : formatSize(x.done);
    if (x.status === 'paused') return `${t('remote_files_paused')} ${part}`;
    if (x.status === 'waiting') return t('remote_files_waiting');
    const left = x.total && x.speed > 0 ? Math.ceil((x.total - x.done) / x.speed) : null;
    const time =
      left === null ? '' : ` · ${left >= 60 ? `${Math.ceil(left / 60)} min` : `${left} s`}`;
    return `${part} · ${formatSize(x.speed)}/s${time}`;
  };
  const answer = (conflict: Conflict) => {
    if (pending) enqueue(pending.into, pending.paths, conflict);
    setPending(null);
  };

  return (
    <aside className="remote-files" aria-label={t('remote_files')}>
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
        <button
          type="button"
          disabled={!listing}
          onClick={() => void newFolder()}
          title={t('remote_files_new_folder')}
        >
          <FolderPlus size={14} />
        </button>
        <span title={directory}>{directory}</span>
        <button
          type="button"
          aria-pressed={past}
          onClick={() => setPast(!past)}
          title={t('remote_history')}
        >
          <History size={14} />
        </button>
        <button type="button" onClick={onClose} title={t('common.dismiss')}>
          <X size={14} />
        </button>
      </header>
      {error && (
        <p className="remote-files-error" role="alert">
          {errorText(error)}
        </p>
      )}
      {pending && (
        <div className="remote-files-question" role="alert">
          <p>
            {t('remote_files_conflict', {
              name: pending.taken[0],
              count: pending.taken.length,
            })}
          </p>
          <button type="button" onClick={() => answer('replace')}>
            {t('remote_files_replace')}
          </button>
          <button type="button" onClick={() => answer('keep_both')}>
            {t('remote_files_keep_both')}
          </button>
          <button type="button" onClick={() => answer('skip')}>
            {t('remote_files_skip')}
          </button>
          <button type="button" onClick={() => setPending(null)}>
            {t('remote_cancel')}
          </button>
        </div>
      )}
      {past && <RemoteHistory history={session.history} onReveal={reveal} />}
      <ul hidden={past}>
        {listing?.entries.map((entry) => (
          <li key={entry.path}>
            {renaming?.path === entry.path ? (
              <input
                autoFocus
                aria-label={t('remote_files_rename')}
                value={renaming.name}
                onFocus={(e) => e.target.select()}
                onChange={(e) => setRenaming({ path: entry.path, name: e.target.value })}
                onBlur={() => finishRename(entry)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && !e.nativeEvent.isComposing) e.currentTarget.blur();
                  if (e.key === 'Escape') setRenaming(null);
                }}
              />
            ) : (
              <button
                type="button"
                onClick={() => void (entry.dir ? browse(entry.path) : download(entry))}
              >
                {entry.dir ? <Folder size={14} /> : <File size={14} />}
                <span title={entry.name}>{entry.name}</span>
                {!entry.dir && <small>{formatSize(entry.size)}</small>}
              </button>
            )}
            <button
              type="button"
              onClick={() => void download(entry)}
              title={t('remote_files_download')}
            >
              <Download size={12} />
            </button>
            <button
              type="button"
              onClick={() => setRenaming({ path: entry.path, name: entry.name })}
              title={t('remote_files_rename')}
            >
              <Pencil size={12} />
            </button>
            <button
              type="button"
              onClick={() => void remove(entry)}
              title={t('remote_files_delete')}
            >
              <Trash2 size={12} />
            </button>
          </li>
        ))}
      </ul>
      {list.length > 0 && (
        <ul className="remote-transfers">
          {list.map((x) => (
            <li key={x.id}>
              {x.upload ? <Upload size={12} /> : <Download size={12} />}
              <span title={x.error ?? x.name}>{x.name}</span>
              <small>{stateText(x)}</small>
              {(x.status === 'running' || x.status === 'waiting') && (
                <button
                  type="button"
                  title={t('remote_files_pause')}
                  onClick={() => transfers.pause(x.id)}
                >
                  <Pause size={12} />
                </button>
              )}
              {(x.status === 'paused' || x.status === 'failed') && (
                <button
                  type="button"
                  title={t('remote_files_resume')}
                  onClick={() => transfers.resume(x.id)}
                >
                  <Play size={12} />
                </button>
              )}
              {x.status === 'finished' && x.savedTo && (
                <button
                  type="button"
                  title={t('remote_files_reveal')}
                  onClick={() => x.savedTo && reveal(x.savedTo)}
                >
                  <FolderOpen size={12} />
                </button>
              )}
              <button
                type="button"
                title={t(x.status === 'finished' ? 'common.dismiss' : 'remote_cancel')}
                onClick={() => void transfers.remove(x.id)}
              >
                <X size={12} />
              </button>
            </li>
          ))}
          {(active > 1 || stopped > 1 || finished > 1) && (
            <li>
              {active > 1 && (
                <button type="button" onClick={() => transfers.pauseAll()}>
                  {t('remote_files_pause_all')}
                </button>
              )}
              {stopped > 1 && (
                <button type="button" onClick={() => transfers.resumeAll()}>
                  {t('remote_files_resume_all')}
                </button>
              )}
              {finished > 1 && (
                <button type="button" onClick={() => transfers.clearFinished()}>
                  {t('remote_files_clear')}
                </button>
              )}
            </li>
          )}
        </ul>
      )}
    </aside>
  );
};
