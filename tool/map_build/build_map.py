#!/usr/bin/env python3
"""Builds crates/warroom/data/map.bin, the bundled vector basemap.

Inputs (all downloaded here, pinned by sha256, nothing else is read):
  * Natural Earth 10m land, lakes, admin-0 countries, admin-0 boundary lines (land), roads, rivers_lake_centerlines and
    populated_places. Public domain.
  * assets/data/polygons.json + cities.json (the catalog the app already ships): dissolved per area for the area outlines,
    and name-matched to populated_places for the place-name rank.
No GovMap data, no OpenStreetMap data.

Usage:  python3 tool/map_build/build_map.py            (needs: pip install pyshp shapely)
        python3 tool/map_build/build_map.py --verify   (rebuild to a temp file, fail if it differs from the checked-in map.bin)

Format (little endian bytes, then nothing else):
  "WRM1" · u8 layer count · per layer: u8 id · u8 kind (0 closed rings, 1 open lines) · varint ring count ·
  per ring: varint vertex count · per vertex: zigzag varint dLng, zigzag varint dLat, integers at 1e-4 degree,
  each relative to the previous vertex (the first relative to 0,0).
Layer ids: 1 land · 2 home (Israel + Palestinian territories) · 3 neighbours · 4 lakes (Kinneret and the Dead Sea only) ·
5 international borders · 6 disputed / indefinite / ceasefire lines · 7 highways (the 3 corridors) · 8 area outlines ·
9 area index (kind 2: varint pair count, then per pair: varint area id, varint ring count; the pairs walk layer 8's rings in
order, so the app can find an area's rings) · 10 the Jordan River · 11 the thin highway network, shown at region zoom only
 · 12 place rank (kind 2: pairs of catalog place id, NE populated_places RANK_MAX where the name matches).
"""
import hashlib, io, json, os, struct, sys, tempfile, urllib.request, zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
DESKTOP = os.path.abspath(os.path.join(HERE, '..', '..'))                 # repository root
CACHE = os.path.join(HERE, '.cache')
OUT = os.path.join(DESKTOP, 'crates', 'warroom', 'data', 'map.bin')
# the catalog the app ships (an existing reference outside , the same one build.rs reads)
CATALOG = os.path.abspath(os.path.join(DESKTOP, '..', 'assets', 'data'))
# Natural Earth's own download host (the naturalearthdata.com download buttons point here); files verified by sha256
NE = 'https://naciscdn.org/naturalearth/10m/'
SOURCES = {
    'ne_10m_land': ('physical/', '', 'e547d749445eaa0964aba76738090ec88f5e63c4585122170f98c67a7ea922dc'),
    'ne_10m_lakes': ('physical/', '', '0803a06f9c3cb4671d89b68c48b142aad9366ba40f665245e12a913fbc61722a'),
    'ne_10m_admin_0_countries': ('cultural/', '', 'ce1ac7036499a0edd641fbc093cd209a98f96a49d2eca8480aaacad35138a7f6'),
    'ne_10m_admin_0_boundary_lines_land': ('cultural/', '', '16ead035f539c8b6c23650c5845d86ad3556553e7456bdf9b4730210f26aacbe'),
    'ne_10m_roads': ('cultural/', '', '880b235383a1e1ccf33f4ea6f82b6755a2ffbce07e3974e412b43e88fe954ae9'),
    'ne_10m_rivers_lake_centerlines': ('physical/', '', 'ded71b01870855ccfe19b51f2ec14c9bb48fae23c0e9f3c11974d426433b5c38'),
    'ne_10m_populated_places': ('cultural/', '', 'cd149186f03d2603e0410da399b980a4357d0ac32d3a2305a49ed3dffcc41d7b'),
}
BBOX = (29.5, 26.0, 41.5, 37.0)      # lng0, lat0, lng1, lat1: the area the app lets the operator pan to (see map::clamp_view)
SIMP_NE, SIMP_AREA, SIMP_ROAD = 0.0008, 0.0004, 0.0015   # degrees (about 80 m, 40 m, 150 m)


def fetch(name):
    sub, _, sha = SOURCES[name]
    os.makedirs(CACHE, exist_ok=True)
    path = os.path.join(CACHE, name + '.zip')
    if not os.path.exists(path) or hashlib.sha256(open(path, 'rb').read()).hexdigest() != sha:
        data = urllib.request.urlopen(NE + sub + name + '.zip', timeout=120).read()
        got = hashlib.sha256(data).hexdigest()
        if got != sha:
            sys.exit(f'{name}.zip: sha256 {got} does not match the pinned {sha}')
        open(path, 'wb').write(data)
    return path


def reader(name):
    import shapefile
    z = zipfile.ZipFile(fetch(name))
    parts = {e: io.BytesIO(z.read(f'{name}.{e}')) for e in ('shp', 'shx', 'dbf')}
    return shapefile.Reader(**parts)


def main():
    import shapefile  # noqa: F401  (fail early with a clear message)
    from shapely.geometry import shape, box, Polygon, LineString
    from shapely.ops import unary_union
    bb = box(*BBOX)

    def rd(name):
        r = reader(name)
        fields = [f[0] for f in r.fields[1:]]
        for sr in r.iterShapeRecords():
            g = shape(sr.shape.__geo_interface__)
            if g.intersects(bb):
                yield dict(zip(fields, sr.record)), g.intersection(bb)

    def rings(g, tol):
        g = g.simplify(tol, preserve_topology=True)
        ps = [g] if isinstance(g, Polygon) else list(getattr(g, 'geoms', []))
        out = []
        for p in ps:
            if not isinstance(p, Polygon) or p.area < 1e-6:
                continue
            for r in [p.exterior, *p.interiors]:
                out.append(list(r.coords))
        return out

    def lines(g, tol):
        g = g.simplify(tol)
        ls = [g] if isinstance(g, LineString) else [x for x in getattr(g, 'geoms', []) if isinstance(x, LineString)]
        return [list(l.coords) for l in ls if l.length > 0.002]

    land = unary_union([g for _, g in rd('ne_10m_land')])
    countries = {a['ADM0_A3']: g for a, g in rd('ne_10m_admin_0_countries')}
    home = unary_union([countries['ISR'], countries['PSX']])      # tone = where catalog places can be, not sovereignty (22.3)
    out = unary_union([g for k, g in countries.items() if k not in ('ISR', 'PSX')])
    # Kinneret and the Dead Sea only
    lakes = unary_union([g for a, g in rd('ne_10m_lakes') if (a.get('name_en') or a.get('name') or '').lower() in LAKE_KEEP])
    # the Jordan River only (NE rivers_lake_centerlines, name "Jordan", featurecla River)
    rivers = [l for a, g in rd('ne_10m_rivers_lake_centerlines')
              if (a.get('name') or a.get('name_en') or '').strip() == 'Jordan' and (a.get('featurecla') or '') == 'River'
              for l in lines(g, SIMP_NE)]
    intl, disp = [], []
    for a, g in rd('ne_10m_admin_0_boundary_lines_land'):
        cls = a['FEATURECLA']
        if cls.startswith('Overlay'):
            continue                                              # UNDOF overlay limit: not a boundary
        (intl if cls.startswith('International') else disp).extend(lines(g, SIMP_NE))
    roads, roads_z1 = [], []
    for a, g in rd('ne_10m_roads'):
        typ, sr = a['type'], a['scalerank']
        gi = g.intersection(home)
        if gi.is_empty:
            continue
        if typ == 'Major Highway' and sr <= 3:
            roads += lines(gi, SIMP_ROAD)                         # the 3 corridors
        elif typ in ('Major Highway', 'Secondary Highway') or (typ == 'Road' and sr <= 4):
            roads_z1 += lines(gi, SIMP_ROAD)                      # the thin network, region zoom only
    polys = json.load(open(os.path.join(CATALOG, 'polygons.json')))
    cities = json.load(open(os.path.join(CATALOG, 'cities.json')))
    area_of = {str(v['id']): v['area'] for v in cities['cities'].values()}
    by = {}
    for k in sorted(polys, key=lambda x: int(x) if x.isdigit() else x):
        p = Polygon([(b, a) for a, b in polys[k]]).buffer(0)
        by.setdefault(area_of.get(k), []).append(p)
    areas, area_index = [], []
    for ar in sorted(by, key=lambda x: (x is None, x)):
        u = unary_union(by[ar]).buffer(0.0015).buffer(-0.0015)    # close slivers (~150 m) between neighbours
        u = unary_union([Polygon(p.exterior) for p in (u.geoms if hasattr(u, 'geoms') else [u]) if p.area > 2e-5])
        rs = rings(u, SIMP_AREA)
        areas.extend(rs)
        area_index.append((ar if ar is not None else 0, len(rs)))

    # NE populated_places RANK_MAX, matched to catalog places by name (the whole name, the "City" stem of a
    # "City - District" name, or the Hebrew name); the app ranks place names by it and falls back to polygon size.
    ne_rank = {}
    for a, g in rd('ne_10m_populated_places'):
        rank = int(a.get('RANK_MAX') or 0)
        for key in (a.get('NAMEASCII'), a.get('NAME'), a.get('NAME_EN'), a.get('NAME_HE')):
            n = norm(key)
            if n:
                ne_rank[n] = max(ne_rank.get(n, 0), rank)
        n = norm(a.get('NAMEASCII') or '')
        if n.startswith('tel aviv'):
            ne_rank['tel aviv'] = max(ne_rank.get('tel aviv', 0), rank)
        if n.startswith('beer sheva') or n.startswith('be er sheva'):
            ne_rank['beer sheva'] = ne_rank['be er sheva'] = max(ne_rank.get('beer sheva', 0), rank)
    place_rank = []
    for v in sorted(cities['cities'].values(), key=lambda v: v['id']):
        r = ne_rank.get(norm(v['en'])) or ne_rank.get(norm((v['en'] or '').split(' - ')[0])) or ne_rank.get(norm(v.get('he')))
        if r:
            place_rank.append((v['id'], r))

    layers = [(1, 0, rings(land, SIMP_NE)), (2, 0, rings(home, SIMP_NE)), (3, 0, rings(out, SIMP_NE)), (4, 0, rings(lakes, SIMP_NE)),
              (5, 1, intl), (6, 1, disp), (7, 1, roads), (8, 0, areas), (9, 2, area_index),
              (10, 1, rivers), (11, 1, roads_z1), (12, 2, place_rank)]
    blob = encode(layers)
    return blob, layers


LAKE_KEEP = {'dead sea', 'sea of galilee'}


def norm(s):
    import re
    s = (s or '').lower().replace("'", '').replace('\u2019', '')
    return re.sub(r'[^a-z0-9]+', ' ', s).strip()


def zz(n):
    return (n << 1) ^ (n >> 63)


def varint(n):
    b = bytearray()
    while True:
        c = n & 0x7F
        n >>= 7
        if n:
            b.append(c | 0x80)
        else:
            b.append(c)
            return bytes(b)


def encode(layers):
    b = bytearray(b'WRM1') + bytes([len(layers)])
    for lid, kind, rs in layers:
        b += bytes([lid, kind]) + varint(len(rs))
        if kind == 2:
            for a, n in rs:
                b += varint(a) + varint(n)
            continue
        for r in rs:
            b += varint(len(r))
            px = py = 0
            for x, y in r:
                ix, iy = round(x * 1e4), round(y * 1e4)
                b += varint(zz(ix - px)) + varint(zz(iy - py))
                px, py = ix, iy
    return bytes(b)


if __name__ == '__main__':
    blob, layers = main()
    if '--verify' in sys.argv:
        cur = open(OUT, 'rb').read()
        sys.exit(0 if cur == blob else f'map.bin differs from a fresh build ({len(cur)} vs {len(blob)} bytes)')
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    open(OUT, 'wb').write(blob)
    import gzip
    print(f'wrote {OUT}: {len(blob)} bytes raw, {len(gzip.compress(blob, 9))} gzip -9')
    for lid, kind, rs in layers:
        print(f'  layer {lid}: {len(rs)} rings' + ('' if kind == 2 else f', {sum(len(r) for r in rs)} vertices'))
    print('sha256', hashlib.sha256(blob).hexdigest())
