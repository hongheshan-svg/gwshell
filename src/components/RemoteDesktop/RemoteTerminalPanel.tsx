import React, { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Channel, invoke } from '@tauri-apps/api/core';
import { Terminal } from '@xterm/xterm';
import { FitAddon } from '@xterm/addon-fit';
import { RefreshCw, X } from 'lucide-react';
import { useAppStore } from '../../stores/appStore';
import { useSettingsStore } from '../../stores/settingsStore';
import { resolveTerminalTheme } from '../../lib/terminalThemes';
import { buildVscodeTerminalOptions } from '../../lib/terminalVscodeOptions';

/** A terminal on the host. It ends when the panel closes. */
export const RemoteTerminalPanel: React.FC<{ tabId: string; onClose: () => void }> = ({
  tabId,
  onClose,
}) => {
  const { t } = useTranslation();
  const holder = useRef<HTMLDivElement>(null);
  const [ended, setEnded] = useState<string | null>(null);
  const [run, setRun] = useState(0);
  const endedText = t('remote_terminal_ended');

  useEffect(() => {
    const element = holder.current;
    if (!element) return;
    const { settings } = useSettingsStore.getState();
    const theme = resolveTerminalTheme(settings.terminalColorScheme, useAppStore.getState().theme);
    const terminal = new Terminal(buildVscodeTerminalOptions(settings, theme));
    const fit = new FitAddon();
    terminal.loadAddon(fit);
    terminal.open(element);
    fit.fit();
    terminal.focus();

    const terminalId = crypto.randomUUID();
    let closed = false;
    const finish = (reason: string) => {
      if (!closed) setEnded(reason);
    };
    const output = new Channel<ArrayBuffer>();
    output.onmessage = (data) => {
      if (data.byteLength === 0) finish(endedText);
      else if (!closed) terminal.write(new Uint8Array(data));
    };

    // Keys go out one call at a time, or they could overtake each other.
    let typed = '';
    let ready = false;
    let busy = false;
    const flush = async () => {
      if (busy || !ready) return;
      busy = true;
      try {
        while (typed && !closed) {
          const data = typed;
          typed = '';
          await invoke('remote_terminal_write', { terminalId, data });
        }
      } catch {
        // The end of the output tells the user.
        typed = '';
      } finally {
        busy = false;
      }
    };
    terminal.onData((data) => {
      typed += data;
      void flush();
    });
    const resize = () => {
      if (!ready || closed) return;
      const { cols, rows } = terminal;
      invoke('remote_terminal_resize', { terminalId, cols, rows }).catch(() => {});
    };
    terminal.onResize(resize);
    const observer = new ResizeObserver(() => fit.fit());
    observer.observe(element);

    const { cols, rows } = terminal;
    invoke('remote_terminal_open', { tabId, terminalId, cols, rows, output })
      .then(() => {
        ready = true;
        if (closed) {
          void invoke('remote_terminal_close', { terminalId });
          return;
        }
        if (terminal.cols !== cols || terminal.rows !== rows) resize();
        void flush();
      })
      .catch((e) => finish(String(e)));

    return () => {
      closed = true;
      observer.disconnect();
      terminal.dispose();
      if (ready) invoke('remote_terminal_close', { terminalId }).catch(() => {});
    };
  }, [tabId, run, endedText]);

  return (
    <section className="remote-terminal" aria-label={t('remote_terminal')}>
      <header>
        <span>{ended ?? t('remote_terminal')}</span>
        {ended && (
          <button
            type="button"
            title={t('remote_terminal_new')}
            onClick={() => {
              setEnded(null);
              setRun(run + 1);
            }}
          >
            <RefreshCw size={14} />
          </button>
        )}
        <button type="button" onClick={onClose} title={t('common.dismiss')}>
          <X size={14} />
        </button>
      </header>
      <div ref={holder} />
    </section>
  );
};
