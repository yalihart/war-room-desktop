//! The bundled vector basemap (`data/map.bin`, built by `tool/map_build/build_map.py` from Natural Earth,
//! public domain). Decoded once into unit-Mercator coordinates so a frame projects a vertex with one
//! multiply and one subtract instead of a log and a tan. Nothing here touches the network or the disk.

use std::collections::HashMap;
use std::sync::OnceLock;

static BLOB: &[u8] = include_bytes!("../data/map.bin");

/// A closed ring or an open line, as unit-Mercator points (0..1 over the world), plus its box.
#[derive(Clone, Debug)]
pub struct Path {
    pub pts: Vec<[f64; 2]>,
    pub min: [f64; 2],
    pub max: [f64; 2],
}

#[derive(Default, Debug)]
pub struct BaseMap {
    pub land: Vec<Path>,
    pub home: Vec<Path>,
    pub out: Vec<Path>,
    pub lakes: Vec<Path>,
    pub intl: Vec<Path>,
    pub disputed: Vec<Path>,
    pub roads: Vec<Path>,
    /// The Jordan River, open lines.
    pub rivers: Vec<Path>,
    /// The thin highway network, shown at region zoom only, open lines.
    pub roads_z1: Vec<Path>,
    /// catalog place id -> Natural Earth populated_places RANK_MAX where the name matched; lower is bigger
    pub place_rank: HashMap<i64, u8>,
    pub areas: Vec<Path>,
    /// area id -> (first ring, ring count) in `areas`
    pub area_rings: HashMap<i64, (usize, usize)>,
}

/// Unit-Mercator x (0..1) of a longitude.
pub fn mx(lng: f64) -> f64 {
    (lng + 180.0) / 360.0
}

/// Unit-Mercator y (0..1, north is smaller) of a latitude.
pub fn my(lat: f64) -> f64 {
    let r = lat.clamp(-85.0, 85.0).to_radians();
    (1.0 - (r.tan() + 1.0 / r.cos()).ln() / std::f64::consts::PI) / 2.0
}

pub fn base() -> &'static BaseMap {
    static MAP: OnceLock<BaseMap> = OnceLock::new();
    MAP.get_or_init(|| decode(BLOB).unwrap_or_default())
}

/// The size of the embedded asset, for the build report.
#[cfg(test)]
pub fn blob_len() -> usize {
    BLOB.len()
}

struct Cur<'a>(&'a [u8], usize);

impl Cur<'_> {
    fn byte(&mut self) -> Option<u8> {
        let b = *self.0.get(self.1)?;
        self.1 += 1;
        Some(b)
    }
    fn var(&mut self) -> Option<u64> {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let b = self.byte()?;
            v |= u64::from(b & 0x7F) << shift;
            if b & 0x80 == 0 {
                return Some(v);
            }
            shift += 7;
            if shift > 63 {
                return None;
            }
        }
    }
    fn zig(&mut self) -> Option<i64> {
        let v = self.var()?;
        Some((v >> 1) as i64 ^ -((v & 1) as i64))
    }
}

pub fn decode(blob: &[u8]) -> Option<BaseMap> {
    if blob.get(..4)? != b"WRM1" {
        return None;
    }
    let mut c = Cur(blob, 5);
    let mut map = BaseMap::default();
    for _ in 0..*blob.get(4)? {
        let id = c.byte()?;
        let kind = c.byte()?;
        let n = c.var()? as usize;
        if kind == 2 {
            let mut first = 0usize;
            for _ in 0..n {
                let (a, b) = (c.var()? as i64, c.var()? as usize);
                match id {
                    9 => {
                        map.area_rings.insert(a, (first, b));
                        first += b;
                    }
                    12 => {
                        map.place_rank.insert(a, b.min(255) as u8);
                    }
                    _ => {}
                }
            }
            continue;
        }
        let mut paths = Vec::with_capacity(n);
        for _ in 0..n {
            let k = c.var()? as usize;
            let (mut ix, mut iy) = (0i64, 0i64);
            let mut pts = Vec::with_capacity(k);
            let (mut min, mut max) = ([f64::MAX; 2], [f64::MIN; 2]);
            for _ in 0..k {
                ix += c.zig()?;
                iy += c.zig()?;
                let p = [mx(ix as f64 * 1e-4), my(iy as f64 * 1e-4)];
                for d in 0..2 {
                    min[d] = min[d].min(p[d]);
                    max[d] = max[d].max(p[d]);
                }
                pts.push(p);
            }
            paths.push(Path { pts, min, max });
        }
        match id {
            1 => map.land = paths,
            2 => map.home = paths,
            3 => map.out = paths,
            4 => map.lakes = paths,
            5 => map.intl = paths,
            6 => map.disputed = paths,
            7 => map.roads = paths,
            8 => map.areas = paths,
            10 => map.rivers = paths,
            11 => map.roads_z1 = paths,
            _ => {}
        }
    }
    Some(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundle_decodes_with_every_layer_and_stays_small() {
        let m = base();
        for (name, n) in [
            ("land", m.land.len()),
            ("home", m.home.len()),
            ("out", m.out.len()),
            ("lakes", m.lakes.len()),
            ("intl", m.intl.len()),
            ("disputed", m.disputed.len()),
            ("roads", m.roads.len()),
            ("areas", m.areas.len()),
            ("rivers", m.rivers.len()),
            ("roads_z1", m.roads_z1.len()),
            ("place_rank", m.place_rank.len()),
        ] {
            assert!(n > 0, "layer {name} is empty");
        }
        assert_eq!(m.area_rings.len(), 30, "30 areas");
        let rings: usize = m.area_rings.values().map(|(_, n)| n).sum();
        assert_eq!(rings, m.areas.len(), "the index walks every outline ring");
        // Kinneret and the Dead Sea only (the Dead Sea is two rings plus the Kinneret), all in the Jordan rift
        assert!(m.lakes.len() >= 2 && m.lakes.iter().all(|l| l.min[0] * 360.0 - 180.0 > 35.3 && l.max[0] * 360.0 - 180.0 < 35.7), "{} lake rings", m.lakes.len());
        // the Jordan River runs down the rift; NE's RANK_MAX is 1..14
        let lat = |y: f64| (std::f64::consts::PI * (1.0 - 2.0 * y)).sinh().atan().to_degrees();
        assert!(m.rivers.iter().all(|r| r.min[0] > mx(35.3) && r.max[0] < mx(36.0) && lat(r.max[1]) > 31.0 && lat(r.min[1]) < 33.8), "the river is the Jordan");
        assert!(m.place_rank.values().all(|r| (1..=14).contains(r)), "ranks {:?}", m.place_rank.values().collect::<Vec<_>>());
        assert!(blob_len() < 100_000, "the basemap bundle grew to {} bytes", blob_len());
    }

    #[test]
    fn the_home_land_holds_tel_aviv_and_eilat_and_not_the_sea_off_haifa() {
        let m = base();
        let inside = |lat: f64, lng: f64| {
            let (x, y) = (mx(lng), my(lat));
            m.home.iter().any(|p| {
                let mut c = false;
                let mut j = p.pts.len() - 1;
                for i in 0..p.pts.len() {
                    let (a, b) = (p.pts[i], p.pts[j]);
                    if (a[1] > y) != (b[1] > y) && x < (b[0] - a[0]) * (y - a[1]) / (b[1] - a[1]) + a[0] {
                        c = !c;
                    }
                    j = i;
                }
                c
            })
        };
        assert!(inside(32.0853, 34.7818), "Tel Aviv");
        assert!(inside(29.5577, 34.9519), "Eilat");
        assert!(!inside(32.8, 34.6), "the Mediterranean off Haifa");
    }

    #[test]
    fn a_truncated_bundle_is_refused_not_trusted() {
        assert!(decode(&BLOB[..BLOB.len() / 2]).is_none());
        assert!(decode(b"nope").is_none());
    }
}
