import React, { useCallback, useEffect } from 'react';
import {
  keyMessages,
  LOCAL_MAC,
  pointerPosition,
  wheelLines,
  type RemoteMessage,
} from '../../lib/remoteDesktop/input';
import { actionFor, type Action, type Shortcuts } from '../../lib/remoteDesktop/shortcuts';
import type { Pen } from '../../lib/remoteDesktop/strokes';
import { RemotePen } from './RemotePen';

const BUTTONS = ['left', 'middle', 'right', 'back', 'forward'] as const; // eslint-disable-line no-restricted-syntax -- literal tuple

/** A remote picture that takes mouse and keyboard. */
export const RemoteStage: React.FC<{
  stageRef: React.RefObject<HTMLDivElement | null>;
  canvas: HTMLCanvasElement;
  /** Which of the connection's pictures this is. */
  view: number;
  remoteMac: boolean;
  actualSize: boolean;
  label: string;
  pen: Pen | null;
  shortcuts: Shortcuts;
  send: (message: RemoteMessage) => void;
  onPress?: () => void;
  onAction: (action: Action) => void;
}> = ({
  stageRef,
  canvas,
  view,
  remoteMac,
  actualSize,
  label,
  pen,
  shortcuts,
  send,
  onPress,
  onAction,
}) => {
  useEffect(() => {
    const stage = stageRef.current;
    if (!stage) return;
    stage.prepend(canvas);
    return () => {
      if (canvas.parentElement === stage) stage.removeChild(canvas);
    };
  }, [canvas, stageRef]);

  // Native listeners: React registers wheel as passive, and preventDefault is
  // needed to keep the page from scrolling or zooming.
  useEffect(() => {
    const stage = stageRef.current;
    if (!stage) return;
    const onWheel = (e: WheelEvent) => {
      e.preventDefault();
      send({
        t: 'scroll',
        dx: wheelLines(e.deltaX, e.deltaMode),
        dy: wheelLines(e.deltaY, e.deltaMode),
      });
    };
    stage.addEventListener('wheel', onWheel, { passive: false });
    return () => stage.removeEventListener('wheel', onWheel);
  }, [send, stageRef]);

  const move = useCallback(
    (e: React.PointerEvent) => {
      const stage = stageRef.current;
      if (!stage) return;
      if (document.pointerLockElement === stage) {
        if (e.movementX !== 0 || e.movementY !== 0) {
          send({ t: 'mouse_delta', dx: e.movementX, dy: e.movementY });
        }
        return;
      }
      const frame = stage.getBoundingClientRect();
      if (stage.dataset.actual !== undefined) {
        // Larger than the window: the picture follows the pointer.
        const along = (at: number, length: number) => Math.min(1, Math.max(0, at / length));
        stage.scrollLeft =
          along(e.clientX - frame.left, frame.width) * (stage.scrollWidth - stage.clientWidth);
        stage.scrollTop =
          along(e.clientY - frame.top, frame.height) * (stage.scrollHeight - stage.clientHeight);
      }
      const at = pointerPosition(e.clientX, e.clientY, canvas.getBoundingClientRect(), canvas);
      if (at) send({ t: 'mouse_move', view, ...at });
    },
    [canvas, send, stageRef, view],
  );

  const press = (e: React.PointerEvent, down: boolean) => {
    const button = BUTTONS[e.button];
    if (!button) return;
    e.preventDefault();
    const stage = stageRef.current;
    if (down) {
      onPress?.();
      stage?.focus();
      // Keep receiving the drag, and its release, outside the picture.
      if (document.pointerLockElement !== stage) stage?.setPointerCapture(e.pointerId);
    }
    move(e);
    send({ t: 'mouse_button', button, down });
  };

  const key = (e: React.KeyboardEvent, down: boolean) => {
    e.preventDefault();
    e.stopPropagation();
    const action = down ? actionFor(e, shortcuts) : null;
    if (action) {
      // The other side has already seen the modifiers go down.
      send({ t: 'release_all' });
      if (!e.repeat || action.startsWith('zoom')) onAction(action);
      return;
    }
    const event = { code: e.code, down, metaKey: e.metaKey };
    keyMessages(event, LOCAL_MAC, remoteMac).forEach(send);
  };

  return (
    <div
      ref={stageRef}
      className="remote-stage"
      data-remote-input
      data-actual={actualSize ? '' : undefined}
      tabIndex={0}
      role="application"
      aria-label={label}
      onPointerMove={pen ? undefined : move}
      onPointerDown={pen ? undefined : (e) => press(e, true)}
      onPointerUp={pen ? undefined : (e) => press(e, false)}
      onContextMenu={(e) => e.preventDefault()}
      onKeyDown={(e) => key(e, true)}
      onKeyUp={(e) => key(e, false)}
      onBlur={() => send({ t: 'release_all' })}
    >
      {pen && <RemotePen pen={pen} canvas={canvas} view={view} send={send} />}
    </div>
  );
};
