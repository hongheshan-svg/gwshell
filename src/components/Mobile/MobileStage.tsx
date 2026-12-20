import React, { useCallback, useEffect, useRef } from 'react';
import type { RemoteMessage } from '../../lib/remoteDesktop/input';
import {
  TouchRecogniser,
  type TouchAction,
  type TouchMode,
  type TouchPoint,
} from '../../lib/remoteDesktop/touch';
import {
  clampView,
  keepInView,
  movePointer,
  NO_ZOOM,
  panBy,
  pictureAt,
  scrollLines,
  stageAt,
  zoomAbout,
  type View,
} from '../../lib/remoteDesktop/touchView';

/** The pointer stays this far inside the stage when the picture is enlarged. */
const MARGIN = 40;
const TICK_MS = 100;

/** The remote picture, moved and clicked with fingers. */
export const MobileStage: React.FC<{
  canvas: HTMLCanvasElement;
  mode: TouchMode;
  /** Nothing goes out; one finger moves the picture instead. */
  viewOnly: boolean;
  send: (message: RemoteMessage) => void;
  /** A key or a click went out: modifiers meant for one of them let go. */
  onUsed: () => void;
  /** Everything held was let go, modifiers included. */
  onRelease: () => void;
  onZoom: (scale: number) => void;
  /** Bumped to bring the picture back to the whole screen. */
  resetZoom: number;
  onTouch: () => void;
}> = ({ canvas, mode, viewOnly, send, onUsed, onRelease, onZoom, resetZoom, onTouch }) => {
  const stageRef = useRef<HTMLDivElement>(null);
  const markRef = useRef<HTMLDivElement>(null);
  const recogniser = useRef(new TouchRecogniser(mode));
  const view = useRef<View>(NO_ZOOM);
  const pointer = useRef({ x: 0.5, y: 0.5 });
  /** The host's pointer is where the marker is. */
  const placed = useRef(false);
  // The latest, for handlers that are set up once.
  const live = useRef({ viewOnly, send, onUsed, onRelease, onZoom, onTouch });
  live.current = { viewOnly, send, onUsed, onRelease, onZoom, onTouch };

  const sizes = useCallback(() => {
    const rect = stageRef.current?.getBoundingClientRect();
    return {
      rect,
      stage: { width: rect?.width ?? 0, height: rect?.height ?? 0 },
      video: { width: canvas.width, height: canvas.height },
    };
  }, [canvas]);

  /** Draws the zoom, and the marker for where the pointer is. */
  const paint = useCallback(() => {
    const { scale, x, y } = view.current;
    canvas.style.transformOrigin = '0 0';
    canvas.style.transform = `translate(${x}px, ${y}px) scale(${scale})`;
    const { stage, video } = sizes();
    const spot = stageAt(view.current, stage, video, pointer.current);
    const mark = markRef.current;
    if (mark && spot) mark.style.transform = `translate(${spot.x}px, ${spot.y}px)`;
  }, [canvas, sizes]);

  const setView = useCallback(
    (next: View) => {
      const changed = next.scale !== view.current.scale;
      view.current = next;
      paint();
      if (changed) live.current.onZoom(next.scale);
    },
    [paint],
  );

  const aim = useCallback(
    (at: { x: number; y: number }) => {
      pointer.current = at;
      const { stage, video } = sizes();
      setView(keepInView(view.current, stage, video, at, MARGIN));
      live.current.send({ t: 'mouse_move', view: 0, ...at });
    },
    [setView, sizes],
  );

  const apply = useCallback(
    (actions: TouchAction[]) => {
      const { stage, video } = sizes();
      const { send: out, viewOnly: looking } = live.current;
      for (const action of actions) {
        if (action.t === 'move') {
          if (looking) setView(panBy(view.current, action.dx, action.dy, stage));
          else aim(movePointer(pointer.current, action.dx, action.dy, view.current, stage, video));
        } else if (action.t === 'point') {
          const at = pictureAt(view.current, stage, video, action.x, action.y);
          if (at && !looking) aim(at);
        } else if (action.t === 'button') {
          if (looking) continue;
          out({ t: 'mouse_button', button: action.button, down: action.down });
          if (!action.down) live.current.onUsed();
        } else if (action.t === 'scroll') {
          if (!looking) out({ t: 'scroll', ...scrollLines(action.dx, action.dy) });
        } else if (action.t === 'zoom') {
          setView(zoomAbout(view.current, action.factor, action.x, action.y, stage));
        } else {
          setView(panBy(view.current, action.dx, action.dy, stage));
        }
      }
    },
    [aim, setView, sizes],
  );

  const release = useCallback(() => {
    apply(recogniser.current.cancel());
    live.current.send({ t: 'release_all' });
    live.current.onRelease();
  }, [apply]);

  useEffect(() => {
    apply(recogniser.current.setMode(mode));
  }, [mode, apply]);

  useEffect(() => {
    const stage = stageRef.current;
    if (!stage) return;
    stage.prepend(canvas);
    return () => {
      canvas.style.transform = '';
      if (canvas.parentElement === stage) stage.removeChild(canvas);
    };
  }, [canvas]);

  useEffect(() => {
    setView(NO_ZOOM);
  }, [resetZoom, setView]);

  // The window turns or the keyboard comes: what was in reach must stay so.
  useEffect(() => {
    const stage = stageRef.current;
    if (!stage) return;
    const watch = new ResizeObserver(() => {
      const size = sizes();
      setView(
        keepInView(
          clampView(view.current, size.stage),
          size.stage,
          size.video,
          pointer.current,
          MARGIN,
        ),
      );
    });
    watch.observe(stage);
    return () => watch.disconnect();
  }, [setView, sizes]);

  // Held fingers and keys must not outlive the screen.
  useEffect(() => {
    const hidden = () => document.visibilityState === 'hidden' && release();
    document.addEventListener('visibilitychange', hidden);
    window.addEventListener('pagehide', release);
    window.addEventListener('blur', release);
    return () => {
      document.removeEventListener('visibilitychange', hidden);
      window.removeEventListener('pagehide', release);
      window.removeEventListener('blur', release);
      release();
    };
  }, [release]);

  useEffect(() => {
    const timer = setInterval(() => apply(recogniser.current.tick(performance.now())), TICK_MS);
    return () => clearInterval(timer);
  }, [apply]);

  const point = (e: React.PointerEvent): TouchPoint => {
    const rect = stageRef.current?.getBoundingClientRect();
    return {
      id: e.pointerId,
      x: e.clientX - (rect?.left ?? 0),
      y: e.clientY - (rect?.top ?? 0),
      // Contact size where the device reports one (the mouse reports 1).
      r: Math.max(e.width, e.height) / 2,
    };
  };

  return (
    <div
      ref={stageRef}
      className="remote-stage mob-stage"
      role="application"
      onContextMenu={(e) => e.preventDefault()}
      onPointerDown={(e) => {
        e.preventDefault();
        live.current.onTouch();
        // The marker starts in the middle: the host's pointer must be there too.
        if (!placed.current && !live.current.viewOnly) {
          placed.current = true;
          aim(pointer.current);
        }
        e.currentTarget.setPointerCapture(e.pointerId);
        apply(recogniser.current.down(point(e), performance.now()));
      }}
      onPointerMove={(e) => apply(recogniser.current.move(point(e), performance.now()))}
      onPointerUp={(e) => apply(recogniser.current.up(e.pointerId, performance.now()))}
      onPointerCancel={() => apply(recogniser.current.cancel())}
    >
      <div ref={markRef} className="mob-pointer" aria-hidden="true" />
    </div>
  );
};
