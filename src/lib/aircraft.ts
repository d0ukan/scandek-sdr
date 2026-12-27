import type { Aircraft, AdsbSnapshot } from "./ipc";

/** Tuning exactly here reads aircraft instead of playing sound. */
export const ADSB_HZ = 1_090_000_000;

const MAX_TRAIL = 600;

/** The aircraft in range now and where they have been, kept while the screen is closed. */
export const sky = {
  aircraft: [] as Aircraft[],
  messages: 0,
  trails: new Map<string, [number, number][]>(),
};

const listeners = new Set<() => void>();
export function subscribeSky(fn: () => void) {
  listeners.add(fn);
  return () => void listeners.delete(fn);
}

export function updateSky(s: AdsbSnapshot) {
  sky.aircraft = s.aircraft;
  sky.messages = s.messages;
  const here = new Set(s.aircraft.map((a) => a.icao));
  for (const k of sky.trails.keys()) if (!here.has(k)) sky.trails.delete(k);
  for (const a of s.aircraft) {
    if (a.lat === null || a.lon === null) continue;
    const t = sky.trails.get(a.icao) ?? [];
    const last = t[t.length - 1];
    if (!last || Math.abs(last[0] - a.lat) + Math.abs(last[1] - a.lon) > 0.002) t.push([a.lat, a.lon]);
    if (t.length > MAX_TRAIL) t.shift();
    sky.trails.set(a.icao, t);
  }
  listeners.forEach((l) => l());
}

export const clearSky = () => updateSky({ aircraft: [], messages: 0 });
