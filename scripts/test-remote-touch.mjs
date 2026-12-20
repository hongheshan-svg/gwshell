#!/usr/bin/env node
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import ts from 'typescript';

const dir = 'src/lib/remoteDesktop';
const cache = new Map();
/** Loads a TS file of that folder, and the ones it imports, in memory. */
function load(name) {
  if (cache.has(name)) return cache.get(name).exports;
  const src = fs.readFileSync(path.join(dir, `${name}.ts`), 'utf8');
  const js = ts.transpileModule(src, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText;
  const m = { exports: {} };
  cache.set(name, m);
  new Function('exports', 'require', 'module', 'navigator', js)(
    m.exports,
    (id) => load(id.replace(/^\.\//, '')),
    m,
    { userAgent: 'test' },
  );
  return m.exports;
}

const { TouchRecogniser, SLOP, TAP_MS, DOUBLE_MS, LONG_MS, PALM_RADIUS } = load('touch');
const view = load('touchView');
const keys = load('mobileKeys');
const mobile = load('mobile');

const left = (down) => ({ t: 'button', button: 'left', down });
const right = (down) => ({ t: 'button', button: 'right', down });
const click = [left(true), left(false)];
const finger = (id, x, y, r) => ({ id, x, y, r });

// ---- Touchpad ----

{
  // A tap is a left click, at once.
  const r = new TouchRecogniser('touchpad');
  assert.deepEqual(r.down(finger(1, 100, 100), 0), []);
  assert.deepEqual(r.up(1, 100), click);
  assert.equal(r.active, false);
}
{
  // Too long for a tap, without moving: nothing.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 100), 0);
  assert.deepEqual(r.up(1, TAP_MS + 1), []);
}
{
  // Moves below the threshold are no moves, and still a tap.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 100), 0);
  assert.deepEqual(r.move(finger(1, 100 + SLOP, 100), 20), []);
  assert.deepEqual(r.move(finger(1, 100, 100 - SLOP), 40), []);
  assert.deepEqual(r.up(1, 80), click);
}
{
  // Past the threshold the pointer follows, from where the finger began, without a jump later.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 100), 0);
  assert.deepEqual(r.move(finger(1, 130, 100), 20), [{ t: 'move', dx: 30, dy: 0 }]);
  assert.deepEqual(r.move(finger(1, 135, 110), 40), [{ t: 'move', dx: 5, dy: 10 }]);
  // Coming back within the threshold keeps it a move.
  assert.deepEqual(r.move(finger(1, 100, 100), 60), [{ t: 'move', dx: -35, dy: -10 }]);
  assert.deepEqual(r.up(1, 80), []);
}
{
  // Moving a finger is never a tap, however quick.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 0, 0), 0);
  r.move(finger(1, 50, 0), 10);
  assert.deepEqual(r.up(1, 20), []);
}
{
  // Double tap and drag: the second touch holds the button while it moves.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 100), 0);
  assert.deepEqual(r.up(1, 60), click);
  r.down(finger(2, 110, 105), 60 + DOUBLE_MS - 10);
  assert.deepEqual(r.move(finger(2, 140, 105), 400), [left(true), { t: 'move', dx: 30, dy: 0 }]);
  assert.deepEqual(r.move(finger(2, 150, 105), 420), [{ t: 'move', dx: 10, dy: 0 }]);
  assert.deepEqual(r.up(2, 500), [left(false)]);
  // A third touch after that is a new beginning.
  r.down(finger(3, 0, 0), 520);
  assert.deepEqual(r.move(finger(3, 40, 0), 540), [{ t: 'move', dx: 40, dy: 0 }]);
}
{
  // The second tap of a double tap without moving is a second click.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 100), 0);
  r.up(1, 50);
  r.down(finger(1, 100, 100), 150);
  assert.deepEqual(r.up(1, 200), click);
}
{
  // Too late, or too far away, is no double tap: moving only moves.
  for (const [at, x] of [
    [60 + DOUBLE_MS + 5, 100],
    [100, 100 + 200],
  ]) {
    const r = new TouchRecogniser('touchpad');
    r.down(finger(1, 100, 100), 0);
    r.up(1, 60);
    r.down(finger(2, x, 100), at);
    assert.deepEqual(r.move(finger(2, x + 30, 100), at + 20), [{ t: 'move', dx: 30, dy: 0 }]);
  }
}
{
  // A drag must let go on cancel, and nothing is left held.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 0, 0), 0);
  r.up(1, 40);
  r.down(finger(2, 0, 0), 100);
  r.move(finger(2, 40, 0), 120);
  assert.deepEqual(r.cancel(), [left(false)]);
  assert.equal(r.active, false);
  assert.deepEqual(r.move(finger(2, 80, 0), 140), []);
  assert.deepEqual(r.up(2, 160), []);
  // Cancel of a plain touch: no click comes of it.
  r.down(finger(3, 0, 0), 1000);
  assert.deepEqual(r.cancel(), []);
  assert.deepEqual(r.up(3, 1010), []);
}
{
  // A second finger while dragging lets go of the button and ends the gesture.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 0, 0), 0);
  r.up(1, 40);
  r.down(finger(2, 0, 0), 100);
  r.move(finger(2, 40, 0), 120);
  assert.deepEqual(r.down(finger(3, 90, 90), 130), [left(false)]);
  assert.deepEqual(r.move(finger(2, 80, 0), 140), []);
  assert.deepEqual(r.up(2, 150), []);
  assert.deepEqual(r.up(3, 160), []);
  assert.equal(r.active, false);
}
{
  // No long press in touchpad mode.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 0, 0), 0);
  assert.deepEqual(r.tick(LONG_MS * 3), []);
}

// ---- Two fingers ----

{
  // A two-finger tap is a right click.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 100), 0);
  r.down(finger(2, 160, 100), 20);
  assert.deepEqual(r.up(2, 90), [right(true), right(false)]);
  // The finger that stays does nothing, and a tap does not follow.
  assert.deepEqual(r.move(finger(1, 200, 200), 120), []);
  assert.deepEqual(r.up(1, 130), []);
  assert.equal(r.active, false);
}
{
  // Slow, it is not a tap.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 100), 0);
  r.down(finger(2, 160, 100), 20);
  assert.deepEqual(r.up(2, 20 + TAP_MS + 1), []);
}
{
  // Wobble below the threshold is still a tap.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 100), 0);
  r.down(finger(2, 160, 100), 10);
  assert.deepEqual(r.move(finger(1, 103, 102), 30), []);
  assert.deepEqual(r.move(finger(2, 162, 98), 40), []);
  assert.deepEqual(r.up(1, 60), [right(true), right(false)]);
}
{
  // Two fingers moving together scroll, by the way of their middle.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 200), 0);
  r.down(finger(2, 160, 200), 5);
  // Not yet beyond the threshold.
  assert.deepEqual(r.move(finger(1, 100, 195), 20), []);
  assert.deepEqual(r.move(finger(2, 160, 195), 22), []);
  // The fingers report one after the other: nothing is judged on half of the news.
  assert.deepEqual(r.move(finger(1, 100, 150), 40), []);
  assert.deepEqual(r.move(finger(2, 160, 150), 42), [{ t: 'scroll', dx: 0, dy: -50 }]);
  r.move(finger(1, 100, 140), 60);
  assert.deepEqual(r.move(finger(2, 160, 140), 62), [{ t: 'scroll', dx: 0, dy: -10 }]);
  // A scroll does not end in a click.
  assert.deepEqual(r.up(1, 100), []);
  assert.deepEqual(r.up(2, 110), []);
}
{
  // Pulling apart zooms around the middle, and the middle's way pans.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 200), 0);
  r.down(finger(2, 160, 200), 5);
  r.move(finger(1, 100, 200), 29);
  const out = r.move(finger(2, 220, 200), 30);
  assert.deepEqual(out, [
    { t: 'pan', dx: 30, dy: 0 },
    { t: 'zoom', factor: 2, x: 160, y: 200 },
  ]);
  // Back to half.
  r.move(finger(1, 100, 200), 49);
  assert.deepEqual(r.move(finger(2, 160, 200), 50), [
    { t: 'pan', dx: -30, dy: 0 },
    { t: 'zoom', factor: 0.5, x: 130, y: 200 },
  ]);
}
{
  // A swipe whose fingers report at different times is not a pinch.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 200), 0);
  r.down(finger(2, 160, 200), 5);
  // One finger raced ahead by 30 px: its own report alone says nothing.
  assert.deepEqual(r.move(finger(1, 130, 200), 20), []);
  assert.deepEqual(r.move(finger(2, 190, 200), 22), [{ t: 'scroll', dx: 30, dy: 0 }]);
}
{
  // Only one finger moves: when it reports again, it is judged. That is a pinch.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 200), 0);
  r.down(finger(2, 160, 200), 5);
  assert.deepEqual(r.move(finger(2, 190, 200), 20), []);
  const out = r.move(finger(2, 220, 200), 30);
  assert.equal(out.find((a) => a.t === 'zoom').factor, 2);
}
{
  // Once it is a pinch it stays one, even when the fingers then move alike; same for scroll.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 200), 0);
  r.down(finger(2, 160, 200), 5);
  r.move(finger(1, 80, 200), 20);
  r.move(finger(2, 180, 200), 21);
  r.move(finger(1, 120, 240), 30);
  const out = r.move(finger(2, 220, 240), 31);
  assert.ok(out.length > 0 && out.every((a) => a.t === 'pan' || a.t === 'zoom'));
  const s = new TouchRecogniser('touchpad');
  s.down(finger(1, 100, 200), 0);
  s.down(finger(2, 160, 200), 5);
  s.move(finger(1, 100, 150), 20);
  s.move(finger(2, 160, 150), 25);
  s.move(finger(1, 80, 150), 28);
  const spread = s.move(finger(2, 260, 150), 30);
  assert.ok(spread.length > 0 && spread.every((a) => a.t === 'scroll'));
}
{
  // A finger lifted early ends the gesture: the other one neither moves the pointer nor clicks.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 100, 200), 0);
  r.down(finger(2, 160, 200), 5);
  r.move(finger(1, 100, 150), 20);
  r.move(finger(2, 160, 150), 25);
  assert.equal(r.active, true);
  assert.deepEqual(r.up(1, 40), []);
  assert.deepEqual(r.move(finger(2, 200, 100), 50), []);
  assert.deepEqual(r.up(2, 60), []);
  assert.equal(r.active, false);
  // And a new touch afterwards is a fresh one.
  r.down(finger(3, 0, 0), 500);
  assert.deepEqual(r.up(3, 520), click);
}
{
  // The pointer was moving, then a second finger came: that is a scroll, never a right click.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 0, 0), 0);
  r.move(finger(1, 50, 0), 10);
  r.down(finger(2, 100, 0), 20);
  assert.deepEqual(r.up(2, 50), []);
  assert.deepEqual(r.up(1, 60), []);
}
{
  // Third finger: everything stops until all are up. No click, no scroll.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(1, 0, 0), 0);
  r.down(finger(2, 60, 0), 10);
  assert.deepEqual(r.down(finger(3, 120, 0), 20), []);
  assert.deepEqual(r.move(finger(1, 0, 80), 30), []);
  assert.deepEqual(r.up(3, 40), []);
  assert.deepEqual(r.up(2, 50), []);
  assert.equal(r.active, true);
  assert.deepEqual(r.up(1, 60), []);
  assert.equal(r.active, false);
}
{
  // A palm is not a finger: it neither clicks nor makes it two fingers.
  const r = new TouchRecogniser('touchpad');
  r.down(finger(9, 300, 300, PALM_RADIUS + 1), 0);
  r.down(finger(1, 100, 100, 10), 5);
  r.move(finger(9, 310, 320, PALM_RADIUS + 1), 10);
  assert.deepEqual(r.move(finger(1, 130, 100, 10), 20), [{ t: 'move', dx: 30, dy: 0 }]);
  assert.deepEqual(r.up(1, 40), []);
  assert.deepEqual(r.up(9, 50), []);
  assert.equal(r.active, false);
  // Alone, a palm does nothing at all.
  r.down(finger(8, 0, 0, 200), 100);
  assert.equal(r.active, false);
  assert.deepEqual(r.up(8, 110), []);
}
{
  // Unknown ids are ignored.
  const r = new TouchRecogniser('touchpad');
  assert.deepEqual(r.move(finger(5, 1, 1), 0), []);
  assert.deepEqual(r.up(5, 0), []);
}

// ---- Direct touch ----

{
  // A tap clicks where the finger is.
  const r = new TouchRecogniser('direct');
  r.down(finger(1, 50, 60), 0);
  assert.deepEqual(r.up(1, 80), [{ t: 'point', x: 50, y: 60 }, ...click]);
}
{
  // Long press is a right click, once; letting go then does nothing.
  const r = new TouchRecogniser('direct');
  r.down(finger(1, 50, 60), 0);
  assert.deepEqual(r.tick(LONG_MS - 1), []);
  assert.deepEqual(r.tick(LONG_MS), [{ t: 'point', x: 50, y: 60 }, right(true), right(false)]);
  assert.deepEqual(r.tick(LONG_MS + 100), []);
  assert.deepEqual(r.up(1, LONG_MS + 200), []);
  // Moving cancels the wait; moving after it fired does nothing.
  const m = new TouchRecogniser('direct');
  m.down(finger(1, 50, 60), 0);
  m.move(finger(1, 90, 60), 100);
  assert.deepEqual(m.tick(LONG_MS + 10), []);
}
{
  // Moving drags with the left button, from where it began.
  const r = new TouchRecogniser('direct');
  r.down(finger(1, 50, 60), 0);
  assert.deepEqual(r.move(finger(1, 55, 60), 10), []);
  assert.deepEqual(r.move(finger(1, 80, 60), 20), [
    { t: 'point', x: 50, y: 60 },
    left(true),
    { t: 'point', x: 80, y: 60 },
  ]);
  assert.deepEqual(r.move(finger(1, 90, 70), 30), [{ t: 'point', x: 90, y: 70 }]);
  assert.deepEqual(r.up(1, 40), [left(false)]);
}
{
  // Moving after the long press time has run out is no drag either: the press fires first.
  const r = new TouchRecogniser('direct');
  r.down(finger(1, 50, 60), 0);
  assert.deepEqual(r.move(finger(1, 90, 60), LONG_MS + 50), []);
}
{
  // Two-finger tap is a right click at the middle; two fingers scroll.
  const r = new TouchRecogniser('direct');
  r.down(finger(1, 40, 100), 0);
  r.down(finger(2, 80, 100), 10);
  assert.deepEqual(r.up(1, 60), [{ t: 'point', x: 60, y: 100 }, right(true), right(false)]);
  r.up(2, 70);
  const s = new TouchRecogniser('direct');
  s.down(finger(1, 40, 100), 0);
  s.down(finger(2, 80, 100), 10);
  s.move(finger(1, 40, 140), 30);
  assert.deepEqual(s.move(finger(2, 80, 140), 31), [{ t: 'scroll', dx: 0, dy: 40 }]);
}
{
  // Switching the mode lets go of what is held.
  const r = new TouchRecogniser('direct');
  r.down(finger(1, 0, 0), 0);
  r.move(finger(1, 40, 0), 10);
  assert.deepEqual(r.setMode('touchpad'), [left(false)]);
  assert.equal(r.mode, 'touchpad');
  assert.equal(r.active, false);
}

// ---- Zoom and coordinates ----

const stage = { width: 400, height: 800 };
const video = { width: 1920, height: 1080 };
const near = (a, b, msg) => assert.ok(Math.abs(a - b) < 1e-9, `${msg ?? ''} ${a} != ${b}`);

{
  assert.deepEqual(view.NO_ZOOM, { scale: 1, x: 0, y: 0 });
  // Limits: never smaller than the screen, never beyond the maximum.
  assert.equal(view.zoomAbout(view.NO_ZOOM, 0.2, 100, 100, stage).scale, 1);
  assert.equal(view.zoomAbout(view.NO_ZOOM, 100, 100, 100, stage).scale, view.MAX_ZOOM);
  const z = view.zoomAbout(view.NO_ZOOM, 100, 100, 100, stage);
  assert.equal(view.zoomAbout(z, 2, 100, 100, stage).scale, view.MAX_ZOOM);
  // Pan stays within the picture.
  const big = { scale: 2, x: 0, y: 0 };
  assert.deepEqual(view.panBy(big, 50, 50, stage), { scale: 2, x: 0, y: 0 });
  assert.deepEqual(view.panBy(big, -1000, -1000, stage), { scale: 2, x: -400, y: -800 });
  assert.deepEqual(view.clampView({ scale: 9, x: 5, y: -9999 }, stage), {
    scale: view.MAX_ZOOM,
    x: 0,
    y: -800 * (view.MAX_ZOOM - 1),
  });
  // Zooming back to 1 puts it back.
  assert.deepEqual(
    view.zoomAbout({ scale: 2, x: -200, y: -300 }, 0.1, 50, 50, stage),
    view.NO_ZOOM,
  );
}
{
  // Without zoom, the picture is aspect-fit, so the middle is the middle.
  const mid = view.pictureAt(view.NO_ZOOM, stage, video, 200, 400);
  near(mid.x, 0.5);
  near(mid.y, 0.5);
  // The letterbox is clamped to the edge.
  assert.equal(view.pictureAt(view.NO_ZOOM, stage, video, 200, 0).y, 0);
  // The picture is 400 x 225, from y = 287.5.
  near(view.pictureAt(view.NO_ZOOM, stage, video, 0, 287.5).x, 0);
  near(view.pictureAt(view.NO_ZOOM, stage, video, 400, 512.5).x, 1);
  assert.equal(view.pictureAt(view.NO_ZOOM, { width: 0, height: 5 }, video, 1, 1), null);
}
{
  // The point under the fingers stays under them while zooming.
  const before = view.pictureAt(view.NO_ZOOM, stage, video, 300, 450);
  const zoomed = view.zoomAbout(view.NO_ZOOM, 3, 300, 450, stage);
  const after = view.pictureAt(zoomed, stage, video, 300, 450);
  near(after.x, before.x);
  near(after.y, before.y);
  // And the mapping is the inverse of the drawing.
  for (const at of [
    { x: 0.1, y: 0.9 },
    { x: 0.5, y: 0.5 },
    { x: 0.97, y: 0.03 },
  ]) {
    const spot = view.stageAt(zoomed, stage, video, at);
    const back = view.pictureAt(zoomed, stage, video, spot.x, spot.y);
    near(back.x, at.x);
    near(back.y, at.y);
  }
  // Zoomed, the same finger movement is a smaller step of the pointer.
  const a = view.movePointer({ x: 0.5, y: 0.5 }, 40, 0, view.NO_ZOOM, stage, video);
  const b = view.movePointer({ x: 0.5, y: 0.5 }, 40, 0, zoomed, stage, video);
  near(a.x - 0.5, (40 * view.POINTER_GAIN) / 400);
  near((a.x - 0.5) / (b.x - 0.5), 3);
  assert.equal(a.y, 0.5);
  // Never out of the picture.
  const edge = view.movePointer({ x: 0.99, y: 0.01 }, 900, -900, view.NO_ZOOM, stage, video);
  assert.deepEqual(edge, { x: 1, y: 0 });
}
{
  // The pointer is kept in view when it goes to the border of an enlarged picture.
  const zoomed = view.zoomAbout(view.NO_ZOOM, 4, 0, 0, stage);
  assert.deepEqual(zoomed, { scale: 4, x: 0, y: 0 });
  const far = { x: 0.9, y: 0.5 };
  const spot = view.stageAt(zoomed, stage, video, far);
  assert.ok(spot.x > stage.width);
  const moved = view.keepInView(zoomed, stage, video, far, 40);
  const now = view.stageAt(moved, stage, video, far);
  near(now.x, stage.width - 40);
  assert.equal(moved.scale, 4);
  // Already inside: nothing changes.
  const centred = view.zoomAbout(view.NO_ZOOM, 4, 200, 400, stage);
  assert.deepEqual(view.keepInView(centred, stage, video, { x: 0.5, y: 0.5 }, 10), centred);
  // Unzoomed picture cannot move.
  assert.deepEqual(view.keepInView(view.NO_ZOOM, stage, video, far, 40), view.NO_ZOOM);
}
{
  // Scrolling follows the fingers: dragging up scrolls down.
  assert.deepEqual(view.scrollLines(0, -48), { dx: 0, dy: 2 });
  assert.deepEqual(view.scrollLines(24, 0), { dx: -1, dy: 0 });
}

// ---- Keys ----

{
  let s = keys.NO_STICKY;
  let step = keys.cycleSticky(s, 'ctrl');
  assert.equal(step.sticky.ctrl, 'once');
  assert.deepEqual(step.messages, [{ t: 'key', code: 'ControlLeft', down: true }]);
  // A key uses it up.
  const used = keys.consumeSticky(step.sticky);
  assert.equal(used.sticky.ctrl, 'off');
  assert.deepEqual(used.messages, [{ t: 'key', code: 'ControlLeft', down: false }]);
  // Tapped twice, it stays until tapped again.
  s = keys.cycleSticky(step.sticky, 'ctrl').sticky;
  assert.equal(s.ctrl, 'lock');
  assert.deepEqual(keys.consumeSticky(s).messages, []);
  step = keys.cycleSticky(s, 'ctrl');
  assert.equal(step.sticky.ctrl, 'off');
  assert.deepEqual(step.messages, [{ t: 'key', code: 'ControlLeft', down: false }]);
  assert.equal(keys.anySticky(step.sticky), false);
  assert.deepEqual(keys.cycleSticky(keys.NO_STICKY, 'meta').messages, [
    { t: 'key', code: 'MetaLeft', down: true },
  ]);

  assert.deepEqual(keys.combo(['ControlLeft', 'KeyC']), [
    { t: 'key', code: 'ControlLeft', down: true },
    { t: 'key', code: 'KeyC', down: true },
    { t: 'key', code: 'KeyC', down: false },
    { t: 'key', code: 'ControlLeft', down: false },
  ]);
  assert.deepEqual(keys.commonCombos(false)[0], ['ControlLeft', 'KeyC']);
  assert.deepEqual(keys.commonCombos(true)[0], ['MetaLeft', 'KeyC']);
  assert.ok(keys.commonCombos(false).some((c) => c.includes('Delete')));
  assert.ok(!keys.commonCombos(true).some((c) => c.includes('Delete')));
}
{
  // Text: plain text goes as text; with Ctrl held a letter is a shortcut.
  assert.deepEqual(keys.textMessages('你好', keys.NO_STICKY), [{ t: 'text', text: '你好' }]);
  assert.deepEqual(keys.textMessages('', keys.NO_STICKY), []);
  const ctrl = keys.cycleSticky(keys.NO_STICKY, 'ctrl').sticky;
  assert.deepEqual(keys.textMessages('c', ctrl), [
    { t: 'key', code: 'KeyC', down: true },
    { t: 'key', code: 'KeyC', down: false },
  ]);
  assert.deepEqual(keys.textMessages('你', ctrl), [{ t: 'text', text: '你' }]);
  // Shift alone does not turn text into keys.
  const shift = keys.cycleSticky(keys.NO_STICKY, 'shift').sticky;
  assert.deepEqual(keys.textMessages('A', shift), [{ t: 'text', text: 'A' }]);
  assert.equal(keys.codeForChar('7'), 'Digit7');
  assert.equal(keys.codeForChar('%'), null);
}
{
  // Soft keyboard: composition is not sent until it is committed.
  const base = { data: null, isComposing: false };
  assert.equal(
    keys.inputIntent({
      ...base,
      inputType: 'insertCompositionText',
      data: 'ni',
      isComposing: true,
    }),
    null,
  );
  assert.equal(
    keys.inputIntent({ ...base, inputType: 'deleteContentBackward', isComposing: true }),
    null,
  );
  assert.deepEqual(keys.compositionIntent('你好'), { kind: 'text', text: '你好' });
  assert.equal(keys.compositionIntent(''), null);
  assert.equal(keys.compositionIntent(null), null);
  assert.deepEqual(keys.inputIntent({ ...base, inputType: 'insertText', data: 'a' }), {
    kind: 'text',
    text: 'a',
  });
  assert.equal(keys.inputIntent({ ...base, inputType: 'insertText' }), null);
  assert.deepEqual(keys.inputIntent({ ...base, inputType: 'deleteContentBackward' }), {
    kind: 'key',
    code: 'Backspace',
  });
  assert.deepEqual(keys.inputIntent({ ...base, inputType: 'insertLineBreak' }), {
    kind: 'key',
    code: 'Enter',
  });
  assert.equal(keys.inputIntent({ ...base, inputType: 'historyUndo' }), null);
  assert.equal(keys.namedKey('Enter'), 'Enter');
  assert.equal(keys.namedKey('a'), null);
  assert.equal(keys.namedKey('Unidentified'), null);
}

// ---- Entry and settings ----

{
  const phone = 'Mozilla/5.0 (Linux; Android 14; Pixel 8) Mobile';
  const desktop = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)';
  assert.equal(mobile.isPhone(phone, '', false), true);
  assert.equal(mobile.isPhone('iPhone', '', false), true);
  assert.equal(mobile.isPhone(desktop, '', false), false);
  // The switch exists in development only.
  assert.equal(mobile.isPhone(desktop, '?mobile', true), true);
  assert.equal(mobile.isPhone(desktop, '?a=1&mobile=1', true), true);
  assert.equal(mobile.isPhone(desktop, '?mobile', false), false);
  assert.equal(mobile.isPhone(desktop, '?mobilefoo', true), false);
  assert.equal(mobile.loadQuality(null), mobile.DEFAULT_QUALITY);
  assert.equal(mobile.loadQuality('1920'), 1920);
  assert.equal(mobile.loadQuality('0'), 0);
  assert.equal(mobile.loadQuality('77'), mobile.DEFAULT_QUALITY);
}

// Every key the phone asks for exists in both languages.
for (const lang of ['en', 'zh']) {
  const texts = JSON.parse(fs.readFileSync(`src/i18n/locales/gwshell.${lang}.json`, 'utf8'));
  for (const file of fs.readdirSync('src/components/Mobile')) {
    const src = fs.readFileSync(path.join('src/components/Mobile', file), 'utf8');
    const commands = new Set(
      [...src.matchAll(/invoke(?:<[^>]*>)?\('([a-z_]+)'/g)].map((m) => m[1]),
    );
    for (const [, key] of src.matchAll(/'(remote_[a-z_]+)'/g)) {
      if (commands.has(key)) continue;
      assert.ok(key in texts, `${lang}: ${key}`);
    }
  }
}
const en = JSON.parse(fs.readFileSync('src/i18n/locales/gwshell.en.json', 'utf8'));
const zh = JSON.parse(fs.readFileSync('src/i18n/locales/gwshell.zh.json', 'utf8'));
const mob = (o) => Object.keys(o).filter((k) => k.startsWith('remote_mobile_'));
assert.deepEqual(mob(en), mob(zh));

console.log('remote touch tests passed');
