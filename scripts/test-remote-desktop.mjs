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
  new Function('exports', 'require', 'module', js)(
    m.exports,
    // Modules next to this one are real; everything else is left out.
    (name) => (name.startsWith('./') ? loadTs(path.join(path.dirname(rel), `${name}.ts`)) : {}),
    m,
  );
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
    colour: false,
    half: 0,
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

const { Pacer, shorten, splitChannels } = loadTs('src/lib/remoteDesktop/audio.ts');
/** Plays 10 ms pieces that arrive `delay(i)` seconds late; returns what came of it. */
const hear = (pieces, delay, pacer = new Pacer()) => {
  let end = 0;
  let gaps = 0;
  let spare = 0;
  for (let i = 0; i < pieces; i++) {
    const now = 1 + i * 0.01 + delay(i);
    const turn = pacer.next(now, 0.01, 0);
    if (!turn) continue;
    if (i > 0 && turn.at > end + 1e-9) gaps += 1;
    assert.ok(turn.at >= end - 1e-9, 'pieces never overlap');
    end = turn.at + (turn.short ? 0.005 : 0.01);
    spare = end - now;
  }
  return { gaps, spare, lead: pacer.lead };
};
const even = hear(1000, () => 0);
assert.equal(even.gaps, 0);
assert.ok(even.spare < 0.035, 'an even stream is hardly held back');
const burst = hear(1000, (i) => (i < 20 ? 0.2 - i * 0.01 : 0));
assert.ok(burst.gaps === 0 && burst.spare < 0.04, `a pile-up is worked off: ${burst.spare}`);
const uneven = hear(3000, (i) => (i % 40 === 39 ? 0.06 : i % 40 < 5 && i > 40 ? 0.05 - (i % 40) * 0.01 : 0)); // prettier-ignore
assert.ok(uneven.gaps < 5, `uneven arrival is ridden out: ${uneven.gaps}`);
const paused = new Pacer();
paused.next(1, 0.01, 0);
paused.next(5, 0.01, 3.99);
assert.equal(paused.lead, new Pacer().lead, 'silence is no reason to hold back more');
const quiet = new Pacer();
const first = quiet.next(1, 0.01, 0).at;
assert.ok(Math.abs(quiet.next(1.05, 0.01, 0.05).at - first - 0.06) < 1e-9, 'keeps a short silence');
assert.ok(quiet.next(1.06, 0.01, -3).at > first + 0.06, 'a new start plays from now on');
assert.deepEqual([...shorten(Float32Array.of(1, 1, 3, 3))], [1, 3]);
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

const { padState, PadTracker } = loadTs('src/lib/remoteDesktop/gamepad.ts');
const button = (value) => ({ pressed: value > 0.1, value });
const pad = (held = {}, axes = [0, 0, 0, 0]) => ({
  connected: true,
  mapping: 'standard',
  axes,
  buttons: Array.from({ length: 17 }, (_, i) => button(held[i] ?? 0)),
});
assert.deepEqual(padState(pad({ 0: 1, 7: 1, 12: 1 }, [1, 1, 0, -1])), {
  buttons: 0x1001,
  lt: 0,
  rt: 255,
  lx: 32767,
  ly: -32767,
  rx: 0,
  ry: 32767,
});
const tracker = new PadTracker();
assert.deepEqual(tracker.poll([pad()], true), [], 'an idle controller stays unplugged');
assert.equal(tracker.poll([pad({ 0: 1 })], true)[0].state.buttons, 0x1000);
assert.deepEqual(tracker.poll([pad({ 0: 1 })], true), [], 'no change, nothing to send');
assert.equal(tracker.poll([pad({ 0: 1 })], false)[0].state.buttons, 0, 'released without focus');
assert.deepEqual(tracker.poll([null], true), [{ t: 'gamepad_gone', index: 0 }]);
const padQueue = [];
const padMessage = (buttons, lx) => ({ t: 'gamepad', index: 0, state: { buttons, lx } });
[padMessage(1, 5), padMessage(1, 9), padMessage(0, 9)].forEach((m) => enqueue(padQueue, m));
assert.deepEqual(padQueue, [padMessage(1, 9), padMessage(0, 9)], 'presses survive merging');
console.log('gamepad tests passed');

const { parsePrefs, parseRules, bitrateFor, retryDelay, DEFAULT_PREFS } = loadTs(
  'src/lib/remoteDesktop/prefs.ts',
);
assert.deepEqual(parsePrefs(null), DEFAULT_PREFS);
assert.deepEqual(parsePrefs('not json'), DEFAULT_PREFS);
const saved = { display: 3, fps: 90, bitrateKbps: 8000, maxEdge: 2560, actualSize: true };
assert.deepEqual(parsePrefs(JSON.stringify(saved)), { ...DEFAULT_PREFS, ...saved, display: null });
assert.deepEqual(parsePrefs('{"fps":7,"bitrateKbps":1e9,"maxEdge":5}'), DEFAULT_PREFS);
assert.equal(bitrateFor({ bitrateKbps: null, maxEdge: 1920 }), 15_000);
assert.equal(bitrateFor({ bitrateKbps: 3000, maxEdge: 1920 }), 3000);

assert.equal(retryDelay(0, null, false), 1000);
assert.equal(retryDelay(14, 'timed out', false), 4000);
assert.equal(retryDelay(15, null, false), null, 'gives up in the end');
assert.equal(retryDelay(15, null, true), 4000, 'a restart takes longer');
assert.equal(retryDelay(0, 'wrong_password', true), null);

const rule = { id: 'a', localPort: 8080, host: 'db', port: 5432, enabled: true };
const badRules = [null, { ...rule, port: 0 }, { ...rule, localPort: '1' }, { ...rule, host: '' }];
assert.deepEqual(parseRules(JSON.stringify([rule, ...badRules])), [rule]);
assert.deepEqual(parseRules('{}'), []);
console.log('remote preference tests passed');

const { freeName, speedOf } = loadTs('src/lib/remoteDesktop/transfers.ts');
assert.equal(freeName('a.txt', ['b.txt']), 'a.txt');
assert.equal(freeName('a.txt', ['A.TXT', 'a (1).txt']), 'a (2).txt');
assert.equal(freeName('.env', ['.env']), '.env (1)', 'a leading dot is no extension');
assert.equal(speedOf([]), 0);
assert.equal(speedOf([{ at: 0, done: 0 }, { at: 500, done: 1000 }]), 2000); // prettier-ignore
console.log('remote transfer tests passed');

const { comboLabel, parseCombos } = loadTs('src/lib/remoteDesktop/combos.ts');
assert.equal(comboLabel(['ControlLeft', 'ShiftLeft', 'KeyA'], false), 'Ctrl+Shift+A');
assert.equal(comboLabel(['MetaLeft', 'Digit3'], true), '⌘ 3');
assert.equal(comboLabel(['F5'], false), 'F5');
assert.deepEqual(parseCombos('[["MetaLeft","KeyL"],[],["<b>"],[1],"KeyA"]'), [['MetaLeft', 'KeyL']]); // prettier-ignore
assert.deepEqual(parseCombos('{'), []);
assert.equal(retryDelay(0, 'no_answer', true), null, 'asking again would only bother people');
console.log('remote key combination tests passed');

const { addPiece } = loadTs('src/lib/remoteDesktop/strokes.ts');
const piece = (...points) => ({ id: 1, color: 0, width: 0.01, points });
const one = addPiece([], 0, piece([0, 0], [1, 1]));
assert.deepEqual(addPiece(one, 2, piece([2, 2]))[0].points, [[0, 0], [1, 1], [2, 2]]); // prettier-ignore
assert.equal(addPiece(one, 0, piece([0, 0])), one, 'a piece that came before changes nothing');
assert.equal(addPiece(one, 5, piece([9, 9])), null, 'a gap means loading everything again');
assert.equal(addPiece([], 1, piece([9, 9])), null);

const { sameDisplay } = loadTs('src/lib/remoteDesktop/windows.ts');
const screen = (id, name) => ({ id, name, width: 1920, height: 1080, primary: false });
assert.equal(sameDisplay(screen(2, 'B'), [screen(1, 'B'), screen(2, 'A')]).id, 1);
assert.equal(sameDisplay(screen(2, 'B'), [screen(1, 'B'), screen(2, 'B')]).id, 2);
assert.equal(sameDisplay(screen(2, 'B'), [screen(1, 'A')]), undefined);
console.log('remote window and drawing tests passed');

const { actionFor, DEFAULT_SHORTCUTS, isShortcut, parseShortcuts } = loadTs(
  'src/lib/remoteDesktop/shortcuts.ts',
);
const chord = { ctrlKey: true, altKey: true, shiftKey: true, metaKey: false };
assert.equal(actionFor({ ...chord, code: 'KeyF' }, DEFAULT_SHORTCUTS), 'fullscreen');
assert.equal(actionFor({ ...chord, metaKey: true, code: 'KeyF' }, DEFAULT_SHORTCUTS), null);
assert.equal(actionFor({ ...chord, shiftKey: false, code: 'KeyF' }, DEFAULT_SHORTCUTS), null);
assert.equal(isShortcut(['KeyF']), false, 'typing must not trigger anything');
assert.equal(isShortcut(['ControlLeft', 'AltLeft']), false);
const changed = parseShortcuts('{"pen":[],"mini":["KeyM"],"toolbar":["AltLeft","KeyT"]}');
assert.deepEqual(changed.pen, []);
assert.deepEqual(changed.mini, DEFAULT_SHORTCUTS.mini, 'one without a modifier is ignored');
assert.deepEqual(changed.toolbar, ['AltLeft', 'KeyT']);
assert.deepEqual(parseShortcuts('nonsense'), DEFAULT_SHORTCUTS);

const { chooseSize } = loadTs('src/lib/remoteDesktop/prefs.ts');
const modes = { original: [1920, 1080], sizes: [[3840, 2160], [2560, 1600], [2560, 1440], [1920, 1080], [1024, 768]] }; // prettier-ignore
assert.deepEqual(chooseSize('', modes, [2560, 1440]), [1920, 1080]);
assert.deepEqual(chooseSize('1024x768', modes, [2560, 1440]), [1024, 768]);
assert.deepEqual(chooseSize('1x1', modes, [2560, 1440]), [1920, 1080], 'gone meanwhile');
assert.deepEqual(chooseSize('fit', modes, [2560, 1440]), [2560, 1440]);
assert.deepEqual(chooseSize('fit', modes, [2880, 1800]), [2560, 1600], 'the shape comes first');
assert.deepEqual(chooseSize('fit', { original: [1920, 1080], sizes: [] }, [800, 600]), [1920, 1080]); // prettier-ignore
assert.equal(parsePrefs('{"hostSize":"fit"}').hostSize, 'fit');
assert.equal(parsePrefs('{"hostSize":"<b>"}').hostSize, '');

const { nextZoom } = loadTs('src/lib/remoteDesktop/prefs.ts');
assert.deepEqual([nextZoom(1, -1), nextZoom(1, 1), nextZoom(4, 1)], [1, 1.25, 4]);
assert.equal(parsePrefs('{"mouseSpeed":99}').mouseSpeed, 1);
assert.equal(parsePrefs('{"mouseSpeed":2,"relayOnly":true}').relayOnly, true);
const both = parsePrefs('{"directOnly":true,"relayOnly":true}');
assert.deepEqual([both.directOnly, both.relayOnly], [false, true], 'one excludes the other');
assert.equal(parsePrefs('{"directOnly":true}').directOnly, true);
assert.equal(parsePrefs(null).directOnly, false);
assert.equal(retryDelay(0, 'no_direct_path', false), null);

// The same cases as in nearby.rs.
const { isDirectAddress } = loadTs('src/lib/remoteDesktop/prefs.ts');
for (const good of [
  ' 203.0.113.5 ',
  '203.0.113.5:9000',
  'my-pc.tail1234.ts.net',
  'home.example.com:9000',
  '2001:db8::5',
  '::1',
  '[2001:db8::5]',
  '[2001:db8::5]:9000',
]) {
  assert.equal(isDirectAddress(good), true, good);
}
for (const bad of ['', 'https://a.example', 'a b', 'a:0', 'a:65535', 'a:x', '[a]:1', '[::1]x']) {
  assert.equal(isDirectAddress(bad), false, bad);
}
console.log('remote shortcut tests passed');

const { Lasting, smallerEdge } = loadTs('src/lib/remoteDesktop/prefs.ts');
assert.deepEqual([5120, 3840, 2000, 1280].map(smallerEdge), [3840, 2560, 1920, null]);
const slow = new Lasting();
const seconds = (text) => [...text].map((c) => slow.add(c === 'x'));
assert.equal(seconds('xxxx......').includes(true), false, 'a burst is no reason');
assert.equal(seconds('xx.x..xx.x').at(-1), true);
slow.reset();
assert.equal(slow.add(true), false);
assert.equal(parsePrefs('{"miniOpacity":0}').miniOpacity, 1, 'it could not be found again');
assert.equal(parsePrefs('{"miniOpacity":0.5}').miniOpacity, 0.5);

const { dropPoint } = loadTs('src/lib/remoteDesktop/drop.ts');
assert.deepEqual(dropPoint({ x: 100, y: 40 }, 2, true), { x: 100, y: 40 });
assert.deepEqual(dropPoint({ x: 100, y: 40 }, 2, false), { x: 50, y: 20 });
console.log('remote trouble tests passed');

const { parseHistory } = loadTs('src/lib/remoteDesktop/history.ts');
const past = { id: 'a', name: 'x.txt', upload: true, size: 3, at: 5 };
assert.deepEqual(parseHistory(JSON.stringify([past, { id: 'b' }, null])), [past]);
assert.deepEqual(parseHistory('{'), []);
assert.equal(parsePrefs('{"volume":0}').volume, 0);
assert.equal(parsePrefs('{"volume":7}').volume, 1);
assert.equal(retryDelay(0, 'idle', false), null);

const { titleFor } = loadTs('src/lib/remoteDesktop/recording.ts');
assert.equal(titleFor('PC', new Date(2026, 0, 2, 3, 4, 5)), 'PC 2026-01-02 03.04.05');

// Programs of the remote computer.
{
  const apps = loadTs('src/lib/remoteDesktop/apps.ts');
  const app = (n) => ({ id: `id${n}`, name: `App ${n}` });
  assert.deepEqual(apps.parseFavourites(null), []);
  assert.deepEqual(apps.parseFavourites('not json'), []);
  assert.deepEqual(apps.parseFavourites('{"id":"a"}'), [], 'not a list');
  const messy = JSON.stringify([
    app(1),
    app(1),
    { id: '', name: 'No id' },
    { id: 'x', name: '   ' },
    { id: 'y' },
    { id: 'z'.repeat(65), name: 'Long id' },
    { id: 'w', name: 'n'.repeat(81) },
    null,
    'text',
    { ...app(2), extra: 'dropped' },
  ]);
  assert.deepEqual(apps.parseFavourites(messy), [app(1), app(2)]);
  const many = JSON.stringify(Array.from({ length: 100 }, (_, n) => app(n)));
  assert.equal(apps.parseFavourites(many).length, apps.MAX_FAVOURITES);

  let list = [];
  list = apps.toggleFavourite(list, app(1));
  assert.deepEqual(list, [app(1)]);
  assert.deepEqual(apps.toggleFavourite(list, app(1)), [], 'again removes it');
  let full = Array.from({ length: apps.MAX_FAVOURITES }, (_, n) => app(n));
  assert.equal(apps.toggleFavourite(full, app(99)), full, 'a full list stays as it is');
  assert.equal(apps.toggleFavourite(full, app(3)).length, apps.MAX_FAVOURITES - 1);

  const all = [
    { id: 'a', name: 'Calculator' },
    { id: 'b', name: 'Text Editor' },
    { id: 'c', name: 'Terminal' },
  ];
  assert.deepEqual(
    apps.filterApps(all, '', []).map((a) => a.id),
    ['a', 'b', 'c'],
  );
  assert.deepEqual(
    apps.filterApps(all, ' TE  ', []).map((a) => a.id),
    ['b', 'c'],
    'every word, any case',
  );
  assert.deepEqual(
    apps.filterApps(all, 'text edit', []).map((a) => a.id),
    ['b'],
  );
  assert.deepEqual(apps.filterApps(all, 'zzz', []), []);
  assert.deepEqual(
    apps.filterApps(all, '', [all[2]]).map((a) => a.id),
    ['c', 'a', 'b'],
    'favourites first',
  );

  // A wish is used once and only for its own tab.
  apps.wishToStart('tab1', 'id1');
  assert.equal(apps.takeWish('tab2'), null);
  assert.equal(apps.takeWish('tab1'), 'id1');
  assert.equal(apps.takeWish('tab1'), null);

  const up = { status: 'connected', apps: true, watching: false, viewOnly: false, locked: false };
  assert.equal(apps.readyToStart(up), true);
  for (const change of [
    { status: 'connecting' },
    { apps: false },
    { watching: true },
    { viewOnly: true },
    { locked: true },
  ]) {
    assert.equal(apps.readyToStart({ ...up, ...change }), false, JSON.stringify(change));
  }
}
// Colour pictures: the mark in the top bit of the first byte, as in
// VideoHeader::encode.
const tinted = new Uint8Array(20);
const tintedView = new DataView(tinted.buffer);
tintedView.setUint8(0, 0x81);
tintedView.setUint8(1, 1);
tintedView.setUint32(2, 41);
tintedView.setUint16(14, 1920);
tintedView.setUint16(16, 1080);
const tint = parseFrame(tinted.buffer);
assert.equal(tint.colour, true);
assert.equal(tint.codec, 'h264');
assert.deepEqual([tint.sequence, tint.width, tint.height], [41, 1920, 1080]);
assert.equal(tint.half, 0, 'one picture holding both, as before');
// Halves: bits 4 and 5 of the second byte, beside the view and keyframe bits.
for (const half of [1, 2]) {
  tintedView.setUint8(1, 1 | (3 << 1) | (half << 4));
  const part = parseFrame(tinted.buffer);
  assert.deepEqual([part.colour, part.half, part.keyframe], [true, half, true]);
  assert.equal(part.sequence, 41);
}
assert.equal(parseFrame(new Uint8Array(30).fill(0x89).buffer), null, 'mark and unknown codec');

const { ColourPairing, TintAssembly, splitTint, combine, matrixOf, BT709, BT601 } = loadTs(
  'src/lib/remoteDesktop/colour.ts',
);
{
  const pairing = new ColourPairing();
  // Colour first, or of an older picture: not applied.
  assert.equal(pairing.colourArrived(5), false, 'no main picture yet');
  pairing.mainArrived(5);
  assert.equal(pairing.ready(), false, 'nothing to combine yet');
  pairing.mainShown(5);
  assert.equal(pairing.colourArrived(4), false, 'of an older picture');
  assert.equal(pairing.ready(), false);
  assert.equal(pairing.colourArrived(5), true);
  assert.equal(pairing.ready(), true);
  // A newer picture arrives while the colour is on its way or waiting.
  pairing.mainArrived(6);
  assert.equal(pairing.ready(), false, 'the colour is of the old picture');
  assert.equal(pairing.colourArrived(5), false);
  // Shown late: the colour arrived but the picture it is of is not painted.
  assert.equal(pairing.colourArrived(6), true);
  assert.equal(pairing.ready(), false, 'still showing 5');
  pairing.mainShown(6);
  assert.equal(pairing.ready(), true);
  pairing.spent();
  assert.equal(pairing.ready(), false, 'applied once');
  // The sequence wraps.
  pairing.mainArrived(0);
  pairing.mainShown(0);
  assert.equal(pairing.colourArrived(0), true);
  assert.equal(pairing.ready(), true);
  pairing.reset();
  assert.equal(pairing.ready(), false);
}
{
  // Two halves of one picture, in either order, and never of two pictures.
  const part = (n) => ({ width: 4, height: 2, stride: 4, luma: new Uint8Array(8).fill(n) });
  const assembly = new TintAssembly();
  assert.equal(assembly.add(7, 1, part(1)), null, 'U alone');
  const both = assembly.add(7, 2, part(2));
  assert.deepEqual([both.u.luma[0], both.v.luma[0]], [1, 2]);
  assert.equal(assembly.add(8, 2, part(2)), null, 'V first');
  assert.equal(assembly.add(7, 1, part(1)), null, 'U of an older picture is dropped');
  assert.equal(assembly.add(9, 1, part(1)), null, 'a newer picture replaces the half');
  assert.equal(assembly.add(8, 2, part(2)), null, 'V of the older one is not the partner of 9');
  assert.equal(assembly.add(9, 2, part(2)).v.luma[0], 2);
  // Not mixed up when the halves of two pictures alternate.
  assert.equal(assembly.add(10, 1, part(1)), null);
  assert.equal(assembly.add(11, 2, part(2)), null);
  assert.equal(assembly.add(11, 1, part(1)).u.luma[0], 1);
  assert.equal(assembly.add(12, 3, part(3)), null, 'no such half');
  // One picture of twice the height splits into U above V, rows with padding.
  const whole = {
    width: 3,
    height: 4,
    stride: 5,
    luma: Uint8Array.from({ length: 20 }, (_, i) => i),
  };
  const { u, v } = splitTint(whole);
  assert.deepEqual([u.height, v.height, u.stride, v.stride], [2, 2, 5, 5]);
  assert.deepEqual([...u.luma], [...whole.luma.slice(0, 10)]);
  assert.deepEqual([...v.luma], [...whole.luma.slice(10, 20)]);
  assert.equal(assembly.add(2, 0, whole).v.luma[0], 10, 'whole pictures need no partner');
}
assert.equal(matrixOf('bt709'), BT709);
assert.equal(matrixOf(undefined), BT709);
assert.equal(matrixOf('smpte170m'), BT601);

{
  // What the host does (squeeze in host/colour.rs) and a decoder does, by
  // the book, to check that the shader's maths undoes it.
  const clamp8 = (v) => Math.min(255, Math.max(0, v));
  const squeeze = (c) => 16 + Math.floor(((c - 16) * 219 + 112) / 224);
  const forward = ([r, g, b], { kr, kb }) => {
    const kg = 1 - kr - kb;
    const y = kr * r + kg * g + kb * b;
    return [y, (b - y) / (2 * (1 - kb)), (r - y) / (2 * (1 - kr))];
  };
  const toLimited = ([y, cb, cr]) => [
    Math.round(16 + 219 * y),
    clamp8(Math.round(128 + 224 * cb)),
    clamp8(Math.round(128 + 224 * cr)),
  ];
  const decoded = ([y, cb, cr], { kr, kb }) => {
    const kg = 1 - kr - kb;
    const [Y, U, V] = [(y - 16) / 219, (cb - 128) / 224, (cr - 128) / 224];
    const r = Y + 2 * (1 - kr) * V;
    const b = Y + 2 * (1 - kb) * U;
    return [r, (Y - kr * r - kb * b) / kg, b];
  };
  for (const matrix of [BT709, BT601]) {
    for (const rgb of [
      [0.9, 0.2, 0.1],
      [0.1, 0.3, 0.9],
      [0.5, 0.5, 0.5],
      [0.8, 0.8, 0.2],
      [0.2, 0.6, 0.3],
    ]) {
      const [y, cb, cr] = toLimited(forward(rgb, matrix));
      // The main picture lost its colour: here, a gray of the same luma.
      const main = decoded([y, 128, 128], matrix);
      const level = (c) => squeeze(c) / 255;
      const got = combine(main, level(cb), level(cr), matrix);
      got.forEach((c, i) => assert.ok(Math.abs(c - rgb[i]) < 0.012, `${rgb} ${got} ${i}`));
    }
  }
  // Without colour (gray picture) the main one is unchanged.
  const gray = combine([0.4, 0.4, 0.4], 125.5 / 255, 125.5 / 255);
  gray.forEach((c) => assert.ok(Math.abs(c - 0.4) < 1e-9));
}
console.log('remote colour tests passed');
assert.equal(parsePrefs(null).trueColour, true, 'on unless switched off');
assert.equal(parsePrefs('{"trueColour":false}').trueColour, false);

// Confirming on this computer before a saved unlock password is used.
{
  const p = loadTs('src/lib/remoteDesktop/presence.ts');
  assert.equal(p.presenceFailure('presence_cancelled'), 'cancelled');
  assert.equal(p.presenceFailure('presence_unavailable'), 'unavailable');
  assert.equal(p.presenceFailure('presence_timeout'), 'timeout');
  assert.equal(p.presenceFailure('being_controlled'), 'controlled');
  assert.equal(p.presenceFailure('something else'), null);

  const ready = { first: true, saved: true, possible: true, idle: true };
  assert.equal(p.mayUnlockAutomatically({ ...ready, confirmOn: false, inFront: false }), true);
  assert.equal(p.mayUnlockAutomatically({ ...ready, confirmOn: true, inFront: true }), true);
  // Background tab or unfocused window: no prompt out of nowhere.
  assert.equal(p.mayUnlockAutomatically({ ...ready, confirmOn: true, inFront: false }), false);
  // Only once: a cancelled prompt is not shown again by itself.
  const again = { ...ready, first: false, confirmOn: true, inFront: true };
  assert.equal(p.mayUnlockAutomatically(again), false);
  assert.equal(
    p.mayUnlockAutomatically({ ...ready, saved: false, confirmOn: true, inFront: true }),
    false,
  );
}
{
  const { floatToPcm, canUseMic } = loadTs('src/lib/remoteDesktop/mic.ts');
  // 16-bit little-endian, clipped instead of wrapping around.
  const pcm = floatToPcm(Float32Array.from([0, 1, -1, 2, -2, 0.5]));
  const read = new DataView(pcm.buffer);
  const samples = Array.from({ length: 6 }, (_, i) => read.getInt16(i * 2, true));
  assert.deepEqual(samples, [0, 32767, -32768, 32767, -32768, 16384]);
  assert.equal(floatToPcm(new Float32Array(512)).length, 1024);
  // Offered only when the host announced it, to someone who controls.
  const ready = { mic: true, watching: false, viewOnly: false, status: 'connected' };
  assert.equal(canUseMic(ready), true);
  for (const change of [
    { mic: false },
    { watching: true },
    { viewOnly: true },
    { status: 'closed' },
  ]) {
    assert.equal(canUseMic({ ...ready, ...change }), false, JSON.stringify(change));
  }
}
console.log('remote microphone tests passed');
