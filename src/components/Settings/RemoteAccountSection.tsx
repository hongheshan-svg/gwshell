import React, { useCallback, useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { useConfirm } from '../../hooks/useConfirm';
import { accountErrorKey, shortId, type Candidate } from '../../lib/remoteDesktop/account';
import { Row, SectionTitle } from './SettingsControls';

interface View {
  available: boolean;
  signed_in: boolean;
  waiting: boolean;
  guarded: boolean;
  in_group: boolean;
  candidates: Candidate[];
  /** The code to compare, while a request to join waits for an answer. */
  compare: string | null;
  error: string;
}

/**
 * Signing in with WeChat through the user's own login server, so that their
 * computers find each other. The server never lets a computer in: the group
 * does, after both people have compared the code.
 */
export const RemoteAccountSection: React.FC = () => {
  const { t } = useTranslation();
  const confirm = useConfirm();
  const [view, setView] = useState<View | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const refresh = useCallback(() => {
    invoke<View>('remote_account')
      .then(setView)
      .catch((e) => setError(String(e)));
  }, []);

  useEffect(() => {
    refresh();
    const off = listen('remote-account-changed', refresh);
    const offDevices = listen('remote-devices-changed', refresh);
    return () => {
      for (const done of [off, offDevices]) void done.then((unlisten) => unlisten());
    };
  }, [refresh]);

  const describe = (e: unknown) => {
    const text = String(e);
    const key = accountErrorKey(text);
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

  // Nothing of this exists until the user has set up a login server.
  if (!view || !view.available || view.guarded) return null;

  const answer = (same: boolean) => void invoke('remote_account_answer', { same }).catch(() => {});
  const remove = async () => {
    const sure = await confirm({
      title: t('remote_account_delete'),
      message: t('remote_account_delete_body'),
      danger: true,
      confirmLabel: t('remote_account_delete'),
    });
    if (sure) await run(() => invoke('remote_account_delete'));
  };

  const shown = error ?? (view.error ? describe(view.error) : null);
  return (
    <>
      <SectionTitle>{t('remote_account_title')}</SectionTitle>
      <div className="settings-desc">{t('remote_account_intro')}</div>
      {view.compare && (
        <Row label={t('remote_account_compare')} desc={t('remote_account_compare_desc')}>
          <code style={{ fontSize: 20, userSelect: 'text' }}>{view.compare}</code>
          <button
            type="button"
            className="btn"
            style={{ marginLeft: 8 }}
            onClick={() => answer(true)}
          >
            {t('remote_account_same')}
          </button>
          <button
            type="button"
            className="btn"
            style={{ marginLeft: 8 }}
            onClick={() => answer(false)}
          >
            {t('remote_account_different')}
          </button>
        </Row>
      )}
      {!view.signed_in ? (
        <Row
          label={t('remote_account_login')}
          desc={view.waiting ? t('remote_account_waiting') : t('remote_account_login_desc')}
        >
          <button
            type="button"
            className="btn"
            disabled={busy}
            onClick={() => void run(() => invoke('remote_account_login'))}
          >
            {t('remote_account_login')}
          </button>
        </Row>
      ) : (
        <>
          <Row label={t('remote_account_signed_in')} desc={t('remote_account_logout_desc')}>
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => void run(() => invoke('remote_account_refresh'))}
            >
              {t('remote_account_refresh')}
            </button>
            <button
              type="button"
              className="btn"
              style={{ marginLeft: 8 }}
              disabled={busy}
              onClick={() => void run(() => invoke('remote_account_logout'))}
            >
              {t('remote_account_logout')}
            </button>
            <button
              type="button"
              className="btn"
              style={{ marginLeft: 8 }}
              disabled={busy}
              onClick={() => void remove()}
            >
              {t('remote_account_delete')}
            </button>
          </Row>
          {view.candidates.length === 0 && (
            <div className="settings-desc">{t('remote_account_none')}</div>
          )}
          {view.candidates.map((candidate) => (
            <Row
              key={candidate.endpoint}
              label={candidate.name}
              desc={view.in_group ? t('remote_account_in_group') : shortId(candidate.endpoint)}
            >
              <button
                type="button"
                className="btn"
                disabled={busy || view.in_group}
                onClick={() =>
                  void run(() => invoke('remote_account_ask', { endpoint: candidate.endpoint }))
                }
              >
                {t('remote_account_ask')}
              </button>
            </Row>
          ))}
        </>
      )}
      {shown && (
        <div className="settings-desc" role="alert">
          {shown}
        </div>
      )}
    </>
  );
};
