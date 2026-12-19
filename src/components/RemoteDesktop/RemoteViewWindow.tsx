import React, { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { useTranslation } from 'react-i18next';
import { Maximize2 } from 'lucide-react';
import { RemoteView } from '../../lib/remoteDesktop/view';
import type { ViewSetup } from '../../lib/remoteDesktop/windows';
import { PenTools, type Pen } from './RemotePen';
import { RemoteStage } from './RemoteStage';
import '../../styles/theme.css';
import '../../styles/remote.css';

/** The whole page of a window that shows one remote display. */
export const RemoteViewWindow: React.FC<{ setup: ViewSetup }> = ({ setup }) => {
  const { t } = useTranslation();
  const [view] = useState(() => new RemoteView(setup));
  const state = useSyncExternalStore(view.subscribe, view.snapshot);
  const stageRef = useRef<HTMLDivElement>(null);
  const [pen, setPen] = useState<Pen | null>(null);

  useEffect(() => {
    void view.start();
    return () => view.stop();
  }, [view]);
  useEffect(() => stageRef.current?.focus(), []);

  const toggleFullscreen = () => {
    if (document.fullscreenElement) void document.exitFullscreen();
    else void document.documentElement.requestFullscreen();
  };

  return (
    <div className="remote-desktop remote-window">
      {!setup.mini && (
        <div className="remote-toolbar">
          <span className="remote-peer">{setup.display.name}</span>
          <span className="remote-stats">{`${state.fps} FPS`}</span>
          <PenTools
            pen={pen}
            disabled={!setup.notes || state.view === null}
            onChange={setPen}
            onClear={() => view.send({ t: 'clear_strokes' })}
          />
          <button type="button" onClick={toggleFullscreen} title={t('remote_fullscreen')}>
            <Maximize2 size={14} />
          </button>
        </div>
      )}
      <RemoteStage
        stageRef={stageRef}
        canvas={view.picture.canvas}
        view={state.view ?? 0}
        remoteMac={setup.remoteMac}
        actualSize={false}
        label={setup.display.name}
        pen={pen}
        send={view.send}
      />
      {(state.view === null || !state.hasPicture) && (
        <div className="remote-overlay">
          <span role="status">
            {t(
              state.problem ??
                (state.view === null ? 'remote_connecting' : 'remote_waiting_picture'),
            )}
          </span>
        </div>
      )}
    </div>
  );
};
