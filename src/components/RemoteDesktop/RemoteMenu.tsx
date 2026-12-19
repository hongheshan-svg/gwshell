import React, { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Toggle } from '../Settings/SettingsControls';
import type { RemoteDisplay, RemoteSession, RemoteState } from '../../lib/remoteDesktop/session';
import { bitrateFor, MAX_BITRATE_MBPS } from '../../lib/remoteDesktop/prefs';

const clock = (ms: number) => {
  const s = Math.max(0, Math.floor(ms / 1000));
  const two = (n: number) => String(n).padStart(2, '0');
  return `${two(Math.floor(s / 3600))}:${two(Math.floor(s / 60) % 60)}:${two(s % 60)}`;
};
const ms = (value: number | null) => (value === null ? '–' : `${Math.round(value)} ms`);

/** Everything about a session that is needed too rarely for the toolbar. */
export const RemoteMenu: React.FC<{
  session: RemoteSession;
  state: RemoteState;
  title: string;
  /** Asks first; resolves to whether the user agreed. */
  ask: (title: string, message: string) => Promise<boolean>;
  children?: React.ReactNode;
}> = ({ session, state, title, ask, children }) => {
  const { t } = useTranslation();
  const { prefs, stats } = state;
  const bitrate = Math.round(bitrateFor(prefs) / 1000);
  const [draft, setDraft] = useState<number | null>(null);

  // Changing the bitrate restarts the picture, so wait until the slider rests.
  useEffect(() => {
    if (draft === null) return;
    const timer = setTimeout(() => {
      session.setPrefs({ bitrateKbps: draft * 1000 });
      setDraft(null);
    }, 400);
    return () => clearTimeout(timer);
  }, [draft, session]);

  const setLockAtEnd = async (on: boolean) => {
    const stuck = on && state.remoteWindows && !state.unattended;
    if (stuck && !(await ask(t('remote_lock_at_end'), t('remote_lock_confirm')))) return;
    session.setPrefs({ lockAtEnd: on });
  };
  const power = async (action: 'restart' | 'shutdown') => {
    const title = t(action === 'restart' ? 'remote_restart' : 'remote_shutdown');
    if (await ask(title, t('remote_power_confirm'))) session.power(action);
  };
  // The main picture has its display already.
  const others = state.displays.filter(
    (d) => d.id !== session.shownDisplay()?.id && !state.windows.some((w) => w.display === d.id),
  );
  const openAll = async (displays: RemoteDisplay[]) => {
    // One after the other: each takes the next free screen here.
    for (const d of displays) await session.openWindow(d, `${title} – ${d.name}`);
  };
  const [codec = '', size = ''] = stats.codec.split(' ');
  const details = [
    [t('remote_stat_route'), state.relayed === null ? '–' : t(state.relayed ? 'remote_relayed' : 'remote_direct')], // prettier-ignore
    [t('remote_stat_codec'), codec.startsWith('hvc1') ? 'HEVC' : codec ? 'H.264' : '–'],
    [t('remote_stat_size'), size.replace('x', '×') || '–'],
    [t('remote_fps'), `${stats.fps} FPS`],
    [t('remote_stat_bandwidth'), `${(stats.kbps / 1000).toFixed(1)} Mbps`],
    [t('remote_stat_latency'), ms(stats.rttMs)],
    [t('remote_stat_latency_average'), ms(stats.rttAverage)],
    [t('remote_stat_latency_max'), ms(stats.rttMax)],
    [t('remote_stat_duration'), clock(performance.now() - stats.since)],
  ];
  const row = (label: string, value: boolean, onChange: (on: boolean) => void, desc?: string) => (
    <div className="remote-menu-row">
      <span>
        {label}
        {desc && <small>{desc}</small>}
      </span>
      <Toggle value={value} onChange={onChange} />
    </div>
  );

  return (
    <aside className="remote-menu" aria-label={t('remote_more')}>
      {row(t('remote_view_only'), state.viewOnly, (on) => session.setViewOnly(on))}
      {row(t('remote_actual_size'), prefs.actualSize, (on) => session.setPrefs({ actualSize: on }))}
      {row(t('remote_custom_bitrate'), prefs.bitrateKbps !== null, (on) =>
        session.setPrefs({ bitrateKbps: on ? bitrateFor(prefs) : null }),
      )}
      {prefs.bitrateKbps !== null && (
        <label className="remote-menu-row">
          <input
            type="range"
            min={1}
            max={MAX_BITRATE_MBPS}
            aria-label={t('remote_custom_bitrate')}
            value={draft ?? bitrate}
            onChange={(e) => setDraft(Number(e.target.value))}
          />
          <span>{`${draft ?? bitrate} Mbps`}</span>
        </label>
      )}
      {row(
        t('remote_silence'),
        state.silent,
        (on) => session.setSilent(on),
        t('remote_silence_desc'),
      )}
      {row(t('remote_lock_at_end'), prefs.lockAtEnd, (on) => void setLockAtEnd(on))}
      <div className="remote-menu-row">
        <button type="button" onClick={() => void power('restart')}>
          {t('remote_restart')}
        </button>
        <button type="button" onClick={() => void power('shutdown')}>
          {t('remote_shutdown')}
        </button>
      </div>
      {others.length > 0 && (
        <div className="remote-menu-displays">
          <span>{t('remote_windows')}</span>
          {others.map((d) => (
            <button key={d.id} type="button" onClick={() => void openAll([d])}>
              {d.name}
            </button>
          ))}
          {others.length > 1 && (
            <button type="button" onClick={() => void openAll(others)}>
              {t('remote_windows_all')}
            </button>
          )}
        </div>
      )}
      {children}
      <dl>
        {details.map(([label, value]) => (
          <React.Fragment key={label}>
            <dt>{label}</dt>
            <dd>{value}</dd>
          </React.Fragment>
        ))}
      </dl>
    </aside>
  );
};
