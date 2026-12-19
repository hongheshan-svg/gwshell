import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { Power } from 'lucide-react';
import { clock } from '../../lib/remoteDesktop/clock';
import type { PowerAction } from '../../lib/remoteDesktop/input';

/** A visitor has told this computer to go off later: say so, and offer to stop it. */
export function RemotePowerPlan() {
  const { t } = useTranslation();
  const [plan, setPlan] = useState<{ action: PowerAction; at: number } | null>(null);
  const [now, setNow] = useState(() => performance.now());

  useEffect(() => {
    let latest = 0;
    const refresh = async () => {
      const turn = ++latest;
      const next = await invoke<{ action: PowerAction; left_ms: number } | null>(
        'remote_host_power_plan',
      ).catch(() => null);
      if (turn !== latest) return;
      setNow(performance.now());
      setPlan(next && { action: next.action, at: performance.now() + next.left_ms });
    };
    void refresh();
    const off = listen('remote-host-changed', () => void refresh());
    return () => {
      latest = -1;
      void off.then((unlisten) => unlisten());
    };
  }, []);

  useEffect(() => {
    if (!plan) return;
    const timer = setInterval(() => setNow(performance.now()), 1000);
    return () => clearInterval(timer);
  }, [plan]);

  if (!plan) return null;
  const text = plan.action === 'restart' ? 'remote_plan_restart_here' : 'remote_plan_shutdown_here';
  return (
    <div className="remote-visitor remote-power-plan" role="alert">
      <Power size={14} />
      <span>{t(text, { time: clock(Math.max(0, plan.at - now)) })}</span>
      <button type="button" onClick={() => void invoke('remote_host_power_cancel')}>
        {t('remote_plan_cancel')}
      </button>
    </div>
  );
}
