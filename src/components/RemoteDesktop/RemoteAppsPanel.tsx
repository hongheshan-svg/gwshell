import React, { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { AppWindow, RefreshCw, Star, X } from 'lucide-react';
import {
  filterApps,
  loadFavourites,
  MAX_FAVOURITES,
  saveFavourites,
  toggleFavourite,
  type RemoteApp,
} from '../../lib/remoteDesktop/apps';

/** Programs installed on the remote computer, to start with a click. */
export const RemoteAppsPanel: React.FC<{
  tabId: string;
  sessionId: string;
  /** Turns an error code of the host into words. */
  explain: (code: string) => string;
  onClose: () => void;
}> = ({ tabId, sessionId, explain, onClose }) => {
  const { t } = useTranslation();
  const [apps, setApps] = useState<RemoteApp[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [query, setQuery] = useState('');
  const [favourites, setFavourites] = useState(() => loadFavourites(sessionId));
  const [status, setStatus] = useState<{ text: string; failed: boolean } | null>(null);
  const [attempt, setAttempt] = useState(0);
  const list = useRef<HTMLUListElement>(null);
  const search = useRef<HTMLInputElement>(null);

  useEffect(() => {
    let current = true;
    setApps(null);
    setError(null);
    invoke<RemoteApp[]>('remote_apps_list', { tabId }).then(
      (found) => current && setApps(found),
      (e) => current && setError(String(e)),
    );
    return () => {
      current = false;
    };
  }, [tabId, attempt]);

  const start = async (app: RemoteApp) => {
    try {
      await invoke('remote_apps_start', { tabId, id: app.id });
      setStatus({ text: t('remote_apps_started', { name: app.name }), failed: false });
    } catch (e) {
      setStatus({ text: explain(String(e)), failed: true });
    }
  };

  const star = (app: RemoteApp) => {
    const next = toggleFavourite(favourites, app);
    if (next === favourites) {
      setStatus({ text: t('remote_apps_full'), failed: true });
      return;
    }
    setFavourites(next);
    saveFavourites(sessionId, next);
  };

  // Arrow keys walk through the programs, from the search box on.
  const move = (e: React.KeyboardEvent) => {
    if (e.key === 'Escape') {
      onClose();
      return;
    }
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
    const items = Array.from(
      list.current?.querySelectorAll<HTMLButtonElement>('li > button:first-child') ?? [],
    );
    const at = items.findIndex((item) => item === document.activeElement);
    const next = e.key === 'ArrowDown' ? at + 1 : at - 1;
    if (next < 0 && at >= 0) {
      e.preventDefault();
      search.current?.focus();
    } else if (items[next]) {
      e.preventDefault();
      items[next].focus();
    }
  };

  const shown = apps ? filterApps(apps, query, favourites) : [];
  const liked = new Set(favourites.map((f) => f.id));
  return (
    <aside
      className="remote-files remote-ports remote-apps"
      aria-label={t('remote_apps')}
      onKeyDown={move}
    >
      <header>
        <span>{t('remote_apps')}</span>
        <button
          type="button"
          onClick={() => setAttempt(attempt + 1)}
          title={t('remote_apps_retry')}
          disabled={apps === null && error === null}
        >
          <RefreshCw size={14} />
        </button>
        <button type="button" onClick={onClose} title={t('common.dismiss')}>
          <X size={14} />
        </button>
      </header>
      <p className="remote-files-error">{t('remote_apps_desc')}</p>
      <form onSubmit={(e) => e.preventDefault()}>
        <input
          ref={search}
          autoFocus
          type="search"
          placeholder={t('remote_apps_search')}
          aria-label={t('remote_apps_search')}
          value={query}
          onChange={(e) => setQuery(e.target.value)}
        />
      </form>
      {error !== null && (
        <p className="remote-files-error" role="alert">
          {explain(error)}{' '}
          <button type="button" onClick={() => setAttempt(attempt + 1)}>
            {t('remote_apps_retry')}
          </button>
        </p>
      )}
      {error === null && apps === null && (
        <p className="remote-files-empty" role="status">
          {t('remote_apps_loading')}
        </p>
      )}
      {apps !== null && apps.length === 0 && (
        <p className="remote-files-empty">{t('remote_apps_empty')}</p>
      )}
      {apps !== null && apps.length > 0 && shown.length === 0 && (
        <p className="remote-files-empty">{t('remote_apps_no_match')}</p>
      )}
      <ul ref={list} hidden={shown.length === 0}>
        {shown.map((app) => (
          <li key={app.id}>
            <button
              type="button"
              onClick={() => void start(app)}
              title={t('remote_apps_start', { name: app.name })}
            >
              <AppWindow size={14} />
              <span>{app.name}</span>
            </button>
            <button
              type="button"
              aria-pressed={liked.has(app.id)}
              title={t(liked.has(app.id) ? 'remote_apps_unstar' : 'remote_apps_star')}
              disabled={!liked.has(app.id) && favourites.length >= MAX_FAVOURITES}
              onClick={() => star(app)}
            >
              <Star size={12} fill={liked.has(app.id) ? 'currentColor' : 'none'} />
            </button>
          </li>
        ))}
      </ul>
      {status && (
        <p className="remote-files-error" role={status.failed ? 'alert' : 'status'}>
          {status.text}
        </p>
      )}
    </aside>
  );
};
