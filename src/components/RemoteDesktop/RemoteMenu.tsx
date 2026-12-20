import React, { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Sel, Toggle } from '../Settings/SettingsControls';
import type { RemoteDisplay, RemoteSession, RemoteState } from '../../lib/remoteDesktop/session';
import {
  bitrateFor,
  MAX_BITRATE_MBPS,
  MIN_OPACITY,
  sizeName,
  ZOOMS,
} from '../../lib/remoteDesktop/prefs';
import { clock } from '../../lib/remoteDesktop/clock';
import { colourAvailable } from '../../lib/remoteDesktop/colour';
import { canRecord } from '../../lib/remoteDesktop/recording';
import {
  LOCAL_MAC,
  LOCAL_WINDOWS,
  type PowerAction,
  type ScreenSize,
} from '../../lib/remoteDesktop/input';

/** Minutes until the other computer goes off. */
const POWER_DELAYS = [0, 10, 30, 60, 120, 240];

const ms = (value: number | null) => (value === null ? '–' : `${Math.round(value)} ms`);

/** Everything about a session that is needed too rarely for the toolbar. */
export const RemoteMenu: React.FC<{
  session: RemoteSession;
  state: RemoteState;
  title: string;
  zoom: number;
  onZoom: (by: 1 | -1) => void;
  /** Asks first; resolves to whether the user agreed. */
  ask: (title: string, message: string) => Promise<boolean>;
  children?: React.ReactNode;
}> = ({ session, state, title, zoom, onZoom, ask, children }) => {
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
  const [delay, setDelay] = useState(0);
  const { powerPlan } = state;
  // An older version there cannot wait.
  const wait = powerPlan === undefined ? 0 : delay;
  const power = async (action: PowerAction) => {
    const title = t(action === 'restart' ? 'remote_restart' : 'remote_shutdown');
    const warning = wait
      ? t('remote_power_later_confirm', { minutes: wait })
      : t('remote_power_confirm');
    if (await ask(title, warning)) session.power(action, wait);
  };
  const modes = state.modes[session.shownDisplay()?.id ?? -1];
  const label = ([width, height]: ScreenSize) => `${width}×${height}`;
  const sizes = modes
    ? [
        { value: '', label: t('remote_host_size_own', { size: label(modes.original) }) },
        { value: 'fit', label: t('remote_host_size_fit') },
        ...modes.sizes
          .filter((s) => sizeName(s) !== sizeName(modes.original))
          .map((s) => ({ value: sizeName(s), label: label(s) })),
      ]
    : [];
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
    [t('remote_stat_loss'), `${state.loss.toFixed(1)}%`],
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
      {!state.watching &&
        row(t('remote_view_only'), state.viewOnly, (on) => session.setViewOnly(on))}
      {canRecord() &&
        (state.hasPicture || state.recording !== null) &&
        !session.mini &&
        row(
          t('remote_record'),
          state.recording !== null,
          (on) => void session.record(on),
          t('remote_record_desc'),
        )}
      {row(t('remote_actual_size'), prefs.actualSize, (on) => session.setPrefs({ actualSize: on }))}
      {modes && modes.sizes.length > 1 && !state.watching && (
        <>
          <div className="remote-menu-row">
            <span>{t('remote_host_size')}</span>
            <Sel
              value={sizes.some((s) => s.value === prefs.hostSize) ? prefs.hostSize : ''}
              options={sizes}
              onChange={(hostSize) => session.setPrefs({ hostSize })}
            />
          </div>
          <small>{t('remote_host_size_desc')}</small>
        </>
      )}
      <div className="remote-menu-row">
        <span>{`${t('remote_zoom')} ${Math.round(zoom * 100)}%`}</span>
        <button
          type="button"
          disabled={zoom === ZOOMS[0]}
          aria-label={t('remote_zoom_out')}
          onClick={() => onZoom(-1)}
        >
          −
        </button>
        <button
          type="button"
          disabled={zoom === ZOOMS[ZOOMS.length - 1]}
          aria-label={t('remote_zoom_in')}
          onClick={() => onZoom(1)}
        >
          +
        </button>
      </div>
      {row(
        t('remote_hide_toolbar'),
        prefs.hideToolbar,
        (on) => session.setPrefs({ hideToolbar: on }),
        t('remote_hide_toolbar_desc'),
      )}
      {row(t('remote_show_network'), prefs.showNetwork, (on) =>
        session.setPrefs({ showNetwork: on }),
      )}
      {row(
        t('remote_relay_only'),
        prefs.relayOnly,
        (on) => session.setPrefs(on ? { relayOnly: on, directOnly: false } : { relayOnly: on }),
        t('remote_relay_only_desc'),
      )}
      {row(
        t('remote_direct_only'),
        prefs.directOnly,
        (on) => session.setPrefs(on ? { directOnly: on, relayOnly: false } : { directOnly: on }),
        t('remote_direct_only_desc'),
      )}
      {row(
        t('remote_h264_only'),
        prefs.h264Only,
        (on) => session.setPrefs({ h264Only: on }),
        t('remote_h264_only_desc'),
      )}
      {state.colour &&
        prefs.maxEdge === 0 &&
        colourAvailable() &&
        row(
          t('remote_true_colour'),
          prefs.trueColour,
          (on) => session.setPrefs({ trueColour: on }),
          t('remote_true_colour_desc'),
        )}
      {LOCAL_MAC !== state.remoteMac &&
        row(
          t('remote_swap_modifiers'),
          !prefs.keepModifiers,
          (on) => session.setPrefs({ keepModifiers: !on }),
          t('remote_swap_modifiers_desc'),
        )}
      {LOCAL_WINDOWS &&
        !state.watching &&
        row(
          t('remote_confine'),
          prefs.confinePointer,
          (on) => session.setPrefs({ confinePointer: on }),
          t('remote_confine_desc'),
        )}
      {session.mini && (
        <label className="remote-menu-row">
          <span>{t('remote_mini_opacity')}</span>
          <input
            type="range"
            min={MIN_OPACITY}
            max={1}
            step={0.05}
            value={prefs.miniOpacity}
            onChange={(e) =>
              void session.setMiniOpacity(Number(e.target.value)).catch(console.error)
            }
          />
          <span className="remote-menu-value">{`${Math.round(prefs.miniOpacity * 100)}%`}</span>
        </label>
      )}
      <label className="remote-menu-row">
        <span>{t('remote_volume')}</span>
        <input
          type="range"
          min={0}
          max={1}
          step={0.05}
          disabled={!state.sound}
          value={prefs.volume}
          onChange={(e) => session.setVolume(Number(e.target.value))}
        />
        <span className="remote-menu-value">{`${Math.round(prefs.volume * 100)}%`}</span>
      </label>
      <label className="remote-menu-row">
        <span>{t('remote_mouse_speed')}</span>
        <input
          type="range"
          min={0.25}
          max={4}
          step={0.25}
          value={prefs.mouseSpeed}
          onChange={(e) => session.setPrefs({ mouseSpeed: Number(e.target.value) })}
        />
        <span className="remote-menu-value">{`${prefs.mouseSpeed}×`}</span>
      </label>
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
      {!state.watching && (
        <>
          {row(
            t('remote_silence'),
            state.silent,
            (on) => session.setSilent(on),
            t('remote_silence_desc'),
          )}
          {row(t('remote_lock_at_end'), prefs.lockAtEnd, (on) => void setLockAtEnd(on))}
          {powerPlan ? (
            <div className="remote-menu-row">
              <span>
                {t(
                  powerPlan.action === 'restart' ? 'remote_plan_restart' : 'remote_plan_shutdown',
                  {
                    time: clock(powerPlan.at - performance.now()),
                  },
                )}
              </span>
              <button type="button" onClick={() => session.cancelPower()}>
                {t('remote_plan_cancel')}
              </button>
            </div>
          ) : (
            <>
              {powerPlan === null && (
                <div className="remote-menu-row">
                  <span>{t('remote_power_when')}</span>
                  <Sel
                    value={String(delay)}
                    options={POWER_DELAYS.map((minutes) => ({
                      value: String(minutes),
                      label: minutes ? t('remote_power_after', { minutes }) : t('remote_power_now'),
                    }))}
                    onChange={(minutes) => setDelay(Number(minutes))}
                  />
                </div>
              )}
              <div className="remote-menu-row">
                <button type="button" onClick={() => void power('restart')}>
                  {t('remote_restart')}
                </button>
                <button type="button" onClick={() => void power('shutdown')}>
                  {t('remote_shutdown')}
                </button>
              </div>
            </>
          )}
        </>
      )}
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
