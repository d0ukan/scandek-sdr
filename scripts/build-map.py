"""Builds public/map.json, the offline map of the aircraft screen.

Source: Natural Earth (public domain), https://github.com/nvkelso/natural-earth-vector
  python -I -X utf8 scripts/build-map.py <folder with the ne_10m_*.geojson files> public/map.json

Lines are lists of whole numbers, 1/1000 degree: first point, then the steps from
point to point. The area around Türkiye keeps more detail than the rest of the world.
"""
import json
import sys

SRC, OUT = sys.argv[1:3]
NAMES = {"Istanbul": "İstanbul"}
NEAR = (15, 28, 55, 50)  # west, south, east, north


def features(name):
    with open(f"{SRC}/ne_10m_{name}.geojson", encoding="utf-8") as f:
        return json.load(f)["features"]


def near(points):
    return any(NEAR[0] < x < NEAR[2] and NEAR[1] < y < NEAR[3] for x, y in points)


def simplify(p, tol):
    """Douglas-Peucker, without recursion."""
    keep = [False] * len(p)
    keep[0] = keep[-1] = True
    todo = [(0, len(p) - 1)]
    while todo:
        a, b = todo.pop()
        (ax, ay), (bx, by) = p[a], p[b]
        dx, dy = bx - ax, by - ay
        n = dx * dx + dy * dy
        worst, at = tol * tol, None
        for i in range(a + 1, b):
            x, y = p[i]
            t = max(0, min(1, ((x - ax) * dx + (y - ay) * dy) / n)) if n else 0
            d = (x - ax - t * dx) ** 2 + (y - ay - t * dy) ** 2
            if d > worst:
                worst, at = d, i
        if at is not None:
            keep[at] = True
            todo += [(a, at), (at, b)]
    return [q for q, k in zip(p, keep) if k]


def pack(points, closed, fine, coarse):
    points = [(p[0], p[1]) for p in points]
    p = simplify(points, fine if near(points) else coarse)
    q = [(round(x * 1000), round(y * 1000)) for x, y in p]
    q = [a for i, a in enumerate(q) if i == 0 or a != q[i - 1]]
    if len(q) < (4 if closed else 2):
        return None
    out = [*q[0]]
    for a, b in zip(q, q[1:]):
        out += [b[0] - a[0], b[1] - a[1]]
    return out


def lines(name, fine, coarse, want=lambda f: True):
    out = []
    for f in features(name):
        g = f["geometry"]
        if g is None or not want(f):
            continue
        c = g["coordinates"]
        rings = {
            "Polygon": lambda: c,
            "MultiPolygon": lambda: [r for poly in c for r in poly],
            "LineString": lambda: [c],
            "MultiLineString": lambda: c,
        }[g["type"]]()
        out += [pack(r, "Polygon" in g["type"], fine, coarse) for r in rings]
    return [r for r in out if r]


def points(name, make):
    out = []
    for f in features(name):
        x, y = f["geometry"]["coordinates"][:2]
        row = make(f["properties"])
        if row:
            out.append([*row, round(x, 3), round(y, 3)])
    return out


def prop(p, *names):
    return next((p[n] for n in names if p.get(n)), None)


data = {
    "countries": lines("admin_0_countries", 0.004, 0.03),
    "provinces": lines("admin_1_states_provinces_lines", 0.006, 0.04, lambda f: f["geometry"] and near(
        f["geometry"]["coordinates"] if f["geometry"]["type"] == "LineString"
        else [q for r in f["geometry"]["coordinates"] for q in r])),
    "lakes": lines("lakes", 0.006, 0.03, lambda f: f["properties"].get("scalerank", 9) <= 6),
    # name, rank (0 = shown first)
    "cities": sorted(
        points("populated_places_simple", lambda p: (NAMES.get(p["name"], p["name"]), p["scalerank"])), key=lambda c: c[1]
    ),
    # code, name
    "airports": points(
        "airports", lambda p: (p["iata_code"], p["name"]) if p.get("iata_code") else None
    ),
}
for a in data["airports"]:
    if a[0] == "IST":  # moved in 2019, the source has the old place
        a[1:] = ["İstanbul", 28.742, 41.262]
with open(OUT, "w", encoding="utf-8", newline="\n") as f:
    json.dump(data, f, ensure_ascii=False, separators=(",", ":"))
for k, v in data.items():
    print(k, len(v), "rows,", sum(len(r) for r in v) // 2, "points")
tr = [c for c in data["cities"] if 26 < c[2] < 45 and 36 < c[3] < 42]
print(len(tr), [(c[0], c[1]) for c in tr][:70])
print([a[0] for a in data["airports"] if 26 < a[2] < 45 and 36 < a[3] < 42])
