"""Compares the aircraft our receiver hears with a public feed (adsb.lol).

    python scripts/adsb-compare.py <minutes> [gain_tenths_db]

Needs src-tauri/target/debug/examples/adsb_live.exe. Distances are from Ankara
Esenboga airport, not from the antenna. Writes logs/adsb/<start>.jsonl (every
comparison) and logs/adsb/<start>.md (summary, refreshed all the time).
"""
import json, math, statistics, subprocess, sys, threading, time, urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LAT, LON, RADIUS_NM, EVERY = 40.128, 32.995, 100, 20
URL = f"https://api.adsb.lol/v2/lat/{LAT}/lon/{LON}/dist/{RADIUS_NM}"
RINGS = [25, 50, 75, 100]

minutes = float(sys.argv[1])
gain = sys.argv[2] if len(sys.argv) > 2 else "720"
out = ROOT / "logs" / "adsb"
out.mkdir(parents=True, exist_ok=True)
start = time.strftime("%Y-%m-%d_%H%M")
end = time.time() + minutes * 60

latest, latest_at, restarts = {}, 0.0, -1
child = None


def listen():
    """Keeps the receiver running; it is started again if it stops."""
    global latest, latest_at, restarts, child
    exe = ROOT / "src-tauri/target/debug/examples/adsb_live.exe"
    while time.time() < end:
        restarts += 1
        with open(out / f"{start}.err", "a") as err:
            secs = str(int(end - time.time()) + 1)
            child = subprocess.Popen([exe, secs, gain], stdout=subprocess.PIPE, stderr=err, text=True)
            for line in child.stdout:
                latest = {a["icao"].lower(): a for a in json.loads(line)["aircraft"]}
                latest_at = time.time()
            child.wait()
        time.sleep(5)


def km(a, b, c, d):
    x = math.radians(d - b) * math.cos(math.radians((a + c) / 2))
    return 6371 * math.hypot(x, math.radians(c - a))


planes, errors, polls, feed_fails, silent = {}, [], 0, 0, 0
rings = {r: [0, 0] for r in RINGS}


def report():
    heard = [p for p in planes.values() if p["ours"]]
    feed = [p for p in planes.values() if p["feed"]]
    both = [p for p in feed if p["ours"]]
    t = [f"# ADS-B: bizim cihaz / internet ({start})", "",
         f"- Son güncelleme {time.strftime('%H:%M:%S')}, {polls} karşılaştırma",
         f"- İnternette görülen uçak: {len(feed)}, bunlardan bizim de aldığımız: {len(both)}",
         f"- Yalnızca bizde görülen: {len(heard) - len(both)}",
         f"- Hatalar: internet {feed_fails}, cihaz sessiz {silent}, cihaz yeniden başladı {max(restarts, 0)}"]
    if errors:
        t.append(f"- Konum farkı (ortanca): {statistics.median(errors):.1f} km, {len(errors)} ölçüm")
    t += ["", "| Esenboğa'ya uzaklık (nm) | Alınma oranı | Ölçüm |", "|---|---|---|"]
    low = 0
    for r in RINGS:
        n, h = rings[r]
        t.append(f"| {low}-{r} | {'-' if not n else f'%{100 * h / n:.0f}'} | {n} |")
        low = r
    t += ["", "| Uçuş | Tip | İlk-son | En yakın (nm) | İrtifa (ft) | Bizde |", "|---|---|---|---|---|---|"]
    for i, p in sorted(planes.items(), key=lambda x: x[1]["first"]):
        ours = f"{p['msgs']} mesaj" if p["ours"] else "yok"
        near = "-" if p["near"] is None else f"{p['near']:.0f}"
        t.append(f"| {p['name'] or i.upper()} | {p['type']} | {p['first']}-{p['last']} | {near} | {p['alt']} | {ours} |")
    (out / f"{start}.md").write_text("\n".join(t) + "\n", encoding="utf-8")


threading.Thread(target=listen, daemon=True).start()
log = open(out / f"{start}.jsonl", "a", encoding="utf-8")
try:
    while time.time() < end:
        time.sleep(min(EVERY, max(0, end - time.time())))
        live = time.time() - latest_at < 10
        ours = dict(latest) if live else {}
        feed = {}
        try:
            req = urllib.request.Request(URL, headers={"User-Agent": "adsb-compare"})
            feed = {a["hex"]: a for a in json.load(urllib.request.urlopen(req, timeout=10))["ac"]
                    if a.get("seen", 99) < 15 and isinstance(a.get("alt_baro"), (int, float))}
        except Exception as e:
            feed_fails += 1
            print("feed:", e, file=sys.stderr)
        silent += not live
        polls += 1
        now = time.strftime("%H:%M")
        for i in feed.keys() | ours.keys():
            f, o = feed.get(i), ours.get(i)
            p = planes.setdefault(i, dict(name="", type="", first=now, last=now, near=None,
                                          alt="", feed=False, ours=False, msgs=0))
            p["last"] = now
            p["name"] = (f or {}).get("flight", "").strip() or (o or {}).get("callsign") or p["name"]
            if f:
                p["feed"], p["type"], p["alt"] = True, f.get("t", ""), f["alt_baro"]
                if "dst" in f:
                    p["near"] = f["dst"] if p["near"] is None else min(p["near"], f["dst"])
                    ring = next((r for r in RINGS if f["dst"] <= r), None)
                    if ring and live:
                        rings[ring][0] += 1
                        rings[ring][1] += bool(o and o["ageS"] < 30)
            if o:
                p["ours"], p["msgs"] = True, max(p["msgs"], o["messages"])
                p["alt"] = p["alt"] or o["altitudeFt"] or ""
                if f and o["lat"] is not None and (o["positionAgeS"] or 0) < 3 and f.get("seen_pos", 99) < 3:
                    errors.append(km(o["lat"], o["lon"], f["lat"], f["lon"]))
        log.write(json.dumps(dict(t=time.time(), live=live, ours=list(ours.values()), feed=[
            {k: a.get(k) for k in ("hex", "flight", "t", "alt_baro", "lat", "lon", "dst")} for a in feed.values()])) + "\n")
        log.flush()
        report()
finally:
    if child and child.poll() is None:
        child.kill()
print(out / f"{start}.md")
