import React, { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { X } from 'lucide-react';
import { comboLabel, MODIFIERS } from '../../lib/remoteDesktop/combos';

/** Lets the user put together key combinations to send. */
export const RemoteCombos: React.FC<{
  combos: string[][];
  remoteMac: boolean;
  onChange: (combos: string[][]) => void;
}> = ({ combos, remoteMac, onChange }) => {
  const { t } = useTranslation();
  // The local system swallows many combinations, so the modifiers are picked
  // and only the last key is pressed.
  const [modifiers, setModifiers] = useState<string[]>([]);
  const [key, setKey] = useState<string | null>(null);
  const combo = [...modifiers, ...(key ? [key] : [])];
  const known = combos.some((c) => c.join() === combo.join());

  return (
    <div className="remote-combos">
      <span>{t('remote_combos')}</span>
      <div>
        {MODIFIERS.map((code) => (
          <button
            key={code}
            type="button"
            aria-pressed={modifiers.includes(code)}
            onClick={() =>
              // Always in the same order, so equal ones are recognised.
              setModifiers(MODIFIERS.filter((m) => modifiers.includes(m) !== (m === code)))
            }
          >
            {comboLabel([code], remoteMac)}
          </button>
        ))}
        <input
          readOnly
          data-remote-input
          value={key ? comboLabel([key], remoteMac) : ''}
          placeholder={t('remote_combos_key')}
          aria-label={t('remote_combos_key')}
          onKeyDown={(e) => {
            // Tab has to stay a way out of the field, unless it is wanted.
            if (e.code === 'Tab' && modifiers.length === 0) return;
            e.preventDefault();
            e.stopPropagation();
            if (e.code && !/^(Control|Alt|Shift|Meta)(Left|Right)$/.test(e.code)) setKey(e.code);
          }}
        />
        <button
          type="button"
          disabled={combo.length === 0 || known}
          onClick={() => {
            onChange([...combos, combo]);
            setModifiers([]);
            setKey(null);
          }}
        >
          {t('remote_combos_add')}
        </button>
      </div>
      {combos.map((c) => (
        <div key={c.join()}>
          <span>{comboLabel(c, remoteMac)}</span>
          <button
            type="button"
            title={t('remote_files_delete')}
            onClick={() => onChange(combos.filter((other) => other !== c))}
          >
            <X size={12} />
          </button>
        </div>
      ))}
    </div>
  );
};
