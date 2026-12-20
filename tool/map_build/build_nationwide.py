#!/usr/bin/env python3
"""Builds crates/warroom/data/nationwide.json: the outline the map draws for a nationwide alert.

Israel and the West Bank (Natural Earth 10m admin-0 ISR, plus the West Bank part of PSX; Gaza is left out), merged
into one shape, outer rings only, simplified to about 200 m. It is a drawing aid for "the whole country is alerted",
not a statement of status (see NOTICE). Same pinned Natural Earth archive as build_map.py; no GovMap or OSM data.

Format: JSON, a list of rings, each a list of [lat, lng] pairs at 1e-4 degree, the ring closed (last == first).

Usage:  python3 tool/map_build/build_nationwide.py            (needs: pip install pyshp shapely)
        python3 tool/map_build/build_nationwide.py --verify   (fail if the checked-in file differs)
"""
import json, os, sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import build_map  # noqa: E402  (fetch / reader, and the pinned sources)

OUT = os.path.join(HERE, '..', '..', 'crates', 'warroom', 'data', 'nationwide.json')
SIMP = 0.002          # degrees, about 200 m: the outline is drawn at country zoom
GAZA_MAX_LNG = 34.6   # every Gaza vertex is west of this; every West Bank vertex is east of it


def build():
    from shapely.geometry import shape, Polygon
    from shapely.ops import unary_union
    countries = {}
    r = build_map.reader('ne_10m_admin_0_countries')
    fields = [f[0] for f in r.fields[1:]]
    for sr in r.iterShapeRecords():
        a = dict(zip(fields, sr.record))
        if a['ADM0_A3'] in ('ISR', 'PSX'):
            countries[a['ADM0_A3']] = shape(sr.shape.__geo_interface__)
    psx = countries['PSX']
    parts = list(psx.geoms) if hasattr(psx, 'geoms') else [psx]
    west_bank = [p for p in parts if p.bounds[0] > GAZA_MAX_LNG]
    assert west_bank and len(west_bank) < len(parts), 'expected the PSX shape to split into Gaza and the West Bank'
    # merge; a hair of buffer closes the slivers between the two source shapes along the shared line
    u = unary_union([countries['ISR'], *west_bank]).buffer(0.001).buffer(-0.001)
    u = u.simplify(SIMP, preserve_topology=True)
    polys = list(u.geoms) if hasattr(u, 'geoms') else [u]
    rings = []
    for p in sorted(polys, key=lambda p: -p.area):
        if not isinstance(p, Polygon) or p.area < 1e-4:
            continue
        rings.append([[round(lat, 4), round(lng, 4)] for lng, lat in p.exterior.coords])
    return json.dumps(rings, separators=(',', ':')) + '\n'


def main():
    text = build()
    if '--verify' in sys.argv:
        if open(OUT, encoding='utf-8').read() != text:
            sys.exit('nationwide.json differs from a rebuild')
        print('ok')
        return
    open(OUT, 'w', encoding='utf-8', newline='\n').write(text)
    rings = json.loads(text)
    print(OUT, len(rings), 'ring(s)', [len(r) for r in rings], len(text), 'bytes')


if __name__ == '__main__':
    main()
