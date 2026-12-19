import React, { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Channel, invoke } from '@tauri-apps/api/core';
import { Terminal } from '@xterm/xterm';
import { FitAddon } from '@xterm/addon-fit';
import { ChevronDown, Plus, X } from 'lucide-react';
import { useAppStore } from '../../stores/appStore';
import { useSettingsStore } from '../../stores/settingsStore';
import { resolveTerminalTheme } from '../../lib/terminalThemes';
import { buildVscodeTerminalOptions } from '../../lib/terminalVscodeOptions';

/** A terminal on the host. It ends when this goes away. */
const RemoteTerminal: React.FC<{
  tabId: string;
  shown: boolean;
  /** Why it ended; null while it runs. */
  onEnded: (reason: string | null) => void;
}> = ({ tabId, shown, onEnded }) => {
  const { t } = useTranslation();
  const terminalRef = useRef<Terminal | null>(null);
  const report = useRef(onEnded);
  useEffect(() => {
    report.current = onEnded;
  });
  const holder = useRef<HTMLDivElement>(null);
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
    terminalRef.current = terminal;
    terminal.focus();

    const terminalId = crypto.randomUUID();
    let closed = false;
    const finish = (reason: string) => {
      if (!closed) report.current(reason);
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
    const observer = new ResizeObserver(() => {
      // Hidden, it has no size, and must not shrink what runs in it.
      if (element.clientWidth > 0 && element.clientHeight > 0) fit.fit();
    });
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
  }, [tabId, endedText]);

  useEffect(() => {
    if (shown) terminalRef.current?.focus();
  }, [shown]);
  return <div ref={holder} style={{ display: shown ? undefined : 'none' }} />;
};

interface Open {
  id: string;
  number: number;
  ended: string | null;
}

const MAX_TERMINALS = 8;
const start = (number: number): Open => ({ id: crypto.randomUUID(), number, ended: null });

/** Terminals on the host. They keep running while the panel is hidden. */
export const RemoteTerminalPanel: React.FC<{
  tabId: string;
  visible: boolean;
  onClose: () => void;
  /** The last one was ended. */
  onEmpty: () => void;
}> = ({ tabId, visible, onClose, onEmpty }) => {
  const { t } = useTranslation();
  const [open, setOpen] = useState<Open[]>(() => [start(1)]);
  const [chosen, setChosen] = useState(open[0].id);
  const current = open.find((x) => x.id === chosen) ?? open[0];

  const add = () => {
    const next = start(Math.max(...open.map((x) => x.number)) + 1);
    setOpen([...open, next]);
    setChosen(next.id);
  };
  const end = (id: string) => {
    const at = open.findIndex((x) => x.id === id);
    const rest = open.filter((x) => x.id !== id);
    if (rest.length === 0) {
      onEmpty();
      return;
    }
    setOpen(rest);
    if (id === current.id) setChosen(rest[Math.min(at, rest.length - 1)].id);
  };
  const ended = (id: string, reason: string | null) =>
    setOpen((all) => all.map((x) => (x.id === id ? { ...x, ended: reason } : x)));

  return (
    <section
      className="remote-terminal"
      aria-label={t('remote_terminal')}
      style={{ display: visible ? undefined : 'none' }}
    >
      <header>
        {open.map((x) => (
          <span key={x.id} className="remote-terminal-tab" data-chosen={x.id === current.id}>
            <button type="button" title={x.ended ?? undefined} onClick={() => setChosen(x.id)}>
              {`${t('remote_terminal')} ${x.number}`}
              {x.ended && ` · ${x.ended}`}
            </button>
            <button type="button" title={t('remote_terminal_end')} onClick={() => end(x.id)}>
              <X size={12} />
            </button>
          </span>
        ))}
        <button
          type="button"
          disabled={open.length >= MAX_TERMINALS}
          title={t('remote_terminal_new')}
          onClick={add}
        >
          <Plus size={14} />
        </button>
        <button
          type="button"
          className="remote-terminal-hide"
          title={t('remote_terminal_hide')}
          onClick={onClose}
        >
          <ChevronDown size={14} />
        </button>
      </header>
      {open.map((x) => (
        <RemoteTerminal
          key={x.id}
          tabId={tabId}
          shown={visible && x.id === current.id}
          onEnded={(reason) => ended(x.id, reason)}
        />
      ))}
    </section>
  );
};
