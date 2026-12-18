#!/usr/bin/env node
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import ts from 'typescript';

function loadTs(rel) {
  const src = fs.readFileSync(path.join(process.cwd(), rel), 'utf8');
  const js = ts.transpileModule(src, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText;
  const m = { exports: {} };
  new Function('exports', 'require', 'module', js)(m.exports, () => ({}), m);
  return m.exports;
}

const { parseFrame, codecString } = loadTs('src/lib/remoteDesktop/video.ts');
const { mapModifier, keyMessages, pointerPosition, wheelLines, enqueue, cursorCss } = loadTs(
  'src/lib/remoteDesktop/input.ts',
);

// Same layout as VideoHeader::encode in protocol.rs.
const bytes = new Uint8Array(20);
const view = new DataView(bytes.buffer);
view.setUint8(0, 2);
view.setUint8(1, 1);
view.setUint32(2, 7);
view.setBigUint64(6, 1n << 40n);
view.setUint16(14, 3840);
view.setUint16(16, 2160);
bytes.set([0xaa, 0xbb], 18);
const frame = parseFrame(bytes.buffer);
assert.deepEqual(
  { ...frame, data: [...frame.data] },
  {
    codec: 'hevc',
    keyframe: true,
    sequence: 7,
    captureUs: 2 ** 40,
    width: 3840,
    height: 2160,
    data: [0xaa, 0xbb],
  },
);
assert.equal(parseFrame(new ArrayBuffer(18)), null, 'a header without data is rejected');
assert.equal(parseFrame(new Uint8Array(30).fill(9).buffer), null, 'unknown codec is rejected');

const h264 = new Uint8Array([0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2a, 0xac, 0, 0, 0, 1, 0x68, 0xee]);
assert.equal(codecString('h264', h264), 'avc1.64002a');
// Main profile, level 5.1, with emulation-prevention bytes in the zero runs.
const hevc = new Uint8Array([
  0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00, 0x03, 0x00,
  0x00, 0x03, 0x00, 0x99, 0xa0,
]);
assert.equal(codecString('hevc', hevc), 'hvc1.1.6.L153.B0');
assert.equal(codecString('h264', new Uint8Array([0, 0, 0, 1, 0x41, 1, 2, 3])), null);

assert.equal(mapModifier('MetaLeft', true, false), 'ControlLeft');
assert.equal(mapModifier('ControlLeft', false, true), 'MetaLeft');
assert.equal(mapModifier('MetaLeft', true, true), 'MetaLeft');

// Cmd+C on a Mac: the C release is never reported, so it is sent at once.
assert.deepEqual(keyMessages({ code: 'KeyC', down: true, metaKey: true }, true, false), [
  { t: 'key', code: 'KeyC', down: true },
  { t: 'key', code: 'KeyC', down: false },
]);
assert.deepEqual(keyMessages({ code: 'MetaLeft', down: false, metaKey: false }, true, false), [
  { t: 'key', code: 'ControlLeft', down: false },
]);
assert.deepEqual(keyMessages({ code: 'KeyC', down: true, metaKey: false }, true, true), [
  { t: 'key', code: 'KeyC', down: true },
]);

// 1600x900 video in a 1000x1000 box: 218.75 px bars above and below.
const rect = { left: 0, top: 0, width: 1000, height: 1000 };
const video = { width: 1600, height: 900 };
assert.deepEqual(pointerPosition(500, 500, rect, video), { x: 0.5, y: 0.5 });
assert.deepEqual(pointerPosition(0, 218.75, rect, video), { x: 0, y: 0 });
assert.deepEqual(pointerPosition(1000, 1000, rect, video), { x: 1, y: 1 });
assert.equal(pointerPosition(1, 1, rect, { width: 0, height: 0 }), null);

assert.equal(wheelLines(80, 0), 2);
assert.equal(wheelLines(3, 1), 3);

const queue = [];
enqueue(queue, { t: 'mouse_move', x: 0, y: 0 });
enqueue(queue, { t: 'mouse_move', x: 1, y: 1 });
enqueue(queue, { t: 'mouse_button', button: 'left', down: true });
enqueue(queue, { t: 'mouse_move', x: 0.5, y: 0.5 });
enqueue(queue, { t: 'scroll', dx: 0, dy: 1 });
enqueue(queue, { t: 'scroll', dx: 0, dy: 2 });
assert.deepEqual(queue, [
  { t: 'mouse_move', x: 1, y: 1 },
  { t: 'mouse_button', button: 'left', down: true },
  { t: 'mouse_move', x: 0.5, y: 0.5 },
  { t: 'scroll', dx: 0, dy: 3 },
]);

assert.equal(cursorCss({ name: 'text' }), 'text');
assert.equal(cursorCss({ name: 'x; color: red' }), 'default');
assert.equal(
  cursorCss({ image: { png_base64: 'iVBO', x: 4, y: 9 } }),
  'url("data:image/png;base64,iVBO") 4 9, default',
);
assert.equal(cursorCss({ image: { png_base64: '") evil', x: 0, y: 0 } }), 'default');

const { scheduleAt, splitChannels } = loadTs('src/lib/remoteDesktop/audio.ts');
assert.equal(scheduleAt(10, 0), 10.04, 'restarts with a small lead after a gap');
assert.equal(scheduleAt(10, 10.06), 10.06, 'queues back to back');
assert.equal(scheduleAt(10, 10.3), null, 'drops sound that lags too far');
const sound = new DataView(new ArrayBuffer(16));
[16384, -32768, 0, 8192].forEach((s, i) => sound.setInt16(8 + i * 2, s, true));
assert.deepEqual(
  splitChannels(sound.buffer).map((c) => [...c]),
  [
    [0.5, 0],
    [-1, 0.25],
  ],
);

console.log('remote desktop tests passed');
