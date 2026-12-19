import React, { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { Plus, Trash2, X } from 'lucide-react';
import { Toggle } from '../Settings/SettingsControls';
import { parseRules, validPort, type ForwardRule } from '../../lib/remoteDesktop/prefs';

/** Ports of the host, or of its network, opened on this computer. */
export const RemotePortsPanel: React.FC<{
  tabId: string;
  sessionId: string;
  visible: boolean;
  onClose: () => void;
}> = ({ tabId, sessionId, visible, onClose }) => {
  const { t } = useTranslation();
  const key = `gwshell-remote-ports-${sessionId}`;
  const [rules, setRules] = useState(() => parseRules(localStorage.getItem(key)));
  const [results, setResults] = useState<Record<string, string>>({});
  const [localPort, setLocalPort] = useState('');
  const [host, setHost] = useState('127.0.0.1');
  const [port, setPort] = useState('');

  const start = async (rule: ForwardRule) => {
    let result = t('remote_ports_on');
    try {
      const { localPort, host, port } = rule;
      await invoke('remote_forward_start', { tabId, localPort, host, port });
    } catch (e) {
      result = String(e) === 'port_in_use' ? t('remote_ports_taken') : String(e);
    }
    setResults((all) => ({ ...all, [rule.id]: result }));
  };
  const stop = (rule: ForwardRule) =>
    invoke('remote_forward_stop', { tabId, localPort: rule.localPort }).catch(() => {});

  // The panel lives as long as the connection, so this is once per connection.
  const started = useRef(false);
  useEffect(() => {
    if (started.current) return;
    started.current = true;
    rules.filter((r) => r.enabled).forEach((r) => void start(r));
    // eslint-disable-next-line react-hooks/exhaustive-deps -- only the rules saved at that time
  }, []);

  const save = (next: ForwardRule[]) => {
    setRules(next);
    localStorage.setItem(key, JSON.stringify(next));
  };
  const [from, to] = [Number(localPort), Number(port)];
  const taken = rules.some((r) => r.localPort === from);
  const valid = validPort(from) && validPort(to) && host.trim() !== '' && !taken;
  const add = () => {
    const rule: ForwardRule = {
      id: crypto.randomUUID(),
      localPort: from,
      host: host.trim(),
      port: to,
      enabled: true,
    };
    save([...rules, rule]);
    setLocalPort('');
    setPort('');
    void start(rule);
  };

  if (!visible) return null;
  return (
    <aside className="remote-files remote-ports" aria-label={t('remote_ports')}>
      <header>
        <span>{t('remote_ports')}</span>
        <button type="button" onClick={onClose} title={t('common.dismiss')}>
          <X size={14} />
        </button>
      </header>
      <p className="remote-files-error">{t('remote_ports_desc')}</p>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          if (valid) add();
        }}
      >
        <input
          inputMode="numeric"
          placeholder={t('remote_ports_local')}
          aria-label={t('remote_ports_local')}
          value={localPort}
          onChange={(e) => setLocalPort(e.target.value)}
        />
        <span>→</span>
        <input
          placeholder={t('remote_ports_host')}
          aria-label={t('remote_ports_host')}
          value={host}
          onChange={(e) => setHost(e.target.value)}
        />
        <input
          inputMode="numeric"
          placeholder={t('remote_ports_port')}
          aria-label={t('remote_ports_port')}
          value={port}
          onChange={(e) => setPort(e.target.value)}
        />
        <button type="submit" disabled={!valid} title={t('remote_ports_add')}>
          <Plus size={14} />
        </button>
      </form>
      <ul>
        {rules.map((rule) => (
          <li key={rule.id}>
            <span title={`127.0.0.1:${rule.localPort} → ${rule.host}:${rule.port}`}>
              {`${rule.localPort} → ${rule.host}:${rule.port}`}
            </span>
            {rule.enabled && results[rule.id] && <small>{results[rule.id]}</small>}
            <Toggle
              value={rule.enabled}
              onChange={(enabled) => {
                save(rules.map((r) => (r.id === rule.id ? { ...r, enabled } : r)));
                if (enabled) void start(rule);
                else void stop(rule);
              }}
            />
            <button
              type="button"
              title={t('remote_ports_remove')}
              onClick={() => {
                void stop(rule);
                save(rules.filter((r) => r.id !== rule.id));
              }}
            >
              <Trash2 size={12} />
            </button>
          </li>
        ))}
      </ul>
    </aside>
  );
};
