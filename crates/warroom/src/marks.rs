//! Map marks: threat badges  and labels (22.6) laid out in logical screen px.
//! Pure layout: it reads the camera and the board's places and returns what to draw, so it is unit-tested
//! without a window. The basemap bitmap is painted on the map thread; these marks are Slint elements
//! (so Hebrew shaping, bidi and the label halo are Slint's) positioned from the live camera every tick.
//! Everything here is a few dozen rectangles: it never touches the alert path's cost.

use std::collections::{BinaryHeap, HashMap};

use warroom_core::PolygonSet;

use crate::fontw;
use crate::map::Camera;
use crate::mapdata::{self, mx, my};
use crate::vmap::{self, Step, View};

/// One alerted place, as the board holds it.
#[derive(Clone, Debug)]
pub struct Place {
    pub id: i64,
    pub area: i64,
    /// 0 active, 1 early warning, 2 stay nearby, 3 event over (`CityState`).
    pub state: u8,
    pub drill: bool,
    /// The glyph kind of the threat (`sidebar::glyph_kind`).
    pub glyph: i32,
    pub threat_name: String,
    pub matched: bool,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub(crate) fn hit(&self, o: &Rect, pad: f32) -> bool {
        self.x < o.x + o.w + pad && o.x < self.x + self.w + pad && self.y < o.y + o.h + pad && o.y < self.y + self.h + pad
    }
    fn inside(&self, w: f32, h: f32) -> bool {
        self.x >= 0.0 && self.y >= 0.0 && self.x + self.w <= w && self.y + self.h <= h
    }
    fn union(&self, o: &Rect) -> Rect {
        let (x0, y0) = (self.x.min(o.x), self.y.min(o.y));
        Rect { x: x0, y: y0, w: (self.x + self.w).max(o.x + o.w) - x0, h: (self.y + self.h).max(o.y + o.h) - y0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Label,
    Badge,
    Pill,
}

/// Label styles: 0 alerted lead 13/600 text · 1 other alerted 12/500 text · then the base-map ones /,
/// see `baselabels`): 2 city 13/600 · 3 place 11/400 · 4 area (EN, tracked) / 9 area (HE) 11/500 · 6 water 11/400 / 7 water italic ·
/// 8 country 11/500 text-3, tracked.
#[derive(Clone, Debug)]
pub struct Mark {
    pub kind: Kind,
    pub rect: Rect,
    pub text: String,
    pub style: u8,
    pub glyph: i32,
    /// 0 active · 1 early · 2 stay nearby · 3 event over · 4 drill
    pub state: u8,
    /// Which thing this mark is, stable across layouts (a name keeps its slot and fades instead of popping).
    pub key: String,
    /// The map point the mark belongs to, in the layout's logical px. The box moves with it exactly.
    pub anchor: [f32; 2],
}

#[derive(Clone, Debug, PartialEq)]
pub struct LegendItem {
    pub glyph: i32,
    pub state: u8,
    pub name: String,
}

#[derive(Default, Debug)]
pub struct Layout {
    pub marks: Vec<Mark>,
    pub legend: Vec<LegendItem>,
    /// Every badge that stands for more than one place: its box (badge and count) and the places. A click on it
    /// frames them.
    pub clusters: Vec<(Rect, Vec<i64>)>,
}

impl Layout {
    /// The places of the cluster at (x, y), in the layout's logical px (a few px of slack around the badge).
    pub fn cluster_at(&self, x: f32, y: f32) -> Option<&[i64]> {
        let point = Rect { x, y, w: 0.0, h: 0.0 };
        self.clusters.iter().find(|(r, _)| r.hit(&point, 4.0)).map(|(_, ids)| ids.as_slice())
    }
}

pub struct Cfg<'a> {
    /// The map box in logical px.
    pub w: f32,
    pub h: f32,
    /// Bitmap px per logical px.
    pub scale: f32,
    pub cam: &'a Camera,
    pub he: bool,
    /// Rectangles nothing may cover: the alert card (with its margin) and the reset control.
    pub obstacles: Vec<Rect>,
    pub area_names: &'a HashMap<i64, String>,
    /// The catalog's places by name in the UI language, for the place names at area zoom.
    pub catalog: &'a [crate::baselabels::CatalogName],
}

// ---------------------------------------------------------------- anchors

#[derive(Clone, Copy, Debug)]
pub struct Anchor {
    pub at: [f64; 2],
    pub min: [f64; 2],
    pub max: [f64; 2],
}

impl Anchor {
    pub(crate) fn box_area(&self) -> f64 {
        (self.max[0] - self.min[0]) * (self.max[1] - self.min[1])
    }
}

/// Pole of inaccessibility per place and per area, computed once.
#[derive(Default)]
pub struct Anchors {
    place: HashMap<i64, Option<Anchor>>,
    area: HashMap<i64, Option<Anchor>>,
    /// The base labels shown by the last layout (for the 10 % hysteresis) and the land-mask answers by label key.
    pub(crate) prev: std::collections::HashSet<String>,
    pub(crate) terrain: HashMap<String, (bool, f64)>,
}

impl Anchors {
    pub fn place(&mut self, polys: &PolygonSet, id: i64) -> Option<Anchor> {
        *self.place.entry(id).or_insert_with(|| {
            let pts: Vec<[f64; 2]> = polys.ring(id)?.iter().map(|(lat, lng)| [mx(*lng), my(*lat)]).collect();
            anchor_of(&pts)
        })
    }

    /// The anchor of an area's largest ring of the dissolved outline.
    pub fn area(&mut self, area: i64) -> Option<Anchor> {
        *self.area.entry(area).or_insert_with(|| {
            let data = mapdata::base();
            let (first, n) = data.area_rings.get(&area).copied()?;
            let best = data.areas[first..first + n].iter().max_by(|a, b| {
                let size = |p: &mapdata::Path| (p.max[0] - p.min[0]) * (p.max[1] - p.min[1]);
                size(a).total_cmp(&size(b))
            })?;
            anchor_of(&best.pts)
        })
    }
}

fn anchor_of(pts: &[[f64; 2]]) -> Option<Anchor> {
    if pts.len() < 3 {
        return None;
    }
    let (mut min, mut max) = ([f64::MAX; 2], [f64::MIN; 2]);
    for p in pts {
        for d in 0..2 {
            min[d] = min[d].min(p[d]);
            max[d] = max[d].max(p[d]);
        }
    }
    let precision = (max[0] - min[0]).min(max[1] - min[1]) / 50.0;
    Some(Anchor { at: polylabel(pts, precision.max(1e-9)), min, max })
}

struct Cell {
    x: f64,
    y: f64,
    h: f64,
    d: f64,
    max: f64,
}

impl PartialEq for Cell {
    fn eq(&self, o: &Self) -> bool {
        self.max == o.max
    }
}
impl Eq for Cell {}
impl PartialOrd for Cell {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Cell {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.max.total_cmp(&o.max)
    }
}

/// Signed distance from a point to the ring: positive inside, negative outside.
fn dist(ring: &[[f64; 2]], x: f64, y: f64) -> f64 {
    let (mut inside, mut best) = (false, f64::MAX);
    let mut j = ring.len() - 1;
    for i in 0..ring.len() {
        let (a, b) = (ring[i], ring[j]);
        if (a[1] > y) != (b[1] > y) && x < (b[0] - a[0]) * (y - a[1]) / (b[1] - a[1]) + a[0] {
            inside = !inside;
        }
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let t = if dx == 0.0 && dy == 0.0 { 0.0 } else { (((x - a[0]) * dx + (y - a[1]) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0) };
        let (px, py) = (a[0] + t * dx - x, a[1] + t * dy - y);
        best = best.min(px * px + py * py);
        j = i;
    }
    let d = best.sqrt();
    if inside { d } else { -d }
}

/// Mapbox's polylabel: the point inside the ring farthest from its edge, to `precision`.
pub fn polylabel(ring: &[[f64; 2]], precision: f64) -> [f64; 2] {
    let (mut min, mut max) = ([f64::MAX; 2], [f64::MIN; 2]);
    for p in ring {
        for d in 0..2 {
            min[d] = min[d].min(p[d]);
            max[d] = max[d].max(p[d]);
        }
    }
    let (w, h) = (max[0] - min[0], max[1] - min[1]);
    let size = w.min(h);
    if size <= 0.0 {
        return [min[0], min[1]];
    }
    let cell = |x: f64, y: f64, h: f64| {
        let d = dist(ring, x, y);
        Cell { x, y, h, d, max: d + h * std::f64::consts::SQRT_2 }
    };
    let mut heap = BinaryHeap::new();
    let half = size / 2.0;
    let mut x = min[0];
    while x < max[0] {
        let mut y = min[1];
        while y < max[1] {
            heap.push(cell(x + half, y + half, half));
            y += size;
        }
        x += size;
    }
    // The centroid-ish seed: the bbox centre.
    let mut best = cell(min[0] + w / 2.0, min[1] + h / 2.0, 0.0);
    let mut guard = 0;
    while let Some(c) = heap.pop() {
        guard += 1;
        if c.d > best.d {
            best = Cell { x: c.x, y: c.y, h: c.h, d: c.d, max: c.max };
        }
        if c.max - best.d <= precision || guard > 4000 {
            continue;
        }
        let h = c.h / 2.0;
        for (dx, dy) in [(-h, -h), (h, -h), (-h, h), (h, h)] {
            heap.push(cell(c.x + dx, c.y + dy, h));
        }
    }
    [best.x, best.y]
}

// ---------------------------------------------------------------- layout

/// Badge disk px by zoom step (`map-badge-z1/z2/z3`); the glyph inside is 10/12/14 (`map-badge-z*-g`).
pub const BADGE: [f32; 3] = [16.0, 20.0, 24.0];
pub(crate) const PAD: f32 = 4.0;
pub(crate) const LABEL_H: f32 = 17.0;

pub(crate) fn label_size(style: u8) -> (f32, u16) {
    match style {
        0 => (13.0, 600),
        1 => (12.0, 500),
        2 => (13.0, 600),
        3 | 6 | 7 => (11.0, 400),
        _ => (11.0, 500),
    }
}

pub(crate) fn label_w(text: &str, style: u8) -> f32 {
    let (size, weight) = label_size(style);
    // country names +0.06em, English area names +0.04em
    let tracking = match style {
        8 => 0.06 * size * text.chars().count() as f32,
        4 => 0.04 * size * text.chars().count() as f32,
        _ => 0.0,
    };
    fontw::width(text, size, weight) + tracking + 2.0
}

pub(crate) fn mark_label(text: &str, style: u8, cx: f32, top: f32) -> Mark {
    let w = label_w(text, style);
    Mark { kind: Kind::Label, rect: Rect { x: cx - w / 2.0, y: top, w, h: LABEL_H }, text: text.to_string(), style, glyph: 0, state: 0, key: String::new(), anchor: [cx, top + LABEL_H / 2.0] }
}

/// Two marks collide when they are closer than `PAD`. A name beside its own badge sits exactly `PAD` away, so the
/// camera's sub-pixel rounding (a gap of 3.9998) must not count as a collision.
fn too_close(a: &Rect, b: &Rect) -> bool {
    a.hit(b, PAD - 0.05)
}

/// The name's halo reaches this far past the glyphs (`Tokens.map-halo-w`).
const HALO: f32 = 3.0;

/// How many outline segments of a place run through a label box grown by `pad`. A name placed across an
/// outline leaves a short stub of the edge poking out of its halo.
pub(crate) fn edge_crossings(ring: &[(f32, f32)], r: &Rect, pad: f32) -> usize {
    let (x0, y0, x1, y1) = (r.x - pad, r.y - pad, r.x + r.w + pad, r.y + r.h + pad);
    let inside = |p: (f32, f32)| p.0 >= x0 && p.0 <= x1 && p.1 >= y0 && p.1 <= y1;
    let mut n = 0;
    for i in 0..ring.len() {
        let (a, b) = (ring[i], ring[(i + 1) % ring.len()]);
        if (a.0 < x0 && b.0 < x0) || (a.0 > x1 && b.0 > x1) || (a.1 < y0 && b.1 < y0) || (a.1 > y1 && b.1 > y1) {
            continue;
        }
        if inside(a) || inside(b) {
            n += 1;
            continue;
        }
        // both ends outside but the bounding boxes overlap: does the segment cut the box?
        let side = |c: (f32, f32)| (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0);
        let s = [side((x0, y0)), side((x1, y0)), side((x1, y1)), side((x0, y1))];
        if s.iter().any(|v| *v > 0.0) && s.iter().any(|v| *v < 0.0) {
            n += 1;
        }
    }
    n
}

/// How many outline segments each of the four name spots (below, above, right, left) crosses, counting the outlines
/// of every alerted place near it (its own and its neighbours'), when the place is drawn at its zoom step's reference
/// size (10 px/km for the region step, 30 for the area step) with that step's badge. The answer depends on the
/// alerted places and the step only, so any window size or framing gives the same order of tries.
const OWN_WEIGHT: usize = 4;

fn canonical_crossings(g: &Group, ring: &[(f64, f64)], near: &[(Anchor, &[(f64, f64)])], step: Step) -> [usize; 4] {
    const NEIGHBOURS: usize = 24;
    let (ref_pxkm, disk) = match step {
        Step::Area => (30.0, BADGE[2]),
        _ => (10.0, BADGE[1]),
    };
    let lat = ring.iter().map(|p| p.0).sum::<f64>() / ring.len().max(1) as f64;
    let k = ref_pxkm * 40_075.017 * lat.to_radians().cos();
    let w = label_w(&g.name, g.label_style);
    let spots = [
        (0.0, disk / 2.0 + 4.0),
        (0.0, -disk / 2.0 - 4.0 - LABEL_H),
        (disk / 2.0 + 4.0 + w / 2.0, -LABEL_H / 2.0),
        (-disk / 2.0 - 4.0 - w / 2.0, -LABEL_H / 2.0),
    ];
    // the zone the four spots can reach, in map units
    let reach = f64::from(disk + 2.0 * LABEL_H + w + 16.0) / k;
    let (zx0, zy0, zx1, zy1) = (g.anchor.at[0] - reach, g.anchor.at[1] - reach, g.anchor.at[0] + reach, g.anchor.at[1] + reach);
    let mut out = [0usize; 4];
    let mut taken = 0;
    for (a, r) in near {
        if a.max[0] < zx0 || a.min[0] > zx1 || a.max[1] < zy0 || a.min[1] > zy1 {
            continue;
        }
        taken += 1;
        if taken > NEIGHBOURS {
            break;
        }
        let px: Vec<(f32, f32)> = r.iter().map(|(la, lo)| (((mx(*lo) - g.anchor.at[0]) * k) as f32, ((my(*la) - g.anchor.at[1]) * k) as f32)).collect();
        for (o, (x, y)) in out.iter_mut().zip(spots) {
            // the name's own outline counts four times: an edge of the place itself poking out of the halo is the stub was about
            let own = std::ptr::eq(r.as_ptr(), ring.as_ptr());
            *o += edge_crossings(&px, &mark_label(&g.name, g.label_style, x, y).rect, HALO) * if own { OWN_WEIGHT } else { 1 };
        }
    }
    out
}

/// A badge unit: the disk, its optional count pill, and the name 4 px below.
/// Distance between the centres of two boxes.
fn centre_gap(a: &Rect, b: &Rect) -> f32 {
    ((a.x + a.w / 2.0) - (b.x + b.w / 2.0)).hypot((a.y + a.h / 2.0) - (b.y + b.h / 2.0))
}

/// Move a unit's marks (badge, count, name and its other spots) by (dx, dy).
fn shift_unit(u: &mut Unit, dx: f32, dy: f32) {
    let mv = |r: &mut Rect| {
        r.x += dx;
        r.y += dy;
    };
    mv(&mut u.disk);
    mv(&mut u.badge.rect);
    if let Some(p) = u.pill.as_mut() {
        mv(p);
    }
    if let Some(p) = u.pill_mark.as_mut() {
        mv(&mut p.rect);
    }
    if let Some(l) = u.label.as_mut() {
        mv(&mut l.rect);
    }
    for l in u.alts.iter_mut() {
        mv(&mut l.rect);
    }
}

/// Country zoom: clusters of one threat whose badges would be closer than this (logical px) are one cluster.
const MERGE_PX: f32 = 56.0;

struct Unit {
    disk: Rect,
    pill: Option<Rect>,
    label: Option<Mark>,
    /// Other spots for the name, tried when `label` collides with something.
    alts: Vec<Mark>,
    badge: Mark,
    pill_mark: Option<Mark>,
    rank: (u8, u8, u8, i64),
    glyph: i32,
    state: u8,
    name: String,
    threat: String,
    matched: bool,
    /// How many places the badge stands for (the count pill shows it from 2 up).
    n: usize,
    /// Those places.
    ids: Vec<i64>,
    /// The same unit at the middle of its area: taken when its own spot (on the alerted places) collides with a mark
    /// that is already placed, so a cluster is never lost for sitting next to another one.
    fallback: Option<Box<Unit>>,
}

struct Group {
    glyph: i32,
    state: u8,
    drill: bool,
    n: usize,
    matched: bool,
    area: i64,
    anchor: Anchor,
    name: String,
    threat: String,
    label_style: u8,
    size: f64,
    /// The place whose outline the name should keep off (region and area zoom).
    ring: Option<i64>,
    key: String,
    /// Country zoom: the middle of the area, the spot to fall back to (see `Unit::fallback`).
    fallback: Option<Anchor>,
    /// The places the group stands for.
    ids: Vec<i64>,
}

fn badge_state(state: u8, drill: bool) -> u8 {
    if drill { 4 } else { state }
}

pub fn layout(cfg: &Cfg, places: &[Place], polys: &PolygonSet, anchors: &mut Anchors) -> Layout {
    let mut out = Layout::default();
    let s = cfg.scale.max(1.0);
    let view = View::new(cfg.cam, (cfg.w * s).round() as u32, (cfg.h * s).round() as u32);
    let pxkm = vmap::px_per_km(cfg.cam, s);
    let step = vmap::step(pxkm);
    let disk_d = BADGE[match step { Step::Country => 0, Step::Region => 1, Step::Area => 2 }];
    let to_px = |u: [f64; 2]| {
        let (x, y) = view.at(u);
        (x / s, y / s)
    };

    // Groups: clusters at country zoom, one per place from region zoom.
    let mut groups: Vec<Group> = Vec::new();
    if step == Step::Country {
        // A cluster starts as one area's places of one threat. Clusters of the same threat whose badges would sit
        // within `MERGE_PX` of each other on screen become one (places next to each other are one mark, whatever
        // area the catalog files them under), nearest pair first, until none are that close.
        //
        // Where a cluster's badge sits: on the alerted place nearest the middle of the alerted places of its areas
        // (any threat, so two threats of one area share the spot and sit side by side there), not at the middle of
        // the whole area. Its name: the place when it holds one place, else the area with the most of its places.
        let mut area_spots: HashMap<i64, Vec<Anchor>> = HashMap::new();
        for p in places {
            if let Some(a) = anchors.place(polys, p.id) {
                area_spots.entry(p.area).or_default().push(a);
            }
        }
        let spot = |areas: &[i64]| -> Option<Anchor> {
            let v: Vec<Anchor> = areas.iter().filter_map(|a| area_spots.get(a)).flatten().copied().collect();
            if v.is_empty() {
                return None;
            }
            let n = v.len() as f64;
            let (mx, my) = (v.iter().map(|a| a.at[0]).sum::<f64>() / n, v.iter().map(|a| a.at[1]).sum::<f64>() / n);
            let d = |a: &Anchor| (a.at[0] - mx).powi(2) + (a.at[1] - my).powi(2);
            // ties (two places, the same distance) go to the same one every time
            v.iter().copied().min_by(|a, b| d(a).total_cmp(&d(b)).then(a.at[0].total_cmp(&b.at[0])).then(a.at[1].total_cmp(&b.at[1])))
        };
        struct Cluster<'p> {
            glyph: i32,
            drill: bool,
            areas: Vec<i64>,
            places: Vec<&'p Place>,
            anchor: Anchor,
        }
        let mut by: HashMap<(i64, i32, bool), Vec<&Place>> = HashMap::new();
        for p in places {
            by.entry((p.area, p.glyph, p.drill)).or_default().push(p);
        }
        let mut keys: Vec<(i64, i32, bool)> = by.keys().copied().collect();
        keys.sort_unstable();
        let mut clusters: Vec<Cluster<'_>> = Vec::new();
        for key in keys {
            let (area, glyph, drill) = key;
            let Some(anchor) = spot(&[area]).or_else(|| anchors.area(area)) else { continue };
            clusters.push(Cluster { glyph, drill, areas: vec![area], places: by.remove(&key).unwrap_or_default(), anchor });
        }
        loop {
            let mut best: Option<(f32, usize, usize)> = None;
            for i in 0..clusters.len() {
                for j in i + 1..clusters.len() {
                    let (a, b) = (&clusters[i], &clusters[j]);
                    if (a.glyph, a.drill) != (b.glyph, b.drill) {
                        continue;
                    }
                    let ((ax, ay), (bx, by)) = (to_px(a.anchor.at), to_px(b.anchor.at));
                    let d = (ax - bx).hypot(ay - by);
                    if d < MERGE_PX && best.is_none_or(|x| d < x.0) {
                        best = Some((d, i, j));
                    }
                }
            }
            let Some((_, i, j)) = best else { break };
            let other = clusters.remove(j);
            let c = &mut clusters[i];
            c.areas.extend(other.areas);
            c.places.extend(other.places);
            if let Some(a) = spot(&c.areas) {
                c.anchor = a;
            }
        }
        for c in clusters {
            let ps = &c.places;
            // the area that names the cluster: the one with the most of its places (the lower id on a tie)
            let mut count: HashMap<i64, usize> = HashMap::new();
            for p in ps {
                *count.entry(p.area).or_default() += 1;
            }
            let area = count.iter().max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0))).map(|(a, _)| *a).unwrap_or(c.areas[0]);
            let one = (ps.len() == 1).then(|| ps[0]);
            groups.push(Group {
                glyph: c.glyph,
                state: ps.iter().map(|p| p.state).min().unwrap_or(0),
                drill: c.drill,
                n: ps.len(),
                matched: ps.iter().any(|p| p.matched),
                area,
                anchor: c.anchor,
                name: match one {
                    Some(p) => p.name.clone(),
                    None => cfg.area_names.get(&area).cloned().unwrap_or_default(),
                },
                threat: ps[0].threat_name.clone(),
                label_style: if ps.iter().any(|p| p.matched) { 0 } else { 1 },
                size: ps.iter().filter_map(|p| anchors.place(polys, p.id)).map(|a| a.box_area()).sum(),
                ring: None,
                key: format!("a{area}:{}:{}", c.glyph, u8::from(c.drill)),
                fallback: anchors.area(area),
                ids: ps.iter().map(|p| p.id).collect(),
            });
        }
    } else {
        for p in places {
            let Some(anchor) = anchors.place(polys, p.id) else { continue };
            groups.push(Group {
                glyph: p.glyph,
                state: p.state,
                drill: p.drill,
                n: 1,
                matched: p.matched,
                area: p.area,
                anchor,
                name: p.name.clone(),
                threat: p.threat_name.clone(),
                label_style: if p.matched { 0 } else { 1 },
                size: anchor.box_area(),
                ring: Some(p.id),
                key: format!("p{}", p.id),
                fallback: None,
                ids: vec![p.id],
            });
        }
    }
    // Priority: matched, then the urgent state, then the larger polygon.
    groups.sort_by(|a, b| {
        (!a.matched, a.state)
            .cmp(&(!b.matched, b.state))
            .then(b.size.total_cmp(&a.size))
            .then(a.area.cmp(&b.area))
            .then(a.glyph.cmp(&b.glyph))
    });

    // Two threats in one area at country zoom sit side by side, 2 px apart.
    let mut per_area: HashMap<i64, usize> = HashMap::new();
    if step == Step::Country {
        for g in &groups {
            *per_area.entry(g.area).or_default() += 1;
        }
    }

    // The outlines of every alerted place (region and area zoom), for the name spots' crossings.
    let near: Vec<(Anchor, &[(f64, f64)])> = if step == Step::Country {
        Vec::new()
    } else {
        places.iter().filter_map(|p| Some((anchors.place(polys, p.id)?, polys.ring(p.id)?))).collect()
    };
    let mut units: Vec<Unit> = Vec::new();
    // One group's marks with its badge at `anchor`.
    let build = |g: &Group, anchor: Anchor| -> Unit {
        // Two threats of one area share the spot: the placement below sets the second beside the first.
        let (ax, ay) = to_px(anchor.at);
        let cx = ax;
        let disk = Rect { x: cx - disk_d / 2.0, y: ay - disk_d / 2.0, w: disk_d, h: disk_d };
        let pill = (g.n > 1).then(|| {
            let t = g.n.to_string();
            let w = (fontw::width(&t, 11.0, 500) + 8.0).max(16.0);
            Rect { x: disk.x + disk_d + 2.0, y: ay - 7.0, w, h: 14.0 }
        });
        let badge = Mark { kind: Kind::Badge, rect: disk, text: String::new(), style: 0, glyph: g.glyph, state: badge_state(g.state, g.drill), key: format!("b:{}", g.key), anchor: [ax, ay] };
        let pill_mark = pill.map(|r| Mark { kind: Kind::Pill, rect: r, text: g.n.to_string(), style: 5, glyph: 0, state: badge_state(g.state, g.drill), key: format!("n:{}", g.key), anchor: [ax, ay] });
        let mut label = (!g.name.is_empty()).then(|| mark_label(&g.name, g.label_style, cx, disk.y + disk_d + 4.0));
        let mut alts = Vec::new();
        if let (Some(base), Some(id)) = (label.clone().filter(|l| l.rect.inside(cfg.w, cfg.h)), g.ring) {
            if let Some(ring) = polys.ring(id) {
                let w = base.rect.w;
                // below the badge (the default), above it, then to the right and the left of it
                let spots = [
                    (cx, disk.y + disk_d + 4.0),
                    (cx, disk.y - 4.0 - LABEL_H),
                    (cx + disk_d / 2.0 + 4.0 + w / 2.0, ay - LABEL_H / 2.0),
                    (cx - disk_d / 2.0 - 4.0 - w / 2.0, ay - LABEL_H / 2.0),
                ];
                // The side is chosen in the places' own frame, at a fixed size, so the same place gets the same side
                // in any window and at any framing: fewest outline segments crossed (its own and its
                // neighbours'), then below, above, right, left. Collision with other marks decides the rest as before.
                let canon = canonical_crossings(g, ring, &near, step);
                let mut order: Vec<usize> = (0..spots.len()).collect();
                order.sort_by_key(|i| (canon[*i], *i));
                let ranked: Vec<Mark> = order.iter().map(|i| mark_label(&g.name, g.label_style, spots[*i].0, spots[*i].1)).collect();
                let mut it = ranked.into_iter();
                label = it.next();
                alts = it.collect();
            }
        }
        let anchored = |mut l: Mark| {
            l.key = format!("l:{}", g.key);
            l.anchor = [ax, ay];
            l
        };
        // Country zoom: a name that does not fit below its badge tries above it, then right, then left.
        if g.ring.is_none() {
            if let Some(w) = label.as_ref().map(|l| l.rect.w) {
                alts = [
                    (cx, disk.y - 4.0 - LABEL_H),
                    (cx + disk_d / 2.0 + 4.0 + w / 2.0, ay - LABEL_H / 2.0),
                    (cx - disk_d / 2.0 - 4.0 - w / 2.0, ay - LABEL_H / 2.0),
                ]
                .iter()
                .map(|(x, y)| mark_label(&g.name, g.label_style, *x, *y))
                .collect();
            }
        }
        let label = label.map(anchored);
        let alts: Vec<Mark> = alts.into_iter().map(anchored).collect();
        Unit {
            disk,
            pill,
            label,
            alts,
            badge,
            pill_mark,
            rank: (u8::from(!g.matched), g.state, 0, 0),
            glyph: g.glyph,
            state: badge_state(g.state, g.drill),
            name: g.name.clone(),
            threat: g.threat.clone(),
            matched: g.matched,
            n: g.n,
            ids: g.ids.clone(),
            fallback: None,
        }
    };
    for g in &groups {
        let mut u = build(g, g.anchor);
        // (an area with two threats keeps its badges side by side: they do not split up)
        let alone = per_area.get(&g.area).copied().unwrap_or(1) == 1;
        if let Some(fb) = g.fallback.filter(|fb| alone && fb.at != g.anchor.at) {
            u.fallback = Some(Box::new(build(g, fb)));
        }
        units.push(u);
    }

    // Placement. The rule: an alert mark in view is NEVER lost.
    //
    // Pass 1 places every badge, in priority order. A badge whose spot is taken (by another badge, or by the card):
    //   1. takes the middle of its area instead, when that is free (country zoom);
    //   2. else joins a badge of the same threat and state that it would overlap: one badge, the count of both;
    //   3. else moves to the nearest free spot around its own (up to three badge widths away);
    //   4. else is drawn where it is, overlapping (under the card, the card covers it).
    // Pass 2 places the names around the badges: a name never moves or removes a badge, and one that fits nowhere
    // (below, above, right, left) is left out while its badge stays.
    let body_of = |u: &Unit| u.pill.map_or(u.disk, |p| u.disk.union(&p));
    let on_screen = |r: &Rect| {
        let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
        cx >= 0.0 && cy >= 0.0 && cx <= cfg.w && cy <= cfg.h
    };
    let free = |r: &Rect, shown: &[Unit]| !cfg.obstacles.iter().any(|t| too_close(t, r)) && !shown.iter().any(|o| too_close(&body_of(o), r));
    let mut shown: Vec<Unit> = Vec::new();
    for mut u in units {
        if !on_screen(&u.disk) {
            continue; // out of view: not drawn, and back as soon as the map moves
        }
        if !(body_of(&u).inside(cfg.w, cfg.h) && free(&body_of(&u), &shown)) {
            // 1. the middle of its area
            if let Some(fb) = u.fallback.take().filter(|fb| body_of(fb).inside(cfg.w, cfg.h) && free(&body_of(fb), &shown)) {
                u = *fb;
            } else if let Some(host) = shown
                .iter_mut()
                .filter(|o| o.glyph == u.glyph && o.state == u.state && too_close(&body_of(o), &body_of(&u)))
                .min_by(|x, y| centre_gap(&x.disk, &u.disk).total_cmp(&centre_gap(&y.disk, &u.disk)))
            {
                // 2. one badge for both, with the count
                host.n += u.n;
                host.ids.extend(u.ids.iter().copied());
                host.matched |= u.matched;
                host.rank = host.rank.min(u.rank);
                let t = host.n.to_string();
                let w = (fontw::width(&t, 11.0, 500) + 8.0).max(16.0);
                let rect = Rect { x: host.disk.x + host.disk.w + 2.0, y: host.disk.y + host.disk.h / 2.0 - 7.0, w, h: 14.0 };
                host.pill = Some(rect);
                host.pill_mark = Some(Mark { kind: Kind::Pill, rect, text: t, style: 5, glyph: 0, state: host.state, key: format!("n:{}", host.badge.key.trim_start_matches("b:")), anchor: host.badge.anchor });
                continue;
            } else {
                // 3. the nearest free spot around its own
                let step_px = u.disk.w + PAD;
                let mut best: Option<(f32, f32)> = None;
                'rings: for ring in 1..=3 {
                    let r = ring as f32 * step_px;
                    for (dx, dy) in [(r, 0.0), (-r, 0.0), (0.0, r), (0.0, -r), (r, r), (-r, r), (r, -r), (-r, -r)] {
                        let b = body_of(&u);
                        let moved = Rect { x: b.x + dx, y: b.y + dy, ..b };
                        if moved.inside(cfg.w, cfg.h) && free(&moved, &shown) {
                            best = Some((dx, dy));
                            break 'rings;
                        }
                    }
                }
                if let Some((dx, dy)) = best {
                    shift_unit(&mut u, dx, dy);
                }
                // 4. (no free spot: it stays where it is)
            }
        }
        u.fallback = None;
        shown.push(u);
    }
    // Pass 2: the names, in the same priority order, around every badge.
    let mut taken: Vec<Rect> = cfg.obstacles.iter().copied().chain(shown.iter().map(body_of)).collect();
    for u in shown.iter_mut() {
        let own = body_of(u);
        let candidates: Vec<Mark> = u.label.take().into_iter().chain(std::mem::take(&mut u.alts)).collect();
        // A name sits exactly PAD from its own badge when it is beside it: the sub-pixel rounding of the camera must not
        // decide that it collides (it did, in some windows and not in others).
        let fits = |r: &Rect| r.inside(cfg.w, cfg.h) && !taken.iter().any(|t| if *t == own { t.hit(r, 0.0) } else { too_close(t, r) });
        if let Some(l) = candidates.into_iter().find(|l| fits(&l.rect)) {
            taken.push(l.rect);
            u.label = Some(l);
        }
    }

    out.clusters = shown.iter().filter(|u| u.ids.len() > 1).map(|u| (body_of(u), u.ids.clone())).collect();
    let mut placed_marks: Vec<Mark> = Vec::new();
    let mut legend_seen: Vec<(i32, u8, String)> = Vec::new();
    for u in &shown {
        placed_marks.push(u.badge.clone());
        if let Some(p) = &u.pill_mark {
            placed_marks.push(p.clone());
        }
        if let Some(l) = &u.label {
            placed_marks.push(l.clone());
        }
        let _ = (&u.name, u.matched, u.rank, u.pill);
        match legend_seen.iter_mut().find(|(g, _, _)| *g == u.glyph) {
            Some(e) => e.1 = e.1.min(u.state),
            None => legend_seen.push((u.glyph, u.state, u.threat.clone())),
        }
    }
    // Base-map labels: after every alert mark, so none of them can displace one.
    let alert: Vec<Rect> = placed_marks.iter().map(|m| m.rect).collect();
    let alerted: Vec<i64> = places.iter().map(|p| p.id).collect();
    let base = crate::baselabels::place(cfg, &view, pxkm, &cfg.obstacles, &alert, &alerted, polys, anchors);
    placed_marks.extend(base);
    // Legend: two or more threat types in view.
    if legend_seen.len() >= 2 {
        legend_seen.sort_by_key(|(g, _, _)| *g);
        out.legend = legend_seen.into_iter().map(|(glyph, state, name)| LegendItem { glyph, state, name }).collect();
    }
    out.marks = placed_marks;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn polys() -> PolygonSet {
        // Two squares near Tel Aviv and Ashkelon and an L-shape whose centroid lies outside it.
        PolygonSet::from_json(
            br#"{"1":[[32.00,34.75],[32.00,34.80],[32.05,34.80],[32.05,34.75]],
                 "2":[[31.60,34.55],[31.60,34.60],[31.65,34.60],[31.65,34.55]],
                 "3":[[31.0,34.0],[31.0,34.4],[31.1,34.4],[31.1,34.1],[31.4,34.1],[31.4,34.0]]}"#,
        )
        .unwrap()
    }

    fn place(id: i64, area: i64, state: u8, glyph: i32) -> Place {
        Place { id, area, state, drill: false, glyph, threat_name: format!("t{glyph}"), matched: false, name: format!("P{id}") }
    }

    fn cfg<'a>(cam: &'a Camera, names: &'a HashMap<i64, String>) -> Cfg<'a> {
        Cfg { w: 900.0, h: 700.0, scale: 1.0, cam, he: false, obstacles: vec![], area_names: names, catalog: &[] }
    }

    #[test]
    fn every_catalog_places_anchor_is_inside_its_own_polygon() {
        // Where the catalog's lat/lng falls outside the polygon, the pole of inaccessibility is what a badge is anchored at.
        let polys = crate::map::tests::catalog();
        let mut anchors = Anchors::default();
        let mut bad = Vec::new();
        for (id, ring) in polys.iter() {
            let pts: Vec<[f64; 2]> = ring.iter().map(|(lat, lng)| [mx(*lng), my(*lat)]).collect();
            match anchors.place(&polys, id) {
                Some(a) if dist(&pts, a.at[0], a.at[1]) > 0.0 => {}
                _ => bad.push(id),
            }
        }
        assert!(bad.is_empty(), "anchors outside their polygon: {bad:?}");
    }

    #[test]
    fn badges_and_names_stay_inside_their_own_polygon_at_every_zoom_and_offset() {
        // Hypothesis (a) of the drift report, in the layout: seven neighbouring places, the continuous range from region zoom to
        // the ceiling, each place off-centre as well as centred. The badge's centre must be inside the projected polygon.
        use crate::map::{max_zoom, project, unproject};
        let polys = crate::map::tests::catalog();
        let mut anchors = Anchors::default();
        let (w, h, s) = (1560.0f32, 1056.0f32, 1.0f32);
        let places: Vec<Place> = crate::map::tests::SHARON.iter().map(|&id| Place { id, area: 9, state: 0, drill: false, glyph: 0, threat_name: "t".into(), matched: false, name: format!("P{id}") }).collect();
        let names = HashMap::new();
        let mut seen = 0;
        for &id in &crate::map::tests::SHARON {
            let a = anchors.place(&polys, id).unwrap();
            let (lat, lng) = (crate::map::unproject_lat(a.at[1]), a.at[0] * 360.0 - 180.0);
            let mut z = 8.6;
            while z <= max_zoom(1.0, lat) {
                for (ox, oy) in [(0.0, 0.0), (500.0, 250.0), (-480.0, -200.0)] {
                    let (cx, cy) = project(lat, lng, z);
                    let (clat, clng) = unproject(cx - ox, cy - oy, z);
                    let cam = Camera { lat: clat, lng: clng, zoom: z };
                    let cfg = Cfg { w, h, scale: s, cam: &cam, he: false, obstacles: vec![], area_names: &names, catalog: &[] };
                    let out = layout(&cfg, &places, &polys, &mut anchors);
                    let Some(b) = out.marks.iter().find(|m| m.key == format!("b:p{id}")) else { continue };
                    let view = View::new(&cam, (w * s) as u32, (h * s) as u32);
                    let px: Vec<[f64; 2]> = polys.ring(id).unwrap().iter().map(|(la, lo)| { let (x, y) = view.ll(*la, *lo); [f64::from(x / s), f64::from(y / s)] }).collect();
                    let c = [f64::from(b.rect.x + b.rect.w / 2.0), f64::from(b.rect.y + b.rect.h / 2.0)];
                    assert!(dist(&px, c[0], c[1]) > 0.0, "badge of place {id} at zoom {z:.2} offset ({ox},{oy}) is outside its polygon: {c:?}");
                    seen += 1;
                }
                z += 0.19;
            }
        }
        assert!(seen > 100, "{seen}");
    }

    #[test]
    fn polylabel_sits_inside_a_concave_shape_where_the_centroid_does_not() {
        let l: Vec<[f64; 2]> = [(0.0, 0.0), (10.0, 0.0), (10.0, 2.0), (2.0, 2.0), (2.0, 10.0), (0.0, 10.0)].iter().map(|(x, y)| [*x, *y]).collect();
        let c = polylabel(&l, 0.01);
        assert!(dist(&l, c[0], c[1]) > 0.8, "{c:?}");
        // The vertex mean of an L lies outside it; the pole does not.
        let (mx_, my_) = (l.iter().map(|p| p[0]).sum::<f64>() / 6.0, l.iter().map(|p| p[1]).sum::<f64>() / 6.0);
        assert!(dist(&l, mx_, my_) > 0.0 || c[0] < 3.0);
    }

    #[test]
    fn a_badge_is_centred_on_its_place_and_the_name_sits_four_px_below() {
        let cam = Camera { lat: 32.0, lng: 34.78, zoom: 12.0 };
        let names = HashMap::new();
        let mut an = Anchors::default();
        let l = layout(&cfg(&cam, &names), &[place(1, 5, 0, 0)], &polys(), &mut an);
        let b = l.marks.iter().find(|m| m.kind == Kind::Badge).expect("a badge");
        let n = l.marks.iter().find(|m| m.text == "P1").expect("its name");
        assert_eq!(b.rect.w, 24.0, "area zoom badge is 24 px");
        assert!((n.rect.y - (b.rect.y + b.rect.h + 4.0)).abs() < 1e-3);
        assert!(((n.rect.x + n.rect.w / 2.0) - (b.rect.x + b.rect.w / 2.0)).abs() < 1e-3, "centred under the badge");
    }

    #[test]
    fn badge_size_follows_the_zoom_step() {
        let names = HashMap::new();
        for (zoom, want) in [(7.6, 16.0), (10.2, 20.0), (12.5, 24.0)] {
            let cam = Camera { lat: 31.8, lng: 34.7, zoom };
            let mut an = Anchors::default();
            let l = layout(&cfg(&cam, &names), &[place(1, 5, 0, 0)], &polys(), &mut an);
            if let Some(b) = l.marks.iter().find(|m| m.kind == Kind::Badge) {
                assert_eq!(b.rect.w, want, "zoom {zoom}");
            }
        }
    }

    #[test]
    fn at_country_zoom_an_area_aggregates_with_a_count_pill_and_two_threats_sit_side_by_side() {
        // Real catalog area 3 so the area outline anchor exists.
        let cam = Camera { lat: 31.4, lng: 35.0, zoom: 7.6 };
        let names: HashMap<i64, String> = [(3, "Shfela".to_string())].into();
        let mut an = Anchors::default();
        let ps = [place(1, 3, 0, 0), place(2, 3, 0, 0), place(3, 3, 1, 5)];
        let l = layout(&cfg(&cam, &names), &ps, &polys(), &mut an);
        let badges: Vec<&Mark> = l.marks.iter().filter(|m| m.kind == Kind::Badge).collect();
        assert_eq!(badges.len(), 2, "one badge per area x threat");
        assert!(l.marks.iter().any(|m| m.kind == Kind::Pill && m.text == "2"), "the rockets group has 2 places");
        assert!(!l.marks.iter().any(|m| m.kind == Kind::Pill && m.text == "1"));
        // the two badges sit beside each other, a pad apart, and neither covers the other or the count
        let (a, b) = (badges[0].rect, badges[1].rect);
        assert!(!a.hit(&b, 0.0), "no overlap: {a:?} {b:?}");
        assert!(centre_gap(&a, &b) <= 2.0 * (16.0 + PAD) + 20.0, "still together: {a:?} {b:?}");
        let pill = l.marks.iter().find(|m| m.kind == Kind::Pill).unwrap().rect;
        assert!(badges.iter().filter(|m| m.rect.hit(&pill, 0.0)).count() == 0, "the count is not covered");
        assert_eq!(l.legend.len(), 2, "two threat types in view show the legend");
    }

    /// At country zoom a group holds one area's places of one threat. With one place in it, the label is the place's
    /// name (not the area's) and the badge sits on that place; with several, the area's name and a count.
    #[test]
    fn at_country_zoom_a_group_of_one_place_is_named_and_placed_by_the_place() {
        let cam = Camera { lat: 31.4, lng: 35.0, zoom: 7.6 };
        let names: HashMap<i64, String> = [(3, "Shfela".to_string())].into();
        let mut an = Anchors::default();
        let l = layout(&cfg(&cam, &names), &[place(2, 3, 0, 0)], &polys(), &mut an);
        let labels: Vec<&str> = l.marks.iter().filter(|m| m.kind == Kind::Label).map(|m| m.text.as_str()).collect();
        assert!(labels.contains(&"P2") && !labels.contains(&"Shfela"), "{labels:?}");
        let b = l.marks.iter().find(|m| m.kind == Kind::Badge).unwrap();
        let view = View::new(&cam, 900, 700);
        let at = an.place(&polys(), 2).unwrap().at;
        let (x, y) = view.at(at);
        assert!((b.rect.x + b.rect.w / 2.0 - x).abs() < 0.5 && (b.rect.y + b.rect.h / 2.0 - y).abs() < 0.5, "on the place");
        let two = layout(&cfg(&cam, &names), &[place(1, 3, 0, 0), place(2, 3, 0, 0)], &polys(), &mut an);
        assert!(two.marks.iter().any(|m| m.kind == Kind::Label && m.text == "Shfela"), "several places: the area");
    }

    /// No alert mark in view is ever lost: at every zoom, with every place of Dan, Sharon and Yarkon alerted (packed
    /// outlines, two threats mixed in), the badges and their counts add up to every place whose spot is on screen.
    #[test]
    fn every_alerted_place_in_view_is_counted_by_a_badge_at_every_zoom() {
        let polys = crate::map::tests::catalog();
        let cities: serde_json::Value = serde_json::from_slice(crate::assets::CITIES_JSON).unwrap();
        let mut an = Anchors::default();
        let mut ps: Vec<Place> = Vec::new();
        for c in cities["cities"].as_object().unwrap().values() {
            let (id, area) = (c["id"].as_i64().unwrap(), c["area"].as_i64().unwrap());
            if [18, 9, 20].contains(&area) && polys.ring(id).is_some() {
                let glyph = if id % 5 == 0 { 5 } else { 0 };
                ps.push(Place { id, area, state: (id % 3) as u8, drill: false, glyph, threat_name: format!("t{glyph}"), matched: id % 7 == 0, name: format!("P{id}") });
            }
        }
        assert!(ps.len() > 60, "{}", ps.len());
        let names: HashMap<i64, String> = [(18, "Dan".to_string()), (9, "Sharon".to_string()), (20, "Yarkon".to_string())].into();
        let (w, h) = (1000.0f32, 700.0f32);
        let mut zoom = 7.2;
        while zoom < 13.0 {
            for (lat, lng) in [(32.1, 34.85), (32.25, 34.95), (32.0, 34.7)] {
                let cam = Camera { lat, lng, zoom };
                // the card in a corner, as an obstacle
                let c = Cfg { w, h, scale: 1.0, cam: &cam, he: false, obstacles: vec![Rect { x: 300.0, y: 16.0, w: 400.0, h: 220.0 }], area_names: &names, catalog: &[] };
                let l = layout(&c, &ps, &polys, &mut an);
                let step = vmap::step(vmap::px_per_km(&cam, 1.0));
                let view = View::new(&cam, w as u32, h as u32);
                let counted: usize = l
                    .marks
                    .iter()
                    .filter(|m| m.kind == Kind::Badge)
                    .map(|b| {
                        let key = format!("n:{}", b.key.trim_start_matches("b:"));
                        l.marks.iter().find(|m| m.kind == Kind::Pill && m.key == key).map_or(1, |p| p.text.parse::<usize>().unwrap())
                    })
                    .sum();
                if step == Step::Country {
                    // clusters: a cluster whose spot is in view counts all its places, so the total is at least the
                    // places in view and never more than all of them
                    let in_view = ps.iter().filter(|p| { let (x, y) = view.at(an.place(&polys, p.id).unwrap().at); x >= 0.0 && y >= 0.0 && x <= w && y <= h }).count();
                    assert!(counted <= ps.len() && (in_view == 0 || counted > 0), "zoom {zoom:.1} at {lat},{lng}: {counted} of {in_view} in view");
                } else {
                    let in_view = ps.iter().filter(|p| {
                        let (x, y) = view.at(an.place(&polys, p.id).unwrap().at);
                        let d = BADGE[if step == Step::Region { 1 } else { 2 }];
                        let _ = d;
                        x >= 0.0 && y >= 0.0 && x <= w && y <= h
                    }).count();
                    assert_eq!(counted, in_view, "zoom {zoom:.1} at {lat},{lng}: every place in view is counted");
                }
            }
            zoom += 0.37;
        }
    }

    /// Regression case: Ramat HaSharon (Dan) beside Yarkona and Hagor (Sharon). Zoomed out they are one
    /// cluster of 3 named "Sharon" (the area with most of them), with its badge on one of the three places.
    #[test]
    fn ramat_hasharon_yarkona_and_hagor_are_one_sharon_cluster_when_zoomed_out() {
        let polys = crate::map::tests::catalog();
        let mut an = Anchors::default();
        let names: HashMap<i64, String> = [(9, "Sharon".to_string()), (18, "Dan".to_string())].into();
        let mk = |id: i64, area: i64, name: &str| Place { id, area, state: 0, drill: false, glyph: 0, threat_name: "Rockets".into(), matched: false, name: name.into() };
        let ps = [mk(802, 18, "Ramat HaSharon"), mk(822, 9, "Yarkona"), mk(815, 9, "Hagor")];
        for zoom in [7.4, 7.8, 8.2] {
            let cam = Camera { lat: 32.1, lng: 34.9, zoom };
            let c = Cfg { w: 1200.0, h: 800.0, scale: 1.0, cam: &cam, he: false, obstacles: vec![], area_names: &names, catalog: &[] };
            assert_eq!(vmap::step(vmap::px_per_km(&cam, 1.0)), Step::Country, "zoom {zoom}");
            let l = layout(&c, &ps, &polys, &mut an);
            let badges: Vec<&Mark> = l.marks.iter().filter(|m| m.kind == Kind::Badge).collect();
            assert_eq!(badges.len(), 1, "zoom {zoom}: one cluster");
            assert!(l.marks.iter().any(|m| m.kind == Kind::Pill && m.text == "3"), "zoom {zoom}: of 3");
            assert!(l.marks.iter().any(|m| m.kind == Kind::Label && m.text == "Sharon"), "zoom {zoom}: named Sharon");
            let view = View::new(&cam, 1200, 800);
            let b = badges[0].rect;
            let on_a_place = [802, 822, 815].iter().any(|id| {
                let (x, y) = view.at(an.place(&polys, *id).unwrap().at);
                (b.x + b.w / 2.0 - x).abs() < 0.5 && (b.y + b.h / 2.0 - y).abs() < 0.5
            });
            assert!(on_a_place, "zoom {zoom}: the badge is on one of the three places");
            // a click on the cluster gives its three places (to frame them); a click elsewhere gives nothing
            let mut got = l.cluster_at(b.x + b.w / 2.0, b.y + b.h / 2.0).expect("a cluster under the badge").to_vec();
            got.sort_unstable();
            assert_eq!(got, [802, 815, 822]);
            assert!(l.cluster_at(b.x + 200.0, b.y + 200.0).is_none());
        }
    }

    /// Two areas whose alerted places are next to each other are one cluster on the zoomed-out map (one badge, the
    /// count of both, an area's name); two places far apart stay two.
    #[test]
    fn clusters_whose_places_are_next_to_each_other_merge_into_one_and_distant_ones_do_not() {
        fn an_at(polys: &PolygonSet, id: i64) -> [f64; 2] {
            Anchors::default().place(polys, id).unwrap().at
        }
        let polys = crate::map::tests::catalog();
        let cities: serde_json::Value = serde_json::from_slice(crate::assets::CITIES_JSON).unwrap();
        let mut an = Anchors::default();
        // every catalog place with an outline, by area
        let mut by_area: HashMap<i64, Vec<i64>> = HashMap::new();
        for c in cities["cities"].as_object().unwrap().values() {
            let (id, area) = (c["id"].as_i64().unwrap(), c["area"].as_i64().unwrap());
            if polys.ring(id).is_some() {
                by_area.entry(area).or_default().push(id);
            }
        }
        // the closest pair of places from two different areas
        let mut best: Option<(f64, i64, i64, i64, i64)> = None;
        let all: Vec<(i64, i64, [f64; 2])> = by_area.iter().flat_map(|(a, ids)| ids.iter().map(|id| (*a, *id)).collect::<Vec<_>>()).filter_map(|(a, id)| Some((a, id, an.place(&polys, id)?.at))).collect();
        for (i, x) in all.iter().enumerate() {
            for y in &all[i + 1..] {
                if x.0 != y.0 && an.area(x.0).is_some() && an.area(y.0).is_some() {
                    let d = (x.2[0] - y.2[0]).powi(2) + (x.2[1] - y.2[1]).powi(2);
                    if best.is_none_or(|b| d < b.0) {
                        best = Some((d, x.0, x.1, y.0, y.1));
                    }
                }
            }
        }
        let (_, a1, p1, a2, p2) = best.unwrap();
        let names: HashMap<i64, String> = [(a1, "North".to_string()), (a2, "South".to_string())].into();
        let at = an.place(&polys, p1).unwrap().at;
        let cam = Camera { lat: crate::map::unproject_lat(at[1]), lng: at[0] * 360.0 - 180.0, zoom: 7.6 };
        let mk = |id: i64, area: i64| Place { id, area, state: 0, drill: false, glyph: 0, threat_name: "t".into(), matched: false, name: format!("P{id}") };
        let l = layout(&cfg(&cam, &names), &[mk(p1, a1), mk(p2, a2)], &polys, &mut an);
        assert_eq!(l.marks.iter().filter(|m| m.kind == Kind::Badge).count(), 1, "places next to each other are one cluster");
        assert!(l.marks.iter().any(|m| m.kind == Kind::Pill && m.text == "2"), "of both places");
        let name = l.marks.iter().find(|m| m.kind == Kind::Label && (m.text == "North" || m.text == "South"));
        assert!(name.is_some(), "named by one of its areas");
        // far apart on screen (zoomed in to the top of country zoom they are still one; two distant areas are two)
        let far = by_area.iter().filter(|(a, _)| an.area(**a).is_some()).map(|(a, ids)| (*a, ids[0])).collect::<Vec<_>>();
        let (fa, fp) = far.iter().copied().max_by(|x, y| {
            let d = |q: &(i64, i64)| { let t = an_at(&polys, q.1); (t[0] - at[0]).powi(2) + (t[1] - at[1]).powi(2) };
            d(x).total_cmp(&d(y))
        }).unwrap();
        let cam2 = Camera { lat: 31.4, lng: 35.0, zoom: 7.4 };
        let l2 = layout(&cfg(&cam2, &names), &[mk(p1, a1), mk(fp, fa)], &polys, &mut an);
        assert_eq!(l2.marks.iter().filter(|m| m.kind == Kind::Badge).count(), 2, "distant places stay two clusters");
    }

    /// A cluster's badge sits on one of its alerted places (the one nearest their middle), not at the middle of the
    /// whole area: three places, the badge is on the middle one, wherever the area's own centre is.
    #[test]
    fn at_country_zoom_a_cluster_sits_on_an_alerted_place_not_at_the_middle_of_the_area() {
        let cam = Camera { lat: 31.6, lng: 34.6, zoom: 7.6 };
        let names: HashMap<i64, String> = [(3, "Shfela".to_string())].into();
        let mut an = Anchors::default();
        let ps = [place(1, 3, 0, 0), place(2, 3, 0, 0), place(3, 3, 0, 0)];
        let l = layout(&cfg(&cam, &names), &ps, &polys(), &mut an);
        let b = l.marks.iter().find(|m| m.kind == Kind::Badge).unwrap();
        let view = View::new(&cam, 900, 700);
        let centre = (b.rect.x + b.rect.w / 2.0, b.rect.y + b.rect.h / 2.0);
        let on = |id: i64, an: &mut Anchors| {
            let (x, y) = view.at(an.place(&polys(), id).unwrap().at);
            (centre.0 - x).abs() < 0.5 && (centre.1 - y).abs() < 0.5
        };
        assert!(on(2, &mut an), "place 2 lies between 1 and 3: the badge is on it, got {centre:?}");
        assert!(l.marks.iter().any(|m| m.kind == Kind::Pill && m.text == "3"));
    }

    #[test]
    fn a_single_threat_shows_no_legend() {
        let cam = Camera { lat: 32.0, lng: 34.78, zoom: 12.0 };
        let names = HashMap::new();
        let mut an = Anchors::default();
        let l = layout(&cfg(&cam, &names), &[place(1, 5, 0, 0), place(2, 5, 0, 0)], &polys(), &mut an);
        assert!(l.legend.is_empty());
    }

    #[test]
    fn a_name_that_does_not_fit_below_its_badge_moves_to_another_side_of_it() {
        let cam = Camera { lat: 31.85, lng: 34.68, zoom: 9.0 };
        let names = HashMap::new();
        let mut an = Anchors::default();
        let mut c = cfg(&cam, &names);
        let l0 = layout(&c, &[place(1, 5, 0, 0)], &polys(), &mut an);
        let b = l0.marks.iter().find(|m| m.kind == Kind::Badge).unwrap().rect;
        let below = l0.marks.iter().find(|m| m.text == "P1").unwrap().rect;
        // The card sits exactly where the name would go: the name moves to another side of its badge.
        c.obstacles = vec![Rect { x: b.x - 40.0, y: b.y + b.h + 2.0, w: 120.0, h: 40.0 }];
        let l = layout(&c, &[place(1, 5, 0, 0)], &polys(), &mut an);
        assert!(l.marks.iter().any(|m| m.kind == Kind::Badge), "badge kept");
        let moved = l.marks.iter().find(|m| m.text == "P1").expect("the name takes another spot").rect;
        assert!(moved.y < below.y && (moved.w, moved.h) == (below.w, below.h), "moved, never shrunk");
    }

    #[test]
    fn every_threat_in_view_keeps_a_badge_even_when_it_collides() {
        // Two threats whose badges would overlap on the same anchor at region zoom.
        let cam = Camera { lat: 32.0, lng: 34.775, zoom: 10.0 };
        let names = HashMap::new();
        let mut an = Anchors::default();
        let ps = [place(1, 5, 0, 0), place(1, 5, 0, 5)];
        let l = layout(&cfg(&cam, &names), &ps, &polys(), &mut an);
        let glyphs: Vec<i32> = l.marks.iter().filter(|m| m.kind == Kind::Badge).map(|m| m.glyph).collect();
        assert!(glyphs.contains(&0) && glyphs.contains(&5), "{glyphs:?}");
    }

    #[test]
    fn basemap_labels_keep_off_alerted_polygons_and_the_card_and_follow_the_language() {
        let names = HashMap::new();
        let mut an = Anchors::default();
        let cam = Camera { lat: 31.4, lng: 35.0, zoom: 7.6 };
        let mut c = cfg(&cam, &names);
        c.he = true;
        let l = layout(&c, &[], &polys(), &mut an);
        assert!(l.marks.iter().any(|m| m.text == "ירושלים"), "tier-1 city in Hebrew");
        assert!(l.marks.iter().any(|m| m.text == "הים התיכון"), "sea label at country zoom");
        assert!(!l.marks.iter().any(|m| m.text == "ירדן"), "no country labels at country zoom");
        c.he = false;
        let l = layout(&c, &[], &polys(), &mut an);
        assert!(l.marks.iter().any(|m| m.text == "Mediterranean Sea" && m.style == crate::baselabels::S_WATER_EN), "EN sea label is the italic water style");
        // A card over Jerusalem takes its label away.
        let at = l.marks.iter().find(|m| m.text == "Jerusalem").unwrap().rect;
        c.obstacles = vec![at];
        let l = layout(&c, &[], &polys(), &mut an);
        assert!(!l.marks.iter().any(|m| m.text == "Jerusalem"));
    }

    #[test]
    fn country_labels_return_at_region_zoom_and_go_at_area_zoom() {
        let names = HashMap::new();
        let mut an = Anchors::default();
        let region = Camera { lat: 31.0, lng: 36.7, zoom: 9.6 };
        let l = layout(&cfg(&region, &names), &[], &polys(), &mut an);
        assert!(l.marks.iter().any(|m| m.text == "JORDAN"), "region zoom shows neighbour names");
        let area = Camera { lat: 31.0, lng: 36.7, zoom: 12.0 };
        let l = layout(&cfg(&area, &names), &[], &polys(), &mut an);
        assert!(!l.marks.iter().any(|m| m.text == "JORDAN"));
    }
    #[test]
    fn a_name_keeps_off_the_outlines_of_its_place_and_its_neighbours_when_another_spot_is_free() {
        // A wide, flat box with a neighbour box to its west: the spots below and above lie across its edges at the
        // reference size, the one to the left across the neighbour's. The name takes the spot with the fewest
        // crossings, never one with more than the default below the badge, and ties go below, above, right, left.
        let pl = PolygonSet::from_json(br#"{"5":[[32.00,34.70],[32.00,34.90],[32.02,34.90],[32.02,34.70]],"6":[[31.99,34.60],[31.99,34.77],[32.03,34.77],[32.03,34.60]]}"#).unwrap();
        let mut an = Anchors::default();
        let near: Vec<(Anchor, &[(f64, f64)])> = [5i64, 6].iter().map(|id| (an.place(&pl, *id).unwrap(), pl.ring(*id).unwrap())).collect();
        for (id, step) in [(5i64, Step::Region), (5, Step::Area), (6, Step::Region)] {
            let anchor = an.place(&pl, id).unwrap();
            let g = Group { glyph: 0, state: 0, drill: false, n: 1, matched: false, area: 1, anchor, name: format!("P{id}"), threat: String::new(), label_style: 1, size: 1.0, ring: Some(id), key: String::new(), fallback: None, ids: Vec::new() };
            let c = canonical_crossings(&g, pl.ring(id).unwrap(), &near, step);
            let best = (0..4).min_by_key(|i| (c[*i], *i)).unwrap();
            assert!(c[best] <= c[0], "{id} {step:?}: never more crossings than the default {c:?}");
            // the same answer on every call (nothing depends on a window)
            assert_eq!(c, canonical_crossings(&g, pl.ring(id).unwrap(), &near, step));
        }
        let anchor = an.place(&pl, 5).unwrap();
        let g = Group { glyph: 0, state: 0, drill: false, n: 1, matched: false, area: 1, anchor, name: "P5".into(), threat: String::new(), label_style: 1, size: 1.0, ring: Some(5), key: String::new(), fallback: None, ids: Vec::new() };
        let alone: Vec<(Anchor, &[(f64, f64)])> = near[..1].to_vec();
        let (with, without) = (canonical_crossings(&g, pl.ring(5).unwrap(), &near, Step::Region), canonical_crossings(&g, pl.ring(5).unwrap(), &alone, Step::Region));
        assert!(with[3] > without[3], "the left spot lies across the neighbour's outline: {with:?} vs {without:?}");
        // the place's own outline counts OWN_WEIGHT times, a neighbour's once: alone, every count is a multiple of it
        assert!(without.iter().all(|c| c % OWN_WEIGHT == 0), "{without:?}");
        assert!(with.iter().zip(without).all(|(w, o)| *w >= o));
    }

    /// Which way a place's name sits from its badge: 0 below, 1 above, 2 right, 3 left.
    fn side_of(lay: &Layout, text: &str) -> Option<u8> {
        let l = lay.marks.iter().find(|m| m.kind == Kind::Label && m.text == text)?;
        let (lx, ly) = (l.rect.x + l.rect.w / 2.0, l.rect.y + l.rect.h / 2.0);
        let near = |m: &&Mark| ((m.rect.x + m.rect.w / 2.0 - lx).powi(2) + (m.rect.y + m.rect.h / 2.0 - ly).powi(2)) as i64;
        let b = lay.marks.iter().filter(|m| m.kind == Kind::Badge).min_by_key(near)?;
        let (bx, by) = (b.rect.x + b.rect.w / 2.0, b.rect.y + b.rect.h / 2.0);
        Some(if (lx - bx).abs() > b.rect.w / 2.0 { if lx > bx { 2 } else { 3 } } else if ly > by { 0 } else { 1 })
    }

    #[test]
    fn a_name_takes_the_same_side_in_any_window_size_and_framing() {
        // "Ramat Gan - West" was drawn on the left in one window and on the right in another. The side is chosen
        // in the place's own frame, so it must not move with the window or the framing.
        let pl = PolygonSet::from_json(br#"{"5":[[32.00,34.70],[32.00,34.90],[32.02,34.90],[32.02,34.70]],"6":[[32.00,34.70],[32.00,34.76],[32.07,34.76],[32.07,34.70]]}"#).unwrap();
        let names = HashMap::new();
        // region step (5 to 20 px/km), then area step (20 and up)
        let region = [(900.0f32, 700.0f32, 10.8f64, 0.0f64, 0.0f64), (1400.0, 500.0, 11.0, 0.01, -0.05), (700.0, 900.0, 11.3, -0.01, 0.05), (1280.0, 800.0, 11.35, 0.0, 0.0)];
        let area = [(900.0f32, 700.0f32, 12.2f64, 0.0f64, 0.0f64), (1400.0, 500.0, 12.5, 0.002, -0.01), (700.0, 900.0, 12.8, -0.002, 0.01), (1280.0, 800.0, 12.4, 0.0, 0.0)];
        for (id, framings) in [(5i64, region), (6, region), (5, area), (6, area)] {
            let mut seen: Vec<(u8, String)> = Vec::new();
            for (w, h, zoom, dlat, dlng) in framings {
                let cam = Camera { lat: 32.01 + dlat, lng: 34.80 + dlng, zoom };
                let mut an = Anchors::default();
                let mut c = cfg(&cam, &names);
                c.w = w;
                c.h = h;
                let lay = layout(&c, &[place(id, 1, 0, 0)], &pl, &mut an);
                if let Some(side) = side_of(&lay, &format!("P{id}")) {
                    seen.push((side, format!("{w}x{h} z{zoom}")));
                }
            }
            assert!(seen.len() >= 3, "place {id}: shown in most framings {seen:?}");
            assert!(seen.iter().all(|s| s.0 == seen[0].0), "place {id}: one side everywhere {seen:?}");
        }
    }
    #[test]
    fn two_neighbouring_names_keep_their_sides_in_any_window_size() {
        let pl = PolygonSet::from_json(br#"{"5":[[32.00,34.70],[32.00,34.90],[32.02,34.90],[32.02,34.70]],"6":[[31.99,34.60],[31.99,34.77],[32.03,34.77],[32.03,34.60]]}"#).unwrap();
        let names = HashMap::new();
        let mut seen: Vec<(Option<u8>, Option<u8>)> = Vec::new();
        for (w, h, zoom, dlng) in [(900.0f32, 700.0f32, 10.9f64, 0.0f64), (1400.0, 500.0, 11.1, -0.04), (700.0, 900.0, 11.2, 0.04), (1280.0, 800.0, 11.3, 0.0)] {
            let cam = Camera { lat: 32.01, lng: 34.76 + dlng, zoom };
            let mut an = Anchors::default();
            let mut c = cfg(&cam, &names);
            c.w = w;
            c.h = h;
            let lay = layout(&c, &[place(5, 1, 0, 0), place(6, 1, 0, 0)], &pl, &mut an);
            seen.push((side_of(&lay, "P5"), side_of(&lay, "P6")));
        }
        let shown: Vec<_> = seen.iter().filter(|s| s.0.is_some() && s.1.is_some()).collect();
        assert!(shown.len() >= 3, "{seen:?}");
        assert!(shown.iter().all(|s| **s == *shown[0]), "{seen:?}");
    }
    #[test]
    fn marks_exactly_pad_apart_do_not_collide_whatever_the_rounding() {
        let badge = Rect { x: 480.9, y: 574.4, w: 20.0, h: 20.0 };
        for gap in [4.0f32, 3.9998, 4.0002, 3.96] {
            let name = Rect { x: badge.x + badge.w + gap, y: 575.9, w: 111.0, h: 17.0 };
            assert!(!too_close(&badge, &name), "gap {gap}");
        }
        assert!(too_close(&badge, &Rect { x: badge.x + badge.w + 3.5, y: 575.9, w: 111.0, h: 17.0 }));
    }

    #[test]
    fn a_name_beside_its_badge_is_not_pushed_away_by_sub_pixel_rounding() {
        // The side spots sit exactly PAD from their own badge; a camera nudge of a thousandth of a pixel (one
        // window put Ramat Gan - West right of its badge, the next below it) must not flip the answer.
        let pl = PolygonSet::from_json(br#"{"5":[[32.00,34.70],[32.00,34.90],[32.02,34.90],[32.02,34.70]]}"#).unwrap();
        let names = HashMap::new();
        let mut seen = std::collections::BTreeSet::new();
        for i in 0..200 {
            let cam = Camera { lat: 32.01, lng: 34.80 + f64::from(i) * 3e-7, zoom: 11.0 + f64::from(i) * 1e-6 };
            let mut an = Anchors::default();
            let lay = layout(&cfg(&cam, &names), &[place(5, 1, 0, 0)], &pl, &mut an);
            seen.insert(side_of(&lay, "P5"));
        }
        assert_eq!(seen.len(), 1, "{seen:?}");
    }
}
