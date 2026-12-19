import React, { useEffect, useRef } from 'react';
import { useTranslation } from 'react-i18next';
import { Eraser, Pencil } from 'lucide-react';
import { pointerPosition, type RemoteMessage } from '../../lib/remoteDesktop/input';

export interface Pen {
  /** 0xRRGGBB. */
  color: number;
  /** As a fraction of the display's width. */
  width: number;
}

const COLORS = [0xef4444, 0xfacc15, 0x22c55e, 0x3b82f6, 0xffffff];
const PEN_WIDTH = 0.003;
const SEND_EVERY_MS = 30;
/** Until the picture surely shows the stroke itself. */
const ECHO_MS = 700;

const css = (color: number) => `#${color.toString(16).padStart(6, '0')}`;
const newId = () => crypto.getRandomValues(new Uint32Array(1))[0];

/**
 * Takes the pointer for drawing on the remote screen. The strokes come back
 * within the picture; until then they are drawn here, so the pen never lags.
 */
export const RemotePen: React.FC<{
  pen: Pen;
  canvas: HTMLCanvasElement;
  view: number;
  send: (message: RemoteMessage) => void;
}> = ({ pen, canvas, view, send }) => {
  const layerRef = useRef<HTMLCanvasElement>(null);
  const stroke = useRef<{
    id: number;
    last: [x: number, y: number];
    unsent: [number, number][];
    sentAt: number;
  } | null>(null);
  const fade = useRef<ReturnType<typeof setTimeout> | null>(null);
  const penRef = useRef(pen);
  useEffect(() => {
    penRef.current = pen;
  }, [pen]);

  const flush = () => {
    const current = stroke.current;
    if (!current || current.unsent.length === 0) return;
    const points = current.unsent;
    current.unsent = [];
    current.sentAt = performance.now();
    send({ t: 'stroke', view, id: current.id, ...penRef.current, points });
  };
  useEffect(
    () => () => {
      if (fade.current) clearTimeout(fade.current);
    },
    [],
  );

  const wipe = () => {
    const layer = layerRef.current;
    layer?.getContext('2d')?.clearRect(0, 0, layer.width, layer.height);
  };

  const add = (e: React.PointerEvent | PointerEvent) => {
    const current = stroke.current;
    const layer = layerRef.current;
    const picture = canvas.getBoundingClientRect();
    const at = pointerPosition(e.clientX, e.clientY, picture, canvas);
    if (!current || !layer || !at) return;
    const context = layer.getContext('2d');
    const frame = layer.getBoundingClientRect();
    const scale = layer.width / frame.width;
    const here: [number, number] = [
      (e.clientX - frame.left) * scale,
      (e.clientY - frame.top) * scale,
    ];
    const shown = Math.min(picture.width, (picture.height * canvas.width) / canvas.height);
    if (context) {
      context.strokeStyle = css(pen.color);
      context.lineWidth = Math.max(1, pen.width * shown * scale);
      context.lineCap = 'round';
      context.beginPath();
      context.moveTo(
        ...(current.unsent.length === 0 && current.sentAt === 0 ? here : current.last),
      );
      context.lineTo(...here);
      context.stroke();
    }
    current.last = here;
    current.unsent.push([at.x, at.y]);
    if (performance.now() - current.sentAt > SEND_EVERY_MS) flush();
  };

  const end = () => {
    if (!stroke.current) return;
    flush();
    stroke.current = null;
    if (fade.current) clearTimeout(fade.current);
    fade.current = setTimeout(wipe, ECHO_MS);
  };

  return (
    <canvas
      ref={layerRef}
      className="remote-pen"
      onPointerDown={(e) => {
        if (e.button !== 0) return;
        const layer = e.currentTarget;
        const frame = layer.getBoundingClientRect();
        const scale = window.devicePixelRatio || 1;
        const [width, height] = [frame.width, frame.height].map((v) => Math.round(v * scale));
        // Setting the size wipes it, and with it strokes still fading.
        if (layer.width !== width || layer.height !== height) {
          layer.width = width;
          layer.height = height;
        }
        if (fade.current) clearTimeout(fade.current);
        layer.setPointerCapture(e.pointerId);
        stroke.current = { id: newId(), last: [0, 0], unsent: [], sentAt: 0 };
        add(e);
      }}
      onPointerMove={(e) => {
        if (!stroke.current) return;
        const all = e.nativeEvent.getCoalescedEvents?.() ?? [];
        (all.length > 0 ? all : [e]).forEach(add);
      }}
      onPointerUp={end}
      onPointerCancel={end}
    />
  );
};

/** The button that starts drawing, with colours and an eraser while it is on. */
export const PenTools: React.FC<{
  pen: Pen | null;
  disabled: boolean;
  onChange: (pen: Pen | null) => void;
  onClear: () => void;
}> = ({ pen, disabled, onChange, onClear }) => {
  const { t } = useTranslation();
  return (
    <>
      {pen &&
        COLORS.map((color) => (
          <button
            key={color}
            type="button"
            className="remote-pen-color"
            style={{ background: css(color) }}
            aria-pressed={pen.color === color}
            aria-label={`${t('remote_pen')} ${css(color)}`}
            onClick={() => onChange({ ...pen, color })}
          />
        ))}
      {pen && (
        <button type="button" onClick={onClear} title={t('remote_pen_clear')}>
          <Eraser size={14} />
        </button>
      )}
      <button
        type="button"
        disabled={disabled}
        aria-pressed={pen !== null}
        onClick={() => onChange(pen ? null : { color: COLORS[0], width: PEN_WIDTH })}
        title={t(disabled ? 'remote_pen_unavailable' : 'remote_pen')}
      >
        <Pencil size={14} />
      </button>
    </>
  );
};
