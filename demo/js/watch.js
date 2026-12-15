// Who is looking. Drawing and polling stop while nobody can see the window, and the backend is told what is
// on screen so it reads the servers only as often as someone can watch them change.
import { invoke } from './api.js';

let backgrounded = false;
let view = { pane: 'fleet', detail: false };
let reported = '';
const subs = new Set();

/** The window is on screen: not sent to the tray, minimised, covered or on another desktop. */
export const watching = () => !backgrounded && !document.hidden;

/** `fn` runs whenever the window comes into view or leaves it. */
export function onWatch(fn) { subs.add(fn); return () => subs.delete(fn); }

function report() {
  const next = JSON.stringify({ visible: watching(), ...view });
  if (next === reported) return;
  reported = next;
  invoke('set_view', JSON.parse(next)).catch(() => { if (reported === next) reported = ''; });
}

function turned() { report(); subs.forEach((fn) => fn()); }

/** The page on show. Processes are read only for a ship whose readings are open. */
export function setView(pane, tab) {
  const ship = pane !== 'fleet' && pane !== 'settings';
  view = { pane, detail: ship && (tab === 'teardown' || tab === 'procs') };
  report();
}

/** The app went to the tray or came back; a hidden window's page does not always find out by itself. */
export function setBackgrounded(on) {
  if (backgrounded === !!on) return;
  backgrounded = !!on;
  turned();
}

document.addEventListener('visibilitychange', turned);

const calm = window.matchMedia?.('(prefers-reduced-motion: reduce)');

/**
 * Call `draw(time)` for as long as it can be seen: `fps` times a second while the window has the keyboard,
 * fewer when it is only in view, and not at all when the window or `el` is out of sight.
 * `rush()` returning true lifts the limit while something on screen is in transit.
 * Returns the function that stops it.
 */
export function animate(draw, { fps = 24, el, rush } = {}) {
  let frame = 0, timer = 0, stopped = false, seen = true;
  const due = () => !stopped && seen && watching();
  const tick = (time) => {
    frame = 0;
    if (!due()) return;
    draw(time);
    if (rush?.()) { frame = requestAnimationFrame(tick); return; }
    const rate = calm?.matches ? 2 : document.hasFocus() ? fps : Math.min(fps, 10);
    // wait out most of the gap asleep, then let the next frame line the drawing up with the screen
    timer = setTimeout(() => { timer = 0; if (due()) frame = requestAnimationFrame(tick); }, 1000 / rate - 8);
  };
  const start = () => { if (!frame && !timer && due()) frame = requestAnimationFrame(tick); };
  const off = onWatch(start);
  let sight = null;
  if (el && typeof IntersectionObserver === 'function') {
    sight = new IntersectionObserver((entries) => { seen = entries[entries.length - 1].isIntersecting; start(); });
    sight.observe(el);
  }
  start();
  return () => { stopped = true; off(); sight?.disconnect(); cancelAnimationFrame(frame); clearTimeout(timer); };
}

/** A timer for reading something from the server again: it skips its turn while nobody is looking. */
export function every(ms, fn) {
  const timer = setInterval(() => { if (watching()) fn(); }, ms);
  return () => clearInterval(timer);
}
