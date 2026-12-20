import React, { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { X } from 'lucide-react';
import { useAppStore } from '../../stores/appStore';
import { useEscapeClose } from '../../lib/useEscapeClose';
import { GroupSelectField } from './GroupSelectField';
import { isMemberHost } from '../../lib/remoteDesktop/devices';
import type { SessionConfig } from '../../types';

/** Create or edit a remote desktop asset: device code plus access password. */
export const RemoteDesktopModal: React.FC = () => {
  const { t } = useTranslation();
  const setShow = useAppStore((s) => s.setShowRemoteModal);
  const editingSession = useAppStore((s) => s.editingSession);
  const setEditingSession = useAppStore((s) => s.setEditingSession);
  const addSession = useAppStore((s) => s.addSession);
  const editing = editingSession?.session_type === 'remotedesktop' ? editingSession : null;
  const [name, setName] = useState(editing?.name ?? '');
  const [group, setGroup] = useState(editing?.group ?? '');
  const [code, setCode] = useState(editing?.host ?? '');
  const [password, setPassword] = useState('');
  const [remark, setRemark] = useState(editing?.remark ?? '');
  const [touched, setTouched] = useState(false);

  const digits = code.replace(/[\s-]/g, '');
  // A device of My devices has no code or password: the list names it.
  const member = isMemberHost(editing?.host);
  const codeValid = member || /^\d{12}$/.test(digits);

  const close = () => {
    setShow(false);
    setEditingSession(null);
  };
  useEscapeClose(close);

  const save = (connect: boolean) => {
    setTouched(true);
    if (!codeValid) return;
    const config: SessionConfig = {
      ...editing,
      id: editing?.id ?? crypto.randomUUID(),
      name: name.trim() || digits,
      session_type: 'remotedesktop',
      auth_method: 'password',
      host: member ? editing?.host : digits,
      // Blank keeps the saved password when editing.
      password: password || undefined,
      group: group.trim() || undefined,
      remark: remark || undefined,
      created_at: editing?.created_at ?? new Date().toISOString().slice(0, 10),
    };
    void addSession(config);
    if (connect) {
      const store = useAppStore.getState();
      const open = store.tabs.find((tab) => tab.sessionId === config.id);
      if (open) store.setActiveTab(open.id);
      else {
        store.addTab({
          id: crypto.randomUUID(),
          sessionId: config.id,
          title: config.name,
          type: 'remotedesktop',
          connected: false,
        });
      }
    }
    close();
  };

  const codeError = touched && !codeValid;
  return (
    <div
      className="modal-overlay"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) close();
      }}
    >
      <div className="ssh-modal" style={{ width: 520 }} role="dialog" aria-modal="true">
        <div className="ssh-modal-header">
          <h2>{t('newasset_remotedesktop')}</h2>
          <button
            type="button"
            className="modal-close"
            onClick={close}
            aria-label={t('common.dismiss')}
          >
            <X size={16} />
          </button>
        </div>
        <div className="ssh-modal-body">
          <div className="ssh-form-group">
            <label className={codeError ? 'label-error' : ''}>
              {t('remote_code')} <span className="required-mark">*</span>
            </label>
            <input
              type="text"
              inputMode="numeric"
              autoFocus
              value={member ? '' : code}
              disabled={member}
              placeholder="000 000 000 000"
              className={codeError ? 'input-error' : ''}
              onChange={(e) => setCode(e.target.value)}
            />
            {codeError && <span className="field-error">{t('remote_code_invalid')}</span>}
          </div>
          <div className="ssh-form-group">
            <label>{t('remote_password')}</label>
            <input
              type="password"
              value={password}
              placeholder={editing ? t('remote_password_keep') : ''}
              onChange={(e) => setPassword(e.target.value)}
            />
          </div>
          <div className="ssh-form-group">
            <label>{t('ssh_name')}</label>
            <input type="text" value={name} onChange={(e) => setName(e.target.value)} />
          </div>
          <GroupSelectField value={group} onChange={setGroup} />
          <div className="ssh-form-group">
            <label>{t('ssh_remark')}</label>
            <textarea rows={2} value={remark} onChange={(e) => setRemark(e.target.value)} />
          </div>
        </div>
        <div className="ssh-modal-footer">
          <button type="button" className="ssh-footer-link" onClick={() => save(true)}>
            {t('ssh_save_and_connect')}
          </button>
          <button type="button" className="btn btn-primary" onClick={() => save(false)}>
            {t('ssh_save')}
          </button>
        </div>
      </div>
    </div>
  );
};
