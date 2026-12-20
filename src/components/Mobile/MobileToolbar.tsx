import React, { useState } from 'react';
import { useTranslation } from 'react-i18next';
import {
  ChevronDown,
  Eye,
  Keyboard,
  LogOut,
  Monitor,
  MousePointer2,
  Hand,
  Minimize,
  Volume2,
  VolumeX,
  Wrench,
} from 'lucide-react';
import { comboLabel } from '../../lib/remoteDesktop/combos';
import {
  ARROWS,
  commonCombos,
  FUNCTION_KEYS,
  MODIFIERS,
  type Modifier,
  type Sticky,
} from '../../lib/remoteDesktop/mobileKeys';
import type { TouchMode } from '../../lib/remoteDesktop/touch';

const ARROW_LABELS: Record<string, string> = {
  ArrowLeft: '←',
  ArrowUp: '↑',
  ArrowDown: '↓',
  ArrowRight: '→',
};

/** A floating bar of what a phone lacks, that folds away to one button. */
export const MobileToolbar: React.FC<{
  folded: boolean;
  onFold: (folded: boolean) => void;
  mode: TouchMode;
  onMode: (mode: TouchMode) => void;
  keyboard: boolean;
  onKeyboard: () => void;
  sticky: Sticky;
  remoteMac: boolean;
  onSticky: (mod: Modifier) => void;
  onKey: (code: string) => void;
  onCombo: (codes: string[]) => void;
  sound: boolean;
  onSound: () => void;
  viewOnly: boolean;
  onViewOnly: () => void;
  displays: number;
  onDisplay: () => void;
  zoomed: boolean;
  onResetZoom: () => void;
  onDisconnect: () => void;
}> = (p) => {
  const { t } = useTranslation();
  const [keys, setKeys] = useState(false);
  const [functions, setFunctions] = useState(false);

  if (p.folded) {
    return (
      <button
        type="button"
        className="mob-fab"
        aria-label={t('remote_mobile_toolbar_show')}
        onClick={() => p.onFold(false)}
      >
        <Wrench size={22} />
      </button>
    );
  }
  const mark = (name: Modifier) => {
    if (name === 'meta') return p.remoteMac ? '⌘' : 'Win';
    return { ctrl: 'Ctrl', alt: 'Alt', shift: 'Shift' }[name];
  };
  return (
    <div className="mob-toolbar" role="toolbar">
      {keys && (
        <div className="mob-keys">
          <div className="mob-key-row">
            {MODIFIERS.map((mod) => (
              <button
                key={mod}
                type="button"
                data-sticky={p.sticky[mod]}
                aria-pressed={p.sticky[mod] !== 'off'}
                onClick={() => p.onSticky(mod)}
              >
                {mark(mod)}
              </button>
            ))}
            <button type="button" onClick={() => p.onKey('Escape')}>
              Esc
            </button>
            <button type="button" onClick={() => p.onKey('Tab')}>
              Tab
            </button>
          </div>
          <div className="mob-key-row">
            {ARROWS.map((code) => (
              <button key={code} type="button" onClick={() => p.onKey(code)}>
                {ARROW_LABELS[code]}
              </button>
            ))}
            <button type="button" aria-pressed={functions} onClick={() => setFunctions(!functions)}>
              F1–F12
            </button>
          </div>
          {functions && (
            <div className="mob-key-row mob-wrap">
              {FUNCTION_KEYS.map((code) => (
                <button key={code} type="button" onClick={() => p.onKey(code)}>
                  {code}
                </button>
              ))}
            </div>
          )}
          <div className="mob-key-row mob-wrap">
            {commonCombos(p.remoteMac).map((codes) => {
              const label = comboLabel(codes, p.remoteMac);
              return (
                <button key={label} type="button" onClick={() => p.onCombo(codes)}>
                  {label}
                </button>
              );
            })}
          </div>
        </div>
      )}
      <div className="mob-bar">
        <button
          type="button"
          aria-label={t('remote_mobile_keyboard')}
          aria-pressed={p.keyboard}
          onClick={p.onKeyboard}
        >
          <Keyboard size={22} />
        </button>
        <button
          type="button"
          aria-label={t(
            p.mode === 'touchpad' ? 'remote_mobile_mode_direct' : 'remote_mobile_mode_touchpad',
          )}
          onClick={() => p.onMode(p.mode === 'touchpad' ? 'direct' : 'touchpad')}
        >
          {p.mode === 'touchpad' ? <MousePointer2 size={22} /> : <Hand size={22} />}
        </button>
        <button
          type="button"
          aria-label={t('remote_mobile_keys')}
          aria-pressed={keys}
          onClick={() => setKeys(!keys)}
        >
          Ctrl
        </button>
        <button
          type="button"
          aria-label={t(p.sound ? 'remote_mute' : 'remote_unmute')}
          aria-pressed={p.sound}
          onClick={p.onSound}
        >
          {p.sound ? <Volume2 size={22} /> : <VolumeX size={22} />}
        </button>
        <button
          type="button"
          aria-label={t('remote_view_only')}
          aria-pressed={p.viewOnly}
          onClick={p.onViewOnly}
        >
          <Eye size={22} />
        </button>
        {p.displays > 1 && (
          <button type="button" aria-label={t('remote_display')} onClick={p.onDisplay}>
            <Monitor size={22} />
          </button>
        )}
        {p.zoomed && (
          <button type="button" aria-label={t('remote_mobile_zoom_reset')} onClick={p.onResetZoom}>
            <Minimize size={22} />
          </button>
        )}
        <button
          type="button"
          className="mob-danger"
          aria-label={t('remote_mobile_disconnect')}
          onClick={p.onDisconnect}
        >
          <LogOut size={22} />
        </button>
        <button
          type="button"
          aria-label={t('remote_mobile_toolbar_hide')}
          onClick={() => p.onFold(true)}
        >
          <ChevronDown size={22} />
        </button>
      </div>
    </div>
  );
};
