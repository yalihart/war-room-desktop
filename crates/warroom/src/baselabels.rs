//! Base-map labels: cities, alert-area names, catalog place names and water, laid out in logical
//! screen px for the camera of the moment. Like every mark, a label belongs to a map point (lon/lat, or the pole of
//! inaccessibility of an area) and rides the same transform as the land; this module only decides what fits where.
//!
//! The rules, in order of priority (a base label never displaces an alert; a label that collides is dropped, never moved
//! or shrunk): alert badges and names (placed by `marks::layout` before this runs) > cities > area names > place names >
//! water > country names. Any base label within 8 px of an alert's fill edge or badge is dropped. City, area and place
//! names never sit over water, and water names never over land (the Natural Earth land mask is the judge). At most one
//! label per 96 px cell at region zoom and per 64 px at area zoom; at most 12 / 40 / 80 base labels. A label that was
//! shown stays until it collides or the zoom is 10 % past its threshold (hysteresis), so nothing flickers during a glide.

use std::collections::{HashMap, HashSet};

use warroom_core::PolygonSet;

use crate::mapdata::{self, mx, my};
use crate::marks::{label_w, mark_label, Anchors, Cfg, Kind, Mark, Rect, LABEL_H, PAD};
use crate::vmap::{View, Z1_PXKM, Z2_PXKM};

/// Label styles (the number rides in `Mark.style`; `MapMarks` in components.slint draws them).
pub const S_CITY: u8 = 2; // 13/600, `map-city-label` (= text-2)
pub const S_PLACE: u8 = 3; // 11/400, `map-place-label`
pub const S_AREA_EN: u8 = 4; // 11/500, `map-area-label`, +0.04em (English only)
pub const S_AREA_HE: u8 = 9; // 11/500, `map-area-label`
pub const S_WATER_HE: u8 = 6; // 11/400, `map-water-label`
pub const S_WATER_EN: u8 = 7; // 11/400 italic (English only), `map-water-label`
pub const S_COUNTRY: u8 = 8; // 11/500 text-3, tracked

/// A catalog place as the layout sees it: the name in the UI language and the catalog's own point (only used to skip
/// places that are nowhere near the screen; the label is anchored at the polygon's pole).
#[derive(Clone, Debug)]
pub struct CatalogName {
    pub id: i64,
    pub name: String,
    pub lat: f64,
    pub lng: f64,
}

/// Global caps by step (country, region, area), the screen-space cell of the grid cap in logical px.
pub const CAPS: [usize; 3] = [12, 40, 80];
pub const CELL: [Option<f32>; 3] = [None, Some(96.0), Some(64.0)];
/// A base label this close to an alert's fill edge or badge is dropped.
pub const ALERT_GAP: f32 = 8.0;

pub struct Named {
    pub he: &'static str,
    pub en: &'static str,
    pub lat: f64,
    pub lng: f64,
}

const fn n(he: &'static str, en: &'static str, lat: f64, lng: f64) -> Named {
    Named { he, en, lat, lng }
}

pub const TIER1: [Named; 5] = [
    n("ירושלים", "Jerusalem", 31.7683, 35.2137),
    n("תל אביב", "Tel Aviv", 32.0853, 34.7818),
    n("חיפה", "Haifa", 32.794, 34.9896),
    n("באר שבע", "Be'er Sheva", 31.253, 34.7915),
    n("אילת", "Eilat", 29.5577, 34.9519),
];

pub const TIER2: [Named; 9] = [
    n("אשדוד", "Ashdod", 31.8044, 34.6553),
    n("אשקלון", "Ashkelon", 31.6688, 34.5743),
    n("נתניה", "Netanya", 32.3215, 34.8532),
    n("טבריה", "Tiberias", 32.7922, 35.5312),
    n("קריית שמונה", "Kiryat Shmona", 33.2075, 35.5697),
    n("נצרת", "Nazareth", 32.6996, 35.3035),
    n("דימונה", "Dimona", 31.0705, 35.0328),
    n("עפולה", "Afula", 32.6078, 35.2897),
    n("שדרות", "Sderot", 31.525, 34.5964),
];

pub const COUNTRIES: [Named; 5] = [
    n("לבנון", "Lebanon", 33.85, 35.95),
    n("סוריה", "Syria", 33.2, 37.0),
    n("ירדן", "Jordan", 31.0, 36.9),
    n("מצרים", "Egypt", 29.7, 33.2),
    n("ערב הסעודית", "Saudi Arabia", 28.4, 37.6),
];

/// The Mediterranean has several anchors off the coast (one is shown, the one nearest the middle of the screen, or the
/// one already shown); the lakes and the gulf one each.
pub const SEA: [(f64, f64); 11] = [
    (31.4, 34.0), (31.9, 34.3), (32.3, 34.45), (32.7, 34.55), (33.05, 34.7),
    // closer in, so the name is on the screen at region and area zoom too
    (31.55, 34.30), (31.80, 34.45), (32.05, 34.58), (32.30, 34.68), (32.60, 34.72), (32.90, 34.82),
];
pub const SEA_NAME: Named = n("הים התיכון", "Mediterranean Sea", 0.0, 0.0);
pub const LAKES: [Named; 3] = [
    n("ים המלח", "Dead Sea", 31.50, 35.47),
    n("כנרת", "Sea of Galilee", 32.82, 35.59),
    n("מפרץ אילת", "Gulf of Eilat", 29.25, 34.93),
];

#[derive(Clone, Copy, PartialEq)]
enum Ground {
    Land,
    Water,
    Free,
}

struct Cand {
    key: String,
    text: String,
    style: u8,
    class: u8,
    at: [f64; 2],
    rank: f64,
    /// may the name step aside (to the side of its point) to stay on land? (cities)
    aside: bool,
    ground: Ground,
    /// shown from this px/km (with a 10 % hysteresis), until `until` px/km
    from: f64,
    until: f64,
    group: Option<u8>,
}

// ---------------------------------------------------------------- the land mask

fn inside(pts: &[[f64; 2]], x: f64, y: f64) -> bool {
    let (mut c, mut j) = (false, pts.len().wrapping_sub(1));
    for i in 0..pts.len() {
        let (a, b) = (pts[i], pts[j]);
        if (a[1] > y) != (b[1] > y) && x < (b[0] - a[0]) * (y - a[1]) / (b[1] - a[1]) + a[0] {
            c = !c;
        }
        j = i;
    }
    c
}

fn seg_d2(a: [f64; 2], b: [f64; 2], x: f64, y: f64) -> f64 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let l = dx * dx + dy * dy;
    let t = if l == 0.0 { 0.0 } else { (((x - a[0]) * dx + (y - a[1]) * dy) / l).clamp(0.0, 1.0) };
    let (px, py) = (a[0] + t * dx - x, a[1] + t * dy - y);
    px * px + py * py
}

/// (is it land, distance to the nearest shore in unit-Mercator). Land is Natural Earth land minus the two lakes; the
/// shore is any land or lake outline.
pub fn terrain(u: [f64; 2]) -> (bool, f64) {
    let data = mapdata::base();
    let (mut land, mut lake, mut best) = (false, false, f64::MAX);
    for (set, flag) in [(&data.land, 0), (&data.lakes, 1)] {
        for p in set.iter() {
            if u[0] >= p.min[0] && u[0] <= p.max[0] && u[1] >= p.min[1] && u[1] <= p.max[1] && inside(&p.pts, u[0], u[1]) {
                if flag == 0 {
                    land = !land;
                } else {
                    lake = !lake;
                }
            }
            for w in p.pts.windows(2) {
                best = best.min(seg_d2(w[0], w[1], u[0], u[1]));
            }
        }
    }
    (land && !lake, best.sqrt())
}

/// Does the box (logical px) sit entirely on the ground it needs? Fast when the shore is farther than the box's reach,
/// sampled (5 x 3 points) otherwise.
fn on_ground(view: &View, s: f32, r: &Rect, ground: Ground, centre: (bool, f64)) -> bool {
    if ground == Ground::Free {
        return true;
    }
    let want_land = ground == Ground::Land;
    if centre.0 != want_land {
        return false;
    }
    let reach = f64::from(r.w).hypot(f64::from(r.h)) / 2.0 + 1.0;
    if centre.1 * view.world / f64::from(s) > reach {
        return true;
    }
    for i in 0..5 {
        for j in 0..3 {
            let p = (r.x + r.w * i as f32 / 4.0, r.y + r.h / 2.0 + (j as f32 - 1.0) * 5.0);
            if terrain(view.un((p.0 * s, p.1 * s))).0 != want_land {
                return false;
            }
        }
    }
    true
}

// ---------------------------------------------------------------- alerts

fn ring_inside(ring: &[(f32, f32)], x: f32, y: f32) -> bool {
    let (mut c, mut j) = (false, ring.len().wrapping_sub(1));
    for i in 0..ring.len() {
        let (a, b) = (ring[i], ring[j]);
        if (a.1 > y) != (b.1 > y) && x < (b.0 - a.0) * (y - a.1) / (b.1 - a.1) + a.0 {
            c = !c;
        }
        j = i;
    }
    c
}

/// Is a box within `gap` px of a polygon's edge, or inside it?
fn near_fill(ring: &[(f32, f32)], r: &Rect, gap: f32) -> bool {
    crate::marks::edge_crossings(ring, r, gap) > 0 || ring_inside(ring, r.x + r.w / 2.0, r.y + r.h / 2.0)
}

// ---------------------------------------------------------------- layout

/// Place the base labels for a camera. `taken` are the rectangles nothing may cover (the card, the reset control);
/// `alert` are the alert badges, counts and names already placed; `alerted` are the places in view.
pub fn place(cfg: &Cfg, view: &View, pxkm: f64, taken: &[Rect], alert: &[Rect], alerted: &[i64], polys: &PolygonSet, anchors: &mut Anchors) -> Vec<Mark> {
    let s = cfg.scale.max(1.0);
    let to_px = |u: [f64; 2]| {
        let (x, y) = view.at(u);
        (x / s, y / s)
    };
    let on_screen = |p: (f32, f32), m: f32| p.0 >= -m && p.1 >= -m && p.0 <= cfg.w + m && p.1 <= cfg.h + m;
    let prev = std::mem::take(&mut anchors.prev);
    let data = mapdata::base();
    let step = if pxkm < Z1_PXKM { 0 } else if pxkm < Z2_PXKM { 1 } else { 2 };

    // The fills of the alerted places in view: each with its box in px, and its outline in px worked out only when a
    // label box actually comes near that box (with thousands of places alerted, almost none do: projecting every
    // outline for every layout, and testing every label against every outline, was most of this function's time).
    struct Fill<'r> {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        ring: &'r [(f64, f64)],
        px: Option<Vec<(f32, f32)>>,
    }
    let mut fills: Vec<Fill<'_>> = Vec::new();
    for id in alerted {
        let (Some(a), Some(ring)) = (anchors.place(polys, *id), polys.ring(*id)) else { continue };
        if view.sees(a.min, a.max, ALERT_GAP * s) {
            let (ax, ay) = to_px(a.min);
            let (bx, by) = to_px(a.max);
            fills.push(Fill { x0: ax.min(bx), y0: ay.min(by), x1: ax.max(bx), y1: ay.max(by), ring, px: None });
        }
    }
    // A label box can only be near an outline (or inside it) when it reaches the outline's own box grown by the gap.
    // The extra half px keeps the float rounding of the two projections from ever deciding it.
    let near_any_fill = |fills: &mut [Fill<'_>], r: &Rect| {
        let g = ALERT_GAP + 0.5;
        fills.iter_mut().any(|f| {
            if f.x1 < r.x - g || f.x0 > r.x + r.w + g || f.y1 < r.y - g || f.y0 > r.y + r.h + g {
                return false;
            }
            let ring = f.ring;
            near_fill(f.px.get_or_insert_with(|| ring.iter().map(|(la, lo)| to_px([mx(*lo), my(*la)])).collect()), r, ALERT_GAP)
        })
    };

    let mut cands: Vec<Cand> = Vec::new();
    let he = cfg.he;
    let pick = |x: &Named| if he { x.he.to_string() } else { x.en.to_string() };
    // cities: the five from z0, the rest from region zoom
    for (i, c) in TIER1.iter().chain(TIER2.iter()).enumerate() {
        let at = [mx(c.lng), my(c.lat)];
        if !on_screen(to_px(at), 120.0) {
            continue;
        }
        cands.push(Cand { key: format!("c:city:{}", c.en), text: pick(c), style: S_CITY, class: 0, at, rank: i as f64, aside: true, ground: Ground::Land, from: if i < TIER1.len() { 0.0 } else { Z1_PXKM }, until: f64::MAX, group: None });
    }
    // alert-area names: from region zoom, at the dissolved area's pole; larger areas first
    if pxkm >= Z1_PXKM * 0.9 {
        for (id, name) in cfg.area_names {
            if name.is_empty() || !data.area_rings.contains_key(id) {
                continue;
            }
            let Some(a) = anchors.area(*id) else { continue };
            if !on_screen(to_px(a.at), 120.0) {
                continue;
            }
            let style = if he { S_AREA_HE } else { S_AREA_EN };
            cands.push(Cand { key: format!("c:area:{id}"), text: name.clone(), style, class: 1, at: a.at, rank: -a.box_area(), aside: false, ground: Ground::Land, from: Z1_PXKM, until: f64::MAX, group: None });
        }
    }
    // place names: from area zoom; NE rank (bigger first) where the name matched, else the polygon's size. Alerted places carry
    // their name with the alert and are not repeated.
    if pxkm >= Z2_PXKM * 0.9 {
        let skip: HashSet<i64> = alerted.iter().copied().collect();
        for c in cfg.catalog {
            if skip.contains(&c.id) || c.name.is_empty() {
                continue;
            }
            let (x, y) = view.ll(c.lat, c.lng);
            if !on_screen((x / s, y / s), 200.0) {
                continue;
            }
            let Some(a) = anchors.place(polys, c.id) else { continue };
            let rank = match data.place_rank.get(&c.id) {
                Some(r) => -(1000.0 + f64::from(*r)),
                None => -a.box_area() * 1e6,
            };
            cands.push(Cand { key: format!("c:place:{}", c.id), text: c.name.clone(), style: S_PLACE, class: 2, at: a.at, rank, aside: false, ground: Ground::Land, from: Z2_PXKM, until: f64::MAX, group: None });
        }
    }
    // water: the Mediterranean from z0 (one label, wherever it fits best), the lakes and the gulf from region zoom
    let water = |nm: &Named| (if he { nm.he.to_string() } else { nm.en.to_string() }, if he { S_WATER_HE } else { S_WATER_EN });
    {
        let (text, style) = water(&SEA_NAME);
        let centre = (cfg.w / 2.0, cfg.h / 2.0);
        for (i, (lat, lng)) in SEA.iter().enumerate() {
            let at = [mx(*lng), my(*lat)];
            let p = to_px(at);
            if !on_screen(p, 60.0) {
                continue;
            }
            let key = format!("c:water:sea{i}");
            let near = f64::from((p.0 - centre.0).hypot(p.1 - centre.1));
            cands.push(Cand { key, text: text.clone(), style, class: 3, at, rank: near, aside: false, ground: Ground::Water, from: 0.0, until: f64::MAX, group: Some(0) });
        }
    }
    for (i, l) in LAKES.iter().enumerate() {
        let at = [mx(l.lng), my(l.lat)];
        if !on_screen(to_px(at), 60.0) {
            continue;
        }
        let (text, style) = water(l);
        cands.push(Cand { key: format!("c:water:{}", l.en), text, style, class: 3, at, rank: i as f64, aside: false, ground: Ground::Water, from: Z1_PXKM, until: f64::MAX, group: None });
    }
    // neighbours' names, region zoom only (they return from z1 and leave with the area step)
    for (i, c) in COUNTRIES.iter().enumerate() {
        let at = [mx(c.lng), my(c.lat)];
        if !on_screen(to_px(at), 60.0) {
            continue;
        }
        let text = if he { c.he.to_string() } else { c.en.to_uppercase() };
        cands.push(Cand { key: format!("c:ctry:{}", c.en), text, style: S_COUNTRY, class: 4, at, rank: i as f64, aside: false, ground: Ground::Free, from: Z1_PXKM, until: Z2_PXKM, group: None });
    }

    // eligibility with hysteresis, then priority: class, what was shown before, rank
    cands.retain(|c| {
        let was = prev.contains(&c.key);
        (pxkm >= c.from || was && pxkm >= c.from * 0.9) && (pxkm < c.until || was && pxkm < c.until * 1.1)
    });
    cands.sort_by(|a, b| {
        a.class
            .cmp(&b.class)
            .then(prev.contains(&b.key).cmp(&prev.contains(&a.key)))
            .then(a.rank.total_cmp(&b.rank))
    });

    let cap = CAPS[step];
    let cell = CELL[step];
    let full = Rect { x: 0.0, y: 0.0, w: cfg.w, h: cfg.h };
    let mut out: Vec<Mark> = Vec::new();
    let mut cells: HashSet<(i32, i32)> = HashSet::new();
    let mut groups: HashSet<u8> = HashSet::new();
    let mut shown: Vec<Rect> = Vec::new();
    let mut tcache: HashMap<String, (bool, f64)> = std::mem::take(&mut anchors.terrain);
    for c in &cands {
        if out.len() >= cap {
            break;
        }
        if c.group.is_some_and(|g| groups.contains(&g)) {
            continue;
        }
        let (ax, ay) = to_px(c.at);
        if ax < 0.0 || ay < 0.0 || ax > full.w || ay > full.h {
            continue;
        }
        let cell_id = cell.map(|k| ((ax / k).floor() as i32, (ay / k).floor() as i32));
        if cell_id.is_some_and(|id| cells.contains(&id)) {
            continue;
        }
        let w = label_w(&c.text, c.style);
        let offsets: &[f32] = if c.aside { &[0.0, 1.0, -1.0] } else { &[0.0] };
        let mut chosen = None;
        for side in offsets {
            let cx = ax + side * (w / 2.0 + 6.0);
            let r = Rect { x: cx - w / 2.0, y: ay - LABEL_H / 2.0, w, h: LABEL_H };
            if r.x + r.w < 0.0 || r.y + r.h < 0.0 || r.x > full.w || r.y > full.h {
                continue;
            }
            if alert.iter().any(|a| a.hit(&r, ALERT_GAP)) || near_any_fill(&mut fills, &r) {
                continue;
            }
            if taken.iter().any(|t| t.hit(&r, PAD - 0.05)) || shown.iter().any(|t| t.hit(&r, PAD - 0.05)) {
                continue;
            }
            let centre = if *side == 0.0 {
                *tcache.entry(c.key.clone()).or_insert_with(|| terrain(c.at))
            } else {
                terrain(view.un(((r.x + r.w / 2.0) * s, (r.y + r.h / 2.0) * s)))
            };
            if !on_ground(view, s, &r, c.ground, centre) {
                continue;
            }
            chosen = Some(r);
            break;
        }
        let Some(r) = chosen else { continue };
        let mut m = mark_label(&c.text, c.style, r.x + r.w / 2.0, r.y);
        m.kind = Kind::Label;
        m.key = c.key.clone();
        m.anchor = [ax, ay];
        shown.push(r);
        if let Some(id) = cell_id {
            cells.insert(id);
        }
        if let Some(g) = c.group {
            groups.insert(g);
        }
        out.push(m);
    }
    anchors.terrain = tcache;
    anchors.prev = out.iter().map(|m| m.key.clone()).collect();
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn at(lat: f64, lng: f64) -> [f64; 2] {
        [mx(lng), my(lat)]
    }

    #[test]
    fn the_land_mask_knows_land_sea_and_lake() {
        assert!(terrain(at(31.9, 35.0)).0, "the hills east of Tel Aviv are land");
        assert!(!terrain(at(32.3, 34.3)).0, "the sea off Netanya is not");
        assert!(!terrain(at(31.5, 35.47)).0, "the Dead Sea is water");
        assert!(!terrain(at(32.82, 35.59)).0, "Kinneret is water");
        assert!(terrain(at(31.6, 35.2)).0, "the Judean hills are land");
    }

    #[test]
    fn every_water_label_anchor_is_on_water_and_every_city_on_land() {
        for (la, lo) in SEA {
            assert!(!terrain(at(la, lo)).0, "sea anchor {la},{lo}");
        }
        for l in &LAKES {
            assert!(!terrain(at(l.lat, l.lng)).0, "{} anchor is on land", l.en);
        }
        for c in TIER1.iter().chain(TIER2.iter()) {
            // some city points sit on the shore; a point within 3 km of it counts
            let (land, d) = terrain(at(c.lat, c.lng));
            assert!(land || d * 40_075.0 < 3.0, "{} is {:.1} km out at sea", c.en, d * 40_075.0);
        }
    }

    use crate::map::Camera;
    use crate::marks::{layout, Place};

    pub(crate) fn world() -> (PolygonSet, Vec<CatalogName>, HashMap<i64, String>, HashMap<i64, String>) {
        let polys = crate::map::tests::catalog();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/data/cities.json")).unwrap()).unwrap();
        let cat = v["cities"].as_object().unwrap().values().map(|c| CatalogName { id: c["id"].as_i64().unwrap(), name: c["en"].as_str().unwrap().to_string(), lat: c["lat"].as_f64().unwrap(), lng: c["lng"].as_f64().unwrap() }).collect();
        let area = |k: &str| v["areas"].as_object().unwrap().iter().map(|(id, a)| (id.parse().unwrap(), a[k].as_str().unwrap().to_string())).collect();
        (polys, cat, area("en"), area("he"))
    }

    pub(crate) fn cam(lat: f64, lng: f64, pxkm: f64) -> Camera {
        let zoom = (pxkm * 40_075.017 * lat.to_radians().cos() / 256.0).log2();
        Camera { lat, lng, zoom }
    }

    fn base(m: &Mark) -> bool {
        m.key.starts_with("c:")
    }

    const SPOTS: [(f64, f64); 6] = [(32.08, 34.78), (32.80, 34.99), (29.56, 34.95), (32.79, 35.53), (31.77, 35.22), (31.50, 35.40)];

    #[test]
    fn names_stay_on_land_and_water_names_on_water_across_a_continuous_zoom_sweep() {
        let (polys, cat, areas, _) = world();
        let mut an = Anchors::default();
        let (w, h) = (1400.0f32, 900.0f32);
        let mut checked = 0;
        for (lat, lng) in SPOTS {
            let mut pk = 0.6;
            while pk < 40.0 {
                let c = cam(lat, lng, pk);
                let cfg = Cfg { w, h, scale: 1.0, cam: &c, he: false, obstacles: vec![], area_names: &areas, catalog: &cat };
                let out = layout(&cfg, &[], &polys, &mut an);
                let view = View::new(&c, w as u32, h as u32);
                for m in out.marks.iter().filter(|m| base(m) && !m.key.starts_with("c:ctry")) {
                    let water = m.key.starts_with("c:water");
                    for i in 0..5 {
                        for j in 0..3 {
                            let p = (m.rect.x + m.rect.w * i as f32 / 4.0, m.rect.y + m.rect.h / 2.0 + (j as f32 - 1.0) * 5.0);
                            let land = terrain(view.un(p)).0;
                            assert_eq!(land, !water, "{} ({}) is over {} at {pk:.2} px/km near {lat},{lng}", m.text, m.key, if land { "land" } else { "water" });
                        }
                    }
                    checked += 1;
                }
                pk *= 1.12;
            }
        }
        assert!(checked > 300, "{checked}");
    }

    #[test]
    fn an_alert_is_never_displaced_and_no_base_label_is_within_8_px_of_one() {
        let (polys, cat, areas, _) = world();
        let mut an = Anchors::default();
        let (w, h) = (1400.0f32, 900.0f32);
        let places: Vec<Place> = crate::map::tests::SHARON.iter().map(|&id| Place { id, area: 9, state: 0, drill: false, glyph: 0, threat_name: "t".into(), matched: id % 2 == 0, name: format!("P{id}") }).collect();
        for pk in [0.8, 2.0, 6.0, 12.0, 30.0] {
            let c = cam(32.18, 35.0, pk);
            let cfg = Cfg { w, h, scale: 1.0, cam: &c, he: false, obstacles: vec![], area_names: &areas, catalog: &cat };
            let out = layout(&cfg, &places, &polys, &mut an);
            let alert: Vec<&Mark> = out.marks.iter().filter(|m| !base(m)).collect();
            assert!(!alert.is_empty());
            let view = View::new(&c, w as u32, h as u32);
            let rings: Vec<Vec<(f32, f32)>> = crate::map::tests::SHARON.iter().map(|&id| polys.ring(id).unwrap().iter().map(|(la, lo)| view.ll(*la, *lo)).collect()).collect();
            for b in out.marks.iter().filter(|m| base(m)) {
                for a in &alert {
                    assert!(!a.rect.hit(&b.rect, ALERT_GAP - 0.01), "{} is within 8 px of alert mark {} at {pk} px/km", b.key, a.key);
                }
                for r in &rings {
                    assert!(!near_fill(r, &b.rect, ALERT_GAP - 0.01), "{} is within 8 px of an alert fill at {pk} px/km", b.key);
                }
            }
            // the alert marks do not depend on whether a base label could have fitted: they are laid out first
            let bare = Cfg { w, h, scale: 1.0, cam: &c, he: false, obstacles: vec![], area_names: &areas, catalog: &[] };
            let out2 = layout(&bare, &places, &polys, &mut Anchors::default());
            let key = |l: &crate::marks::Layout| { let mut v: Vec<(String, i32, i32)> = l.marks.iter().filter(|m| !base(m)).map(|m| (m.key.clone(), (m.rect.x * 10.0) as i32, (m.rect.y * 10.0) as i32)).collect(); v.sort(); v };
            assert_eq!(key(&out), key(&out2), "alert marks changed with base labels present at {pk} px/km");
        }
    }

    #[test]
    fn caps_and_grid_cells_hold_at_every_step() {
        let (polys, cat, areas, _) = world();
        let mut an = Anchors::default();
        for (lat, lng) in SPOTS {
            for pk in [0.5, 0.9, 3.0, 5.5, 9.0, 19.0, 21.0, 35.0] {
                let c = cam(lat, lng, pk);
                let cfg = Cfg { w: 1400.0, h: 900.0, scale: 1.0, cam: &c, he: false, obstacles: vec![], area_names: &areas, catalog: &cat };
                let out = layout(&cfg, &[], &polys, &mut an);
                let labels: Vec<&Mark> = out.marks.iter().filter(|m| base(m)).collect();
                let step = if pk < Z1_PXKM { 0 } else if pk < Z2_PXKM { 1 } else { 2 };
                assert!(labels.len() <= CAPS[step], "{} base labels at {pk} px/km", labels.len());
                if let Some(k) = CELL[step] {
                    let mut seen = HashSet::new();
                    for m in labels {
                        assert!(seen.insert(((m.anchor[0] / k).floor() as i32, (m.anchor[1] / k).floor() as i32)), "two labels in one {k} px cell at {pk} px/km");
                    }
                }
            }
        }
    }

    #[test]
    fn layers_come_in_at_their_zoom_and_alerted_places_are_not_repeated() {
        let (polys, cat, areas, _) = world();
        let c0 = |pk: f64, lat: f64, lng: f64| {
            let c = cam(lat, lng, pk);
            let cfg = Cfg { w: 1400.0, h: 900.0, scale: 1.0, cam: &c, he: false, obstacles: vec![], area_names: &areas, catalog: &cat };
            layout(&cfg, &[], &polys, &mut Anchors::default()).marks.into_iter().filter(base).map(|m| m.key).collect::<Vec<_>>()
        };
        let has = |v: &[String], p: &str| v.iter().any(|k| k.starts_with(p));
        let country = c0(1.45, 31.4, 35.0);
        assert!(has(&country, "c:water:sea"), "the Mediterranean from z0");
        assert!(!has(&country, "c:water:Dead") && !has(&country, "c:area:") && !has(&country, "c:place:") && !has(&country, "c:ctry"), "{country:?}");
        let region = c0(8.0, 32.4, 35.1);
        assert!(has(&region, "c:area:"), "area names from region zoom: {region:?}");
        assert!(!has(&region, "c:place:"), "no place names before area zoom");
        let lakes = c0(8.0, 32.0, 35.45);
        assert!(has(&lakes, "c:water:Sea of Galilee") || has(&lakes, "c:water:Dead Sea"), "lakes from region zoom: {lakes:?}");
        let area = c0(30.0, 32.08, 34.85);
        assert!(has(&area, "c:place:"), "place names from area zoom: {area:?}");
        // an alerted place keeps its alert name and is not repeated as a base label
        let c = cam(32.08, 34.85, 30.0);
        let cfg = Cfg { w: 1400.0, h: 900.0, scale: 1.0, cam: &c, he: false, obstacles: vec![], area_names: &areas, catalog: &cat };
        let all = layout(&cfg, &[], &polys, &mut Anchors::default());
        let some = all.marks.iter().find(|m| m.key.starts_with("c:place:")).unwrap().key.trim_start_matches("c:place:").parse::<i64>().unwrap();
        let p = Place { id: some, area: 1, state: 0, drill: false, glyph: 0, threat_name: "t".into(), matched: false, name: "ALERTED".into() };
        let with = layout(&cfg, &[p], &polys, &mut Anchors::default());
        assert!(!with.marks.iter().any(|m| m.key == format!("c:place:{some}")), "the alerted place is not repeated");
    }

    #[test]
    fn a_shown_label_stays_until_the_zoom_is_ten_percent_past_its_threshold() {
        let (polys, cat, areas, _) = world();
        let mut an = Anchors::default();
        let at = |pk: f64, an: &mut Anchors| {
            let c = cam(32.4, 35.1, pk);
            let cfg = Cfg { w: 1400.0, h: 900.0, scale: 1.0, cam: &c, he: false, obstacles: vec![], area_names: &areas, catalog: &cat };
            layout(&cfg, &[], &polys, an).marks.into_iter().filter(|m| m.key.starts_with("c:area:")).count()
        };
        assert_eq!(at(4.6, &mut Anchors::default()), 0, "a fresh layout just under the threshold shows no area names");
        assert!(at(5.2, &mut an) > 0);
        assert!(at(4.6, &mut an) > 0, "shown labels stay just under the threshold");
        assert_eq!(at(4.4, &mut an), 0, "and go once 10 % past it");
    }

    #[test]
    #[ignore]
    fn print_area_anchors() {
        let (_, cat, areas, _) = world();
        let mut an = Anchors::default();
        let mut ids: Vec<_> = areas.keys().copied().collect();
        ids.sort();
        for id in ids {
            let Some(a) = an.area(id) else { println!("area {id} {}: no anchor", areas[&id]); continue };
            let lng = a.at[0] * 360.0 - 180.0;
            let lat = crate::map::unproject_lat(a.at[1]);
            let near = cat.iter().min_by(|x, y| ((x.lat - lat).hypot((x.lng - lng) * 0.85)).total_cmp(&(y.lat - lat).hypot((y.lng - lng) * 0.85))).unwrap();
            let km = (near.lat - lat).hypot((near.lng - lng) * 0.85) * 111.0;
            println!("area {id:>2} {:<28} {lat:.4},{lng:.4}  nearest place {} ({km:.1} km)", areas[&id], near.name);
        }
    }
}
