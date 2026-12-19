// Files dragged into the window from the system.

import { useEffect, useRef } from 'react';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { LOCAL_MAC } from './input';

/** In CSS pixels. macOS reports those already, though typed as physical ones. */
export const dropPoint = (at: { x: number; y: number }, ratio: number, mac: boolean) =>
  mac ? { x: at.x, y: at.y } : { x: at.x / ratio, y: at.y / ratio };

/** Calls back with the paths when something is dropped on what matches. */
export function useFileDrop(selector: string | null, onDrop: (paths: string[]) => void) {
  const callback = useRef(onDrop);
  useEffect(() => {
    callback.current = onDrop;
  });
  useEffect(() => {
    if (selector === null) return;
    const off = getCurrentWebview().onDragDropEvent(({ payload }) => {
      if (payload.type !== 'drop' || payload.paths.length === 0) return;
      const { x, y } = dropPoint(payload.position, window.devicePixelRatio || 1, LOCAL_MAC);
      // Whatever lies on top there gets it, and nothing below.
      if (document.elementFromPoint(x, y)?.closest(selector)) callback.current(payload.paths);
    });
    return () => {
      void off.then((unlisten) => unlisten());
    };
  }, [selector]);
}
