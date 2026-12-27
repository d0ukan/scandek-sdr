import { useCallback, useEffect, useRef, useState } from "react";
import { sky, subscribeSky } from "../lib/aircraft";

/** public/map.json, made by scripts/build-map.py from Natural Earth (public domain). */
interface MapFile {
  countries: number[][];
  provinces: number[][];
  lakes: number[][];
  cities: [name: string, rank: number, lon: number, lat: number][];
  airports: [code: string, name: string, lon: number, lat: number][];
}

/** A line in Web Mercator, the whole world being 1 x 1, and its bounding box. */
interface Shape {
  path: Path2D;
  x0: number;
  y0: number;
  x1: number;
  y1: number;
}
interface Place {
  name: string;
  x: number;
  y: number;
  rank: number;
}
interface World {
  countries: Shape[];
  provinces: Shape[];
  lakes: Shape[];
  cities: Place[];
  airports: Place[];
}

/** Centre in Mercator units, and pixels per world width. */
interface Camera {
  x: number;
  y: number;
  scale: number;
}

const mx = (lon: number) => (lon + 180) / 360;
const my = (lat: number) => {
  const l = (Math.max(-85, Math.min(85, lat)) * Math.PI) / 180;
  return (1 - Math.asinh(Math.tan(l)) / Math.PI) / 2;
};

const MIN_SCALE = 700;
const MAX_SCALE = 3_000_000;
const CAMERA_KEY = "aircraftMap";
/** Türkiye. */
const HOME: Camera = { x: mx(35.2), y: my(39), scale: 15_000 };

function savedCamera(): Camera | null {
  try {
    const c = JSON.parse(localStorage.getItem(CAMERA_KEY) ?? "null");
    return c && [c.x, c.y, c.scale].every(Number.isFinite) ? c : null;
  } catch {
    return null;
  }
}

function shape(line: number[]): Shape {
  const path = new Path2D();
  const s = { path, x0: 2, y0: 2, x1: -1, y1: -1 };
  let lon = 0;
  let lat = 0;
  for (let i = 0; i < line.length; i += 2) {
    lon += line[i];
    lat += line[i + 1];
    const x = mx(lon / 1000);
    const y = my(lat / 1000);
    if (i === 0) path.moveTo(x, y);
    else path.lineTo(x, y);
    s.x0 = Math.min(s.x0, x);
    s.x1 = Math.max(s.x1, x);
    s.y0 = Math.min(s.y0, y);
    s.y1 = Math.max(s.y1, y);
  }
  return s;
}

let world: Promise<World> | null = null;
const loadWorld = () =>
  (world ??= fetch("/map.json")
    .then((r) => r.json())
    .then((m: MapFile) => ({
      countries: m.countries.map(shape),
      provinces: m.provinces.map(shape),
      lakes: m.lakes.map(shape),
      cities: m.cities.map(([name, rank, lon, lat]) => ({ name, rank, x: mx(lon), y: my(lat) })),
      airports: m.airports.map(([name, , lon, lat]) => ({ name, rank: 0, x: mx(lon), y: my(lat) })),
    }))
    .catch((e) => {
      world = null;
      throw e;
    }));

/** Sizes a canvas to its element; returns the context in CSS pixels. */
function prepare(c: HTMLCanvasElement) {
  const r = window.devicePixelRatio || 1;
  const w = c.clientWidth;
  const h = c.clientHeight;
  if (c.width !== Math.round(w * r) || c.height !== Math.round(h * r)) {
    c.width = Math.round(w * r);
    c.height = Math.round(h * r);
  }
  const g = c.getContext("2d")!;
  g.setTransform(r, 0, 0, r, 0, 0);
  g.clearRect(0, 0, w, h);
  return { g, w, h, r };
}

function drawWorld(canvas: HTMLCanvasElement, m: World, cam: Camera) {
  const { g, w, h, r } = prepare(canvas);
  const s = cam.scale;
  const left = cam.x - w / 2 / s;
  const top = cam.y - h / 2 / s;
  const [right, bottom] = [left + w / s, top + h / s];
  // Too small to see or outside.
  const visible = (p: Shape) =>
    p.x1 > left && p.x0 < right && p.y1 > top && p.y0 < bottom && Math.max(p.x1 - p.x0, p.y1 - p.y0) * s > 1;
  g.setTransform(r * s, 0, 0, r * s, -left * s * r, -top * s * r);
  g.lineJoin = "round";
  const land = m.countries.filter(visible);
  g.fillStyle = "#1a2438";
  land.forEach((p) => g.fill(p.path));
  if (s > 6000) {
    g.strokeStyle = "#2b3a57";
    g.lineWidth = 0.8 / s;
    m.provinces.forEach((p) => visible(p) && g.stroke(p.path));
  }
  g.fillStyle = "#0b1020";
  m.lakes.forEach((p) => visible(p) && g.fill(p.path));
  g.strokeStyle = "#5b6f94";
  g.lineWidth = 1 / s;
  land.forEach((p) => g.stroke(p.path));

  // Names, the important ones first, never on top of each other.
  g.setTransform(r, 0, 0, r, 0, 0);
  const taken: [number, number, number, number][] = [];
  const label = (text: string, x: number, y: number) => {
    const box: [number, number, number, number] = [x - 2, y - 7, x + g.measureText(text).width + 4, y + 7];
    if (taken.some((t) => box[0] < t[2] && box[2] > t[0] && box[1] < t[3] && box[3] > t[1])) return false;
    taken.push(box);
    g.fillText(text, x + 1, y);
    return true;
  };
  const at = (p: Place) => [(p.x - left) * s, (p.y - top) * s] as const;
  const inside = (p: Place) => p.x > left && p.x < right && p.y > top && p.y < bottom;
  g.textBaseline = "middle";
  g.font = "11px system-ui, sans-serif";
  const maxRank = Math.log2(s / 1000) * 1.7;
  for (const p of m.cities) {
    if (p.rank > maxRank) break; // sorted
    if (!inside(p)) continue;
    const [x, y] = at(p);
    g.fillStyle = "#8fa0bd";
    if (label(p.name, x + 4, y)) {
      g.beginPath();
      g.arc(x, y, 1.8, 0, 7);
      g.fill();
    }
  }
  if (s > 9000) {
    g.font = "10px system-ui, sans-serif";
    for (const p of m.airports) {
      if (!inside(p)) continue;
      const [x, y] = at(p);
      g.fillStyle = "#c084fc";
      if (label(p.name, x + 5, y)) g.fillRect(x - 2, y - 2, 4, 4);
    }
  }
}

/** Seen from above, nose up. */
const PLANE = new Path2D(
  "M0-11 C1.2-11 1.7-8.5 1.7-6 L1.7-3 L11 3 L11 5 L1.7 2.4 L1.3 7.4 L4.2 9.6 L4.2 11 L0 9.9 L-4.2 11 L-4.2 9.6 L-1.3 7.4 L-1.7 2.4 L-11 5 L-11 3 L-1.7-3 L-1.7-6 C-1.7-8.5-1.2-11 0-11Z",
);

function drawAircraft(canvas: HTMLCanvasElement, cam: Camera, selected: string | null) {
  const { g, w, h } = prepare(canvas);
  const pos = (lat: number, lon: number) =>
    [(mx(lon) - cam.x) * cam.scale + w / 2, (my(lat) - cam.y) * cam.scale + h / 2] as const;
  g.lineJoin = "round";
  for (const a of sky.aircraft) {
    if (a.lat === null || a.lon === null) continue;
    const on = a.icao === selected;
    const trail = sky.trails.get(a.icao) ?? [];
    g.beginPath();
    trail.forEach(([la, lo], i) => {
      const [x, y] = pos(la, lo);
      if (i === 0) g.moveTo(x, y);
      else g.lineTo(x, y);
    });
    g.strokeStyle = on ? "rgba(245,158,11,.9)" : "rgba(34,211,238,.4)";
    g.lineWidth = on ? 2 : 1.2;
    g.stroke();
  }
  g.font = "11px system-ui, sans-serif";
  g.textBaseline = "middle";
  for (const a of sky.aircraft) {
    if (a.lat === null || a.lon === null) continue;
    const [x, y] = pos(a.lat, a.lon);
    if (x < -20 || y < -20 || x > w + 20 || y > h + 20) continue;
    // Fades when no position has come for a while.
    g.globalAlpha = (a.positionAgeS ?? 0) > 20 ? 0.45 : 1;
    const color = a.icao === selected ? "#f59e0b" : "#22d3ee";
    g.fillStyle = color;
    g.strokeStyle = "#0b1020";
    g.lineWidth = 1.5;
    g.save();
    g.translate(x, y);
    if (a.track === null) {
      g.beginPath();
      g.arc(0, 0, 5, 0, 7);
      g.stroke();
      g.fill();
    } else {
      g.rotate((a.track * Math.PI) / 180);
      g.stroke(PLANE);
      g.fill(PLANE);
    }
    g.restore();
    g.lineWidth = 3;
    const lines = [a.callsign || a.icao, a.altitudeFt === null ? "" : `${a.altitudeFt.toLocaleString("tr-TR")} ft`];
    lines.forEach((t, i) => {
      g.strokeText(t, x + 14, y - 6 + 13 * i);
      g.fillStyle = i === 0 ? "#e2e8f0" : "#94a3b8";
      g.fillText(t, x + 14, y - 6 + 13 * i);
    });
    g.globalAlpha = 1;
  }
}

interface Props {
  selected: string | null;
  onSelect: (icao: string | null) => void;
}

/** Offline map with the aircraft: drag to move, wheel to zoom. */
export function AircraftMap({ selected, onSelect }: Props) {
  const base = useRef<HTMLCanvasElement>(null);
  const top = useRef<HTMLCanvasElement>(null);
  const cam = useRef<Camera>(savedCamera() ?? HOME);
  const placed = useRef(savedCamera() !== null);
  const worldRef = useRef<World | null>(null);
  const [error, setError] = useState("");
  const pick = useRef(selected);
  pick.current = selected;
  const queued = useRef(0);

  /** Redraws at the next frame; `all` with the map below. */
  const mapDirty = useRef(true);
  const redraw = useCallback((all: boolean) => {
    mapDirty.current ||= all;
    if (queued.current) return;
    queued.current = requestAnimationFrame(() => {
      queued.current = 0;
      if (!base.current || !top.current) return;
      if (mapDirty.current && worldRef.current) drawWorld(base.current, worldRef.current, cam.current);
      mapDirty.current = false;
      drawAircraft(top.current, cam.current, pick.current);
    });
  }, []);

  const moved = useCallback(() => {
    const c = cam.current;
    c.x = Math.min(1, Math.max(0, c.x));
    c.y = Math.min(1, Math.max(0, c.y));
    placed.current = true;
    localStorage.setItem(CAMERA_KEY, JSON.stringify(c));
    redraw(true);
  }, [redraw]);

  const zoom = useCallback(
    (factor: number, px?: number, py?: number) => {
      const c = cam.current;
      const el = top.current!;
      const dx = (px ?? el.clientWidth / 2) - el.clientWidth / 2;
      const dy = (py ?? el.clientHeight / 2) - el.clientHeight / 2;
      const s = Math.min(MAX_SCALE, Math.max(MIN_SCALE, c.scale * factor));
      // What is under the pointer stays there.
      c.x += dx / c.scale - dx / s;
      c.y += dy / c.scale - dy / s;
      c.scale = s;
      moved();
    },
    [moved],
  );

  const showAll = useCallback(() => {
    const p = sky.aircraft.filter((a) => a.lat !== null && a.lon !== null);
    if (p.length === 0) {
      cam.current = { ...HOME };
      return moved();
    }
    const xs = p.map((a) => mx(a.lon!));
    const ys = p.map((a) => my(a.lat!));
    const [x0, x1, y0, y1] = [Math.min(...xs), Math.max(...xs), Math.min(...ys), Math.max(...ys)];
    const el = top.current!;
    const fit = Math.min((el.clientWidth * 0.75) / (x1 - x0 || 1e-9), (el.clientHeight * 0.75) / (y1 - y0 || 1e-9));
    cam.current = { x: (x0 + x1) / 2, y: (y0 + y1) / 2, scale: Math.max(MIN_SCALE, Math.min(120_000, fit)) };
    moved();
  }, [moved]);

  useEffect(() => {
    loadWorld()
      .then((m) => {
        worldRef.current = m;
        redraw(true);
      })
      .catch((e) => setError(`Harita açılamadı: ${e}`));
    const un = subscribeSky(() => {
      // The first aircraft shows where the antenna is.
      if (!placed.current && sky.aircraft.some((a) => a.lat !== null)) showAll();
      redraw(false);
    });
    const size = new ResizeObserver(() => redraw(true));
    size.observe(top.current!);
    const el = top.current!;
    const wheel = (e: WheelEvent) => {
      e.preventDefault();
      zoom(Math.exp(-e.deltaY * 0.0015), e.offsetX, e.offsetY);
    };
    el.addEventListener("wheel", wheel, { passive: false });
    return () => {
      un();
      size.disconnect();
      el.removeEventListener("wheel", wheel);
      cancelAnimationFrame(queued.current);
      queued.current = 0;
    };
  }, [redraw, showAll, zoom]);

  useEffect(() => redraw(false), [selected, redraw]);

  const drag = useRef<{ x: number; y: number; far: boolean } | null>(null);
  const click = (px: number, py: number) => {
    const el = top.current!;
    const c = cam.current;
    let best: string | null = null;
    let near = 20;
    for (const a of sky.aircraft) {
      if (a.lat === null || a.lon === null) continue;
      const x = (mx(a.lon) - c.x) * c.scale + el.clientWidth / 2;
      const y = (my(a.lat) - c.y) * c.scale + el.clientHeight / 2;
      const d = Math.hypot(x - px, y - py);
      if (d < near) {
        near = d;
        best = a.icao;
      }
    }
    onSelect(best);
  };

  return (
    <div className="airmap">
      <canvas ref={base} />
      <canvas
        ref={top}
        onPointerDown={(e) => {
          e.currentTarget.setPointerCapture(e.pointerId);
          drag.current = { x: e.clientX, y: e.clientY, far: false };
        }}
        onPointerMove={(e) => {
          const d = drag.current;
          if (!d) return;
          const [dx, dy] = [e.clientX - d.x, e.clientY - d.y];
          if (!d.far && Math.hypot(dx, dy) < 4) return;
          Object.assign(d, { x: e.clientX, y: e.clientY, far: true });
          cam.current.x -= dx / cam.current.scale;
          cam.current.y -= dy / cam.current.scale;
          moved();
        }}
        onPointerUp={(e) => {
          if (drag.current && !drag.current.far) click(e.nativeEvent.offsetX, e.nativeEvent.offsetY);
          drag.current = null;
        }}
        onPointerCancel={() => (drag.current = null)}
      />
      <div className="airmap-tools">
        <button className="icon" onClick={() => zoom(1.6)} title="Yakınlaş (fare tekerleği)">+</button>
        <button className="icon" onClick={() => zoom(1 / 1.6)} title="Uzaklaş (fare tekerleği)">−</button>
        <button className="btn" onClick={showAll} title="Bütün uçakları ekrana sığdır">Sığdır</button>
      </div>
      <span className="airmap-credit">{error || "Harita: Natural Earth"}</span>
    </div>
  );
}
