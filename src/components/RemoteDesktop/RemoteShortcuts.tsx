import React, { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { X } from 'lucide-react';
import type { TranslationKeys } from '../../i18n';
import { comboLabel } from '../../lib/remoteDesktop/combos';
import {
  ACTIONS,
  DEFAULT_SHORTCUTS,
  isShortcut,
  pressedCodes,
  type Action,
  type Shortcuts,
} from '../../lib/remoteDesktop/shortcuts';

const LOCAL_MAC = navigator.userAgent.includes('Mac');
const LABELS: Record<Action, TranslationKeys> = {
  fullscreen: 'remote_fullscreen',
  toolbar: 'remote_hide_toolbar',
  view_only: 'remote_view_only',
  pen: 'remote_pen',
  mini: 'remote_mini',
  next_display: 'remote_next_display',
  zoom_in: 'remote_zoom_in',
  zoom_out: 'remote_zoom_out',
};

/** Lets the user change the keys that act on the session itself. */
export const RemoteShortcuts: React.FC<{
  shortcuts: Shortcuts;
  onChange: (shortcuts: Shortcuts) => void;
}> = ({ shortcuts, onChange }) => {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);

  const set = (action: Action, codes: string[]) => {
    const next = { ...shortcuts, [action]: codes };
    // Each does one thing: whichever had it before loses it.
    for (const other of ACTIONS) {
      if (other !== action && codes.length > 0 && next[other].join() === codes.join()) {
        next[other] = [];
      }
    }
    onChange(next);
  };

  return (
    <div className="remote-combos">
      <button type="button" aria-expanded={open} onClick={() => setOpen(!open)}>
        {t('remote_shortcuts')}
      </button>
      {open && <small>{t('remote_shortcuts_desc')}</small>}
      {open &&
        ACTIONS.map((action) => (
          <div key={action}>
            <span>{t(LABELS[action])}</span>
            <input
              readOnly
              data-remote-input
              value={comboLabel(shortcuts[action], LOCAL_MAC)}
              placeholder={t('remote_shortcuts_none')}
              aria-label={t(LABELS[action])}
              onKeyDown={(e) => {
                const codes = pressedCodes(e);
                if (e.code === 'Tab' && codes.length === 1) return;
                e.preventDefault();
                e.stopPropagation();
                if (isShortcut(codes) && !/^(Control|Alt|Shift|Meta)(Left|Right)$/.test(e.code)) {
                  set(action, codes);
                }
              }}
            />
            <button type="button" title={t('remote_files_delete')} onClick={() => set(action, [])}>
              <X size={12} />
            </button>
          </div>
        ))}
      {open && (
        <button type="button" onClick={() => onChange(DEFAULT_SHORTCUTS)}>
          {t('remote_shortcuts_reset')}
        </button>
      )}
    </div>
  );
};
