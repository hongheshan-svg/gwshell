import React, { useEffect, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { addPiece, type Stroke } from '../../lib/remoteDesktop/strokes';

/** The whole page of the transparent window that shows a controller's notes. */
export const NotesOverlay: React.FC<{ display: number }> = ({ display }) => {
  const canvasRef = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    const canvas = canvasRef.current;
    const context = canvas?.getContext('2d');
    if (!canvas || !context) return;
    let strokes: Stroke[] = [];
    let scheduled = false;
    const draw = () => {
      scheduled = false;
      const scale = window.devicePixelRatio || 1;
      canvas.width = Math.round(window.innerWidth * scale);
      canvas.height = Math.round(window.innerHeight * scale);
      context.lineCap = 'round';
      context.lineJoin = 'round';
      for (const { color, width, points } of strokes) {
        context.strokeStyle = `#${color.toString(16).padStart(6, '0')}`;
        context.lineWidth = Math.max(1, width * canvas.width);
        context.beginPath();
        points.forEach(([x, y], i) => {
          if (i === 0) context.moveTo(x * canvas.width, y * canvas.height);
          // Also for the first one: a single point is a dot.
          context.lineTo(x * canvas.width, y * canvas.height);
        });
        context.stroke();
      }
    };
    const schedule = () => {
      if (scheduled) return;
      scheduled = true;
      requestAnimationFrame(draw);
    };
    const load = async () => {
      strokes = await invoke<Stroke[]>('remote_notes', { display });
      schedule();
    };
    const off = listen<{ from: number; stroke: Stroke }>(`remote-note-${display}`, (e) => {
      const next = addPiece(strokes, e.payload.from, e.payload.stroke);
      // Something is missing, such as what was drawn while this page loaded.
      if (!next) {
        void load();
        return;
      }
      strokes = next;
      schedule();
    });
    void off.then(load);
    window.addEventListener('resize', schedule);
    return () => {
      window.removeEventListener('resize', schedule);
      void off.then((unlisten) => unlisten());
    };
  }, [display]);

  return <canvas ref={canvasRef} style={{ display: 'block', width: '100vw', height: '100vh' }} />;
};
