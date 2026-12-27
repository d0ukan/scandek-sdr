/**
 * Shared zoom/pan of the spectrum and waterfall. Positions are fractions of the
 * received span: 0 = lowest frequency of the frame, 1 = highest.
 */

import { ADSB_HZ } from "./aircraft";
import { frameBus } from "./frameBus";

const MAX_ZOOM = 64;

type Listener = () => void;
const listeners = new Set<Listener>();

export const view = {
  zoom: 1,
  /** Offset of the view centre from the span centre, as a fraction of the span. */
  pan: 0,
};

export function subscribeView(fn: Listener): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

export function setView(zoom: number, pan: number) {
  const z = Math.min(MAX_ZOOM, Math.max(1, zoom));
  const half = 0.5 / z;
  const p = Math.min(0.5 - half, Math.max(-0.5 + half, pan));
  if (z === view.zoom && p === view.pan) return;
  view.zoom = z;
  view.pan = p;
  listeners.forEach((l) => l());
}

export const resetView = () => setView(1, 0);

/** Left edge of the visible window, as a span fraction. */
export const viewStart = () => 0.5 + view.pan - 0.5 / view.zoom;

/** Screen position (0..1) -> span fraction. */
export const toSpan = (x: number) => viewStart() + x / view.zoom;

/** Span fraction -> screen position (0..1). */
export const toScreen = (u: number) => (u - viewStart()) * view.zoom;

/** The listened frequency keeps this distance from the middle of a new span (DC spike). */
const DC_KEEP_OFF = 250_000;

/** Widths the receiver can show, Hz, narrowest first, and how to ask for one. */
let spans: number[] = [];
let requestSpan: (widthHz: number, centerHz: number) => void = () => {};
/** The window (Hz) to show once frames of the requested width arrive. */
let pending: { span: number; center: number; width: number; since: number } | null = null;
let shown: { span: number; center: number } | null = null;

export function setSpans(list: number[], request: typeof requestSpan) {
  spans = list;
  requestSpan = request;
  pending = null;
  shown = null;
}

export interface Span {
  /** Centre and width of what the receiver shows now. */
  center: number;
  width: number;
  /** Listened frequency. */
  vfo: number;
}

/** Centre for a span near `center` that keeps `vfo` well inside and off the middle. */
function placeSpan(list: number[], span: number, vfo: number, center: number): number {
  const reach = span === list[0] ? span * 0.4 : span / 2 - 400_000;
  const c = Math.min(vfo + reach, Math.max(vfo - reach, center));
  // ADS-B is only read in the middle of the received band.
  if (vfo === ADSB_HZ && span === list[0]) return vfo;
  if (Math.abs(c - vfo) >= DC_KEEP_OFF) return Math.round(c);
  return Math.round(vfo + (c < vfo ? -DC_KEEP_OFF : DC_KEEP_OFF));
}

/** Shows all of a span of this width around the listened frequency. */
export function showSpan(span: number, vfo: number, center: number) {
  if (!spans.includes(span)) return;
  if (shown?.span === span) {
    setView(1, 0);
    return;
  }
  const c = placeSpan(spans, span, vfo, center);
  pending = { span, center: c, width: span, since: Date.now() };
  requestSpan(span, c);
}

/** Width the receiver shows now, Hz (0 before the first frame). */
export const spanHz = () => shown?.span ?? 0;

/**
 * The span to switch to for showing `win`, or null to stay. Wider only when `win` does
 * not fit any more, narrower (better resolution, less load) as soon as it fits well.
 * The listened frequency always stays inside.
 */
export function pickSpan(list: number[], now: Span, win: { center: number; width: number }) {
  const place = (span: number) => ({ span, center: placeSpan(list, span, now.vfo, win.center) });
  if (win.width > now.width * 1.001) {
    const wider = list.find((s) => s >= win.width * 0.999) ?? list[list.length - 1];
    return wider !== undefined && wider > now.width ? place(wider) : null;
  }
  for (const s of list) {
    if (s >= now.width) break;
    if (win.width > s * 0.85) continue;
    const p = place(s);
    if (Math.abs(win.center - p.center) + win.width / 2 <= s / 2) return p;
  }
  return null;
}

/** Zooms by `factor`, keeping the frequency under screen position `x` in place. */
export function zoomAt(x: number, factor: number) {
  if (pending && Date.now() - pending.since < 1500) return; // the last switch is still under way
  const u = toSpan(x);
  const wanted = view.zoom * factor;
  const f = frameBus.latest;
  if (f && spans.length > 1) {
    const now = { center: f.centerHz, width: f.sampleRate, vfo: f.centerHz + f.vfoOffsetHz };
    const width = Math.min(spans[spans.length - 1], f.sampleRate / wanted);
    const win = { center: f.centerHz + (u - 0.5) * f.sampleRate - (x - 0.5) * width, width };
    const next = pickSpan(spans, now, win);
    if (next) {
      pending = { span: next.span, ...win, since: Date.now() };
      requestSpan(next.span, next.center);
      return;
    }
  }
  const z = Math.min(MAX_ZOOM, Math.max(1, wanted));
  setView(z, u - x / z + 0.5 / z - 0.5);
}

/** Whether zooming out further shows more. */
export const canZoomOut = () =>
  view.zoom > 1 || (shown !== null && spans.length > 0 && spans[spans.length - 1] > shown.span);

/** Width of the visible window, Hz (0 before the first frame). */
export const windowHz = () => (shown ? shown.span / view.zoom : 0);

// Runs before the drawing listeners: the first frame of another width sets the window.
frameBus.subscribe((f) => {
  if (shown?.span === f.sampleRate) {
    shown.center = f.centerHz;
    return;
  }
  const first = shown === null;
  shown = { span: f.sampleRate, center: f.centerHz };
  const p = pending?.span === f.sampleRate && Date.now() - pending.since < 5000 ? pending : null;
  if (p) setView(f.sampleRate / p.width, (p.center - f.centerHz) / f.sampleRate);
  else if (!first) setView(1, 0);
  if (p) pending = null;
  listeners.forEach((l) => l());
});

/** Moves the view by `dx` screen widths (positive = content moves right). */
export const panBy = (dx: number) => setView(view.zoom, view.pan - dx / view.zoom);
