#!/usr/bin/env python3
"""Frame-time table from a WARROOM_FRAMESTATS file and a phases file.

usage: framestats.py FRAMES.txt PHASES.txt
PHASES.txt lines: NAME START_UNIX_MS END_UNIX_MS (written by the measuring script).
Prints, per phase: rendered frames, frames per second, and the p50 / p95 / max of the gap between two frames, plus
the p95 / max time a map tick held the UI thread.
"""
import sys


def pct(v, p):
    if not v:
        return float('nan')
    v = sorted(v)
    return v[min(len(v) - 1, int(round(p / 100 * (len(v) - 1))))]


def main():
    frames, ticks, cams, rasters = [], [], [], []
    for line in open(sys.argv[1]):
        t = line.split()
        if not t:
            continue
        if t[0] == 'F':
            frames.append(float(t[1]))
        elif t[0] == 'C':
            cams.append((float(t[1]), float(t[2]), float(t[3]), float(t[4])))
        elif t[0] == 'R':
            rasters.append((float(t[1]), float(t[2]) / 1000.0))
        elif t[0] == 'T':
            ticks.append((float(t[1]), float(t[2]) / 1000.0))
    import math

    def jumps(a, b):
        # per tick: zoom change in milli-octaves, and how far the view centre moved on screen (px at that zoom)
        zs, ps = [], []
        c = [x for x in cams if a <= x[0] <= b]
        for p, q in zip(c, c[1:]):
            zs.append(abs(q[1] - p[1]) * 1000)
            w = 256 * 2 ** q[1]
            dx = (q[3] - p[3]) / 360 * w
            my = lambda lat: math.log(math.tan(math.pi / 4 + math.radians(lat) / 2))
            dy = (my(q[2]) - my(p[2])) / (2 * math.pi) * w
            ps.append(math.hypot(dx, dy))
        return zs, ps

    print(f"{'phase':<14}{'frames':>7}{'fps':>7}{'gap p50':>9}{'p95':>8}{'max':>8}{'tick p95':>10}{'max':>8}{'dz p95':>8}{'dz max':>8}{'dpan p95':>9}{'max':>7}{'rast n':>7}{'p50':>6}{'max':>6}   (ms; dz in milli-octaves per tick, dpan px per tick)")
    for line in open(sys.argv[2]):
        n, a, b = line.split()
        a, b = float(a), float(b)
        f = [x for x in frames if a <= x <= b]
        gaps = [f[i + 1] - f[i] for i in range(len(f) - 1)]
        tk = [d for (t, d) in ticks if a <= t <= b]
        fps = len(f) / ((b - a) / 1000.0) if b > a else 0
        zs, ps = jumps(a, b)
        rs = [d for (t, d) in rasters if a <= t <= b]
        print(f"{n:<14}{len(f):>7}{fps:>7.1f}{pct(gaps, 50):>9.1f}{pct(gaps, 95):>8.1f}{max(gaps) if gaps else float('nan'):>8.1f}{pct(tk, 95):>10.1f}{max(tk) if tk else float('nan'):>8.1f}{pct(zs, 95):>8.0f}{max(zs) if zs else float('nan'):>8.0f}{pct(ps, 95):>9.1f}{max(ps) if ps else float('nan'):>7.1f}{len(rs):>7}{pct(rs, 50):>6.0f}{max(rs) if rs else float('nan'):>6.0f}")


main()
