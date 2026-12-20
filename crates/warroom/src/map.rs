//! The map worker. It paints the vector basemap (vmap.rs, bundled Natural Earth data) and the alert
//! polygons into a bitmap on its own thread, from the latest request only, and sends the frame to the UI.
//! Nothing here reads the disk or the network, and nothing on the alert path waits for it.

use std::sync::mpsc;

use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, StrokeDash, Transform};
use warroom_core::{AlertClass, PolygonSet};

use crate::mapdata::{mx, my};
use crate::vmap::{self, Mesh, View};

const TILE: f64 = 256.0;

/// The largest raster side the worker paints, in bitmap px.
pub const RASTER_LIMIT: u32 = 4096;


#[derive(Clone, Debug, PartialEq)]
pub struct MapCity {
    pub id: i64,
    /// 0 active · 1 early warning · 2 stay nearby · 3 event over (`CityState`).
    pub state: u8,
    /// Early to active cross-fade, 0..1 (1 = settled). Always 1 under reduced motion.
    pub upgrade: f32,
    /// The one-shot ring that leaves a city on upgrade, 0..1, or negative when none.
    pub ring: f32,
    /// The hover pulse (240 ms), 0..1, or negative when none.
    pub pulse: f32,
    /// A drill: painted in the drill colour at the drill fill (tokens `drill`, `map-fill-drill`).
    pub drill: bool,
}

#[derive(Clone, Debug)]
pub struct Camera {
    pub lat: f64,
    pub lng: f64,
    pub zoom: f64,
}

/// Where the camera sits before the first frame; the home view then settles onto Israel's box (22.12).
pub const HOME_LAT: f64 = 31.4;
pub const HOME_LNG: f64 = 35.0;
pub const HOME_ZOOM: f64 = 7.6;

impl Default for Camera {
    fn default() -> Self {
        Self {
            lat: HOME_LAT,
            lng: HOME_LNG,
            zoom: HOME_ZOOM,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MapRequest {
    pub width: u32,
    pub height: u32,
    pub camera: Camera,
    pub cities: Vec<MapCity>,
    pub nationwide: Option<AlertClass>,
    pub dark: bool,
    /// The place the sidebar has highlighted: a 3 px outline in the text colour, drawn last.
    pub highlight: i64,
    pub seq: u64,
    /// Bitmap pixels per logical pixel. Pan and the on-screen offset use this
    /// same value so the picture stays under the cursor.
    pub scale: f32,
}

pub struct MapFrame {
    #[allow(dead_code)] // set on every frame; the UI drops stale frames by request key instead
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub camera: Camera,
    pub scale: f32,
}

/// Frames the worker has painted (read by the flood bench and the coalescing test).
pub static RENDER_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn spawn(polygons: PolygonSet, requests: mpsc::Receiver<MapRequest>, frames: mpsc::Sender<MapFrame>) {
    let _ = std::thread::Builder::new().name("warroom-map".into()).spawn(move || {
        let mesh = Mesh::new(&polygons);
        let rings = Rings::new(&polygons);
        let mut base: Option<(BaseKey, Pixmap)> = None;
        while let Ok(mut req) = requests.recv() {
            // Latest request wins: a burst of camera moves paints once.
            while let Ok(newer) = requests.try_recv() {
                req = newer;
            }
            let started = std::time::Instant::now();
            let pixels = render(&req, &rings, &mesh, &mut base);
            let took = started.elapsed();
            RENDER_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::framestats::raster(took, req.width, req.height);
            let _ = frames.send(MapFrame {
                seq: req.seq,
                width: req.width.clamp(16, RASTER_LIMIT),
                height: req.height.clamp(16, RASTER_LIMIT),
                pixels,
                camera: req.camera.clone(),
                scale: req.scale,
            });
            // A heavy frame (a thousand places lit in a flood) leaves the worker idle for twice as long
            // as it painted, so the map takes a third of a core at most and never competes with the alert path.
            // Ordinary frames (under 20 ms) are not paced.
            if took > std::time::Duration::from_millis(20) {
                std::thread::sleep((took * 2).min(std::time::Duration::from_millis(150)));
            }
        }
    });
}

/// What the basemap raster depends on. While it is unchanged (the alert fade, a hover pulse) the
/// cached basemap is copied and only the alert layer is painted again.
#[derive(PartialEq)]
struct BaseKey {
    w: u32,
    h: u32,
    zoom: u64,
    lat: u64,
    lng: u64,
    dark: bool,
    scale: u32,
}

fn render(req: &MapRequest, polygons: &Rings, mesh: &Mesh, base: &mut Option<(BaseKey, Pixmap)>) -> Vec<u8> {
    let w = req.width.clamp(16, RASTER_LIMIT);
    let h = req.height.clamp(16, RASTER_LIMIT);
    let key = BaseKey {
        w,
        h,
        zoom: req.camera.zoom.to_bits(),
        lat: req.camera.lat.to_bits(),
        lng: req.camera.lng.to_bits(),
        dark: req.dark,
        scale: req.scale.to_bits(),
    };
    let mut pm = match base {
        Some((k, pm)) if *k == key => pm.clone(),
        _ => {
            let Some(mut pm) = Pixmap::new(w, h) else { return vec![0; (w * h * 4) as usize] };
            vmap::paint_base(&mut pm, &req.camera, req.dark, req.scale, mesh);
            *base = Some((key, pm.clone()));
            pm
        }
    };
    paint_alerts(&mut pm, req, polygons);
    pm.take()
}

fn color(c: [u8; 4], alpha: f32) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(Color::from_rgba8(c[0], c[1], c[2], (alpha.clamp(0.0, 1.0) * 255.0).round() as u8));
    p.anti_alias = true;
    p
}

fn outline(width: f32, dash: Option<[f32; 2]>) -> Stroke {
    Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        dash: dash.and_then(|d| StrokeDash::new(d.to_vec(), 0.0)),
        ..Stroke::default()
    }
}

/// More active places than this and the alert layer is drawn in its cheap form (see `paint_alerts`).
const CROWD: usize = 150;

/// Radius, in device px at scale 1, of the morphological closing that joins neighbouring places at country zoom.
const CLOSE_PX: f32 = 3.0;

/// Max (`grow`) or min filter of radius `r` over rows then columns of a `w` x `h` u8 image.
fn rank_filter(src: &[u8], w: usize, h: usize, r: usize, grow: bool) -> Vec<u8> {
    // `grow` is decided once, not per pixel, so each loop below is one tight max or min
    if grow {
        rank_pass(src, w, h, r, |a, b| a.max(b))
    } else {
        rank_pass(src, w, h, r, |a, b| a.min(b))
    }
}

fn rank_pass(src: &[u8], w: usize, h: usize, r: usize, pick: impl Fn(u8, u8) -> u8 + Copy) -> Vec<u8> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let mut tmp = vec![0u8; src.len()];
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        let out = &mut tmp[y * w..(y + 1) * w];
        for (x, o) in out.iter_mut().enumerate() {
            let (lo, hi) = (x.saturating_sub(r), (x + r).min(w - 1));
            // outside the image counts as empty for a max and as the edge pixel for a min
            *o = row[lo..=hi].iter().copied().fold(row[x], pick);
        }
    }
    // The column pass goes row by row: each output row starts as its own row and takes in the rows within `r` of
    // it, whole rows at a time (the same window of pixels as walking down each column, read in memory order).
    let mut out = tmp.clone();
    for y in 0..h {
        let (lo, hi) = (y.saturating_sub(r), (y + r).min(h - 1));
        let out_row = &mut out[y * w..(y + 1) * w];
        for yy in lo..=hi {
            if yy == y {
                continue;
            }
            for (o, &v) in out_row.iter_mut().zip(&tmp[yy * w..(yy + 1) * w]) {
                *o = pick(*o, v);
            }
        }
    }
    out
}

/// Fill and outline the union of each group's places. The shape is rasterised once into a coverage mask and closed
/// (grow then shrink by `CLOSE_PX`), which joins places a few pixels apart into one shape and leaves lone ones
/// alone; the fill is the mask times the fill alpha (so touching places never double-blend) and the outline is the
/// mask's own edge, one device pixel wide in the state colour. No polygon-boolean code: the union is the mask.
fn paint_unions(pm: &mut Pixmap, groups: &mut Vec<(([u8; 4], u32), PathBuilder)>, scale: f32) {
    let (w, h) = (pm.width() as usize, pm.height() as usize);
    let r = (CLOSE_PX * scale).round().max(1.0) as usize;
    for ((ink, alpha), pb) in groups.drain(..) {
        let Some(path) = pb.finish() else { continue };
        let b = path.bounds();
        let pad = (2 + 2 * r) as i64;
        let x0 = (b.left().floor() as i64 - pad).clamp(0, w as i64) as usize;
        let y0 = (b.top().floor() as i64 - pad).clamp(0, h as i64) as usize;
        let x1 = (b.right().ceil() as i64 + pad).clamp(0, w as i64) as usize;
        let y1 = (b.bottom().ceil() as i64 + pad).clamp(0, h as i64) as usize;
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let (bw, bh) = (x1 - x0, y1 - y0);
        let Some(mut mask) = Pixmap::new(bw as u32, bh as u32) else { continue };
        let mut paint = Paint::default();
        paint.set_color_rgba8(0, 0, 0, 255);
        paint.anti_alias = true;
        mask.fill_path(&path, &paint, FillRule::Winding, Transform::from_translate(-(x0 as f32), -(y0 as f32)), None);
        let cov: Vec<u8> = mask.data().chunks_exact(4).map(|p| p[3]).collect();
        let cov = rank_filter(&rank_filter(&cov, bw, bh, r, true), bw, bh, r, false);
        let at = |x: i64, y: i64| -> u8 { cov[(y.clamp(0, bh as i64 - 1) as usize) * bw + x.clamp(0, bw as i64 - 1) as usize] };
        let fill_a = f32::from_bits(alpha);
        let dst = pm.data_mut();
        for y in 0..bh {
            for x in 0..bw {
                let m = cov[y * bw + x];
                if m == 0 {
                    continue;
                }
                let (xi, yi) = (x as i64, y as i64);
                let lo = at(xi - 1, yi).min(at(xi + 1, yi)).min(at(xi, yi - 1)).min(at(xi, yi + 1));
                let fill = f32::from(m) / 255.0 * fill_a;
                let edge = f32::from(m.saturating_sub(lo)) / 255.0;
                let i = ((y0 + y) * w + x0 + x) * 4;
                for c in 0..3 {
                    let d = f32::from(dst[i + c]);
                    let after_fill = d + (f32::from(ink[c]) - d) * fill;
                    dst[i + c] = (after_fill + (f32::from(ink[c]) - after_fill) * edge).round() as u8;
                }
            }
        }
    }
}

/// Layer 10: alert fills and outlines, bottom-up (event over, stay nearby, early warning, active), so the
/// urgent one is never covered. The fill thins with zoom; outlines stay 1.5 px.
fn paint_alerts(pm: &mut Pixmap, req: &MapRequest, polygons: &Rings) {
    let v = View::new(&req.camera, pm.width(), pm.height());
    let s = req.scale.max(1.0);
    let ramp = vmap::fill_ramp(vmap::px_per_km(&req.camera, s));
    let id = Transform::identity();
    let mut order: Vec<&MapCity> = req.cities.iter().collect();
    order.sort_by_key(|c| std::cmp::Reverse(c.state));
    // A crowd (a flood lights hundreds of places): outlines drop to one device pixel, which tiny-skia
    // strokes as a hairline (about six times cheaper than a 1.5 px round stroke) and dashes are not cut.
    // At that density the outlines merge into the fill anyway; the colour still tells the states apart.
    let crowd = req.cities.len() > CROWD;
    let edge = if crowd { 1.0 } else { 1.5 * s };
    // Country zoom (z0): places that look alike are one shape. Their union is filled once and outlined once, so
    // ninety-one small places in the Upper Galilee read as one area, not as speckle (see `paint_union`).
    let z0 = vmap::px_per_km(&req.camera, s) < vmap::Z1_PXKM;
    type Key = ([u8; 4], u32);
    let mut groups: Vec<(Key, PathBuilder)> = Vec::new();
    let mut highlighted = None;
    for city in order {
        let Some(path) = ring_path(polygons, city.id, &v) else { continue };
        let (ink, alpha) = city_paint(city, req.dark);
        let mut a = alpha;
        if city.pulse >= 0.0 {
            a = (a + 0.22 * (1.0 - city.pulse)).min(0.8);
        }
        let solo = city.pulse >= 0.0 || city.ring >= 0.0 || city.id == req.highlight;
        if z0 {
            if !solo {
                let key: Key = (ink, (a * ramp).to_bits());
                match groups.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, pb)) => pb.push_path(&path),
                    None => {
                        let mut pb = PathBuilder::new();
                        pb.push_path(&path);
                        groups.push((key, pb));
                    }
                }
                continue;
            }
            paint_unions(pm, &mut groups, s);
        }
        pm.fill_path(&path, &color(ink, a * ramp), FillRule::Winding, id, None);
        let dash = if city.state == 1 && city.upgrade >= 1.0 && !crowd { Some([6.0 * s, 4.0 * s]) } else { None };
        pm.stroke_path(&path, &color(ink, 1.0), &outline(edge, dash), id, None);
        if city.ring >= 0.0 {
            let b = path.bounds();
            let t = city.ring.clamp(0.0, 1.0);
            let r = (8.0 + 40.0 * t) * s;
            if let Some(c) = PathBuilder::from_circle(b.left() + b.width() / 2.0, b.top() + b.height() / 2.0, r) {
                pm.stroke_path(&c, &color(ink, 0.78 * (1.0 - t)), &outline(1.5 * s, None), id, None);
            }
        }
        if city.id == req.highlight {
            highlighted = Some(path);
        }
    }
    paint_unions(pm, &mut groups, s);
    if let Some(path) = highlighted {
        let ink = if req.dark { [227, 231, 238, 255] } else { [24, 28, 36, 255] };
        pm.stroke_path(&path, &color(ink, 1.0), &outline(3.0 * s, None), id, None);
    }
    if let Some(class) = req.nationwide {
        let mut pb = PathBuilder::new();
        for ring in nationwide_outline() {
            for (i, &(lat, lng)) in ring.iter().enumerate() {
                let (x, y) = v.ll(lat, lng);
                if i == 0 {
                    pb.move_to(x, y);
                } else {
                    pb.line_to(x, y);
                }
            }
            pb.close();
        }
        if let Some(path) = pb.finish() {
            pm.stroke_path(&path, &color(class_color(class, req.dark), 1.0), &outline(1.5 * s, None), id, None);
        }
    }
}

/// The outline drawn for a nationwide alert: Israel and the West Bank as one shape (`data/nationwide.json`, built
/// from Natural Earth by `tool/map_build/build_nationwide.py`), parsed once.
pub fn nationwide_outline() -> &'static [Vec<(f64, f64)>] {
    static OUTLINE: std::sync::OnceLock<Vec<Vec<(f64, f64)>>> = std::sync::OnceLock::new();
    OUTLINE.get_or_init(|| {
        let rings: Vec<Vec<[f64; 2]>> = serde_json::from_str(include_str!("../data/nationwide.json")).expect("bundled nationwide outline");
        rings.into_iter().map(|r| r.into_iter().map(|[lat, lng]| (lat, lng)).collect()).collect()
    })
}

/// Every catalog place as unit-Mercator points with its box, projected once on the worker thread, so a
/// repaint with a thousand places active is an affine map per vertex, not a `ln`/`tan` per vertex.
pub struct Rings {
    places: std::collections::HashMap<i64, Ring>,
}

/// A place's unit-Mercator points and box.
type Ring = (Vec<[f64; 2]>, [f64; 2], [f64; 2]);

impl Rings {
    pub fn new(polys: &PolygonSet) -> Self {
        let places: std::collections::HashMap<i64, Ring> = 
            polys
                .iter()
                .map(|(id, ring)| {
                    let pts: Vec<[f64; 2]> = ring.iter().map(|(lat, lng)| [mx(*lng), my(*lat)]).collect();
                    let (mut min, mut max) = ([f64::MAX; 2], [f64::MIN; 2]);
                    for p in &pts {
                        for d in 0..2 {
                            min[d] = min[d].min(p[d]);
                            max[d] = max[d].max(p[d]);
                        }
                    }
                    (id, (pts, min, max))
                })
                .collect();
        Self { places }
    }
}

/// A place as a screen path, or none when it is off screen. A place smaller than a third of a pixel (a village at the
/// widest zoom) collapses to nothing in `path_of`; an alerted place never vanishes, it is a 3 px dot at its centre.
fn ring_path(rings: &Rings, id: i64, v: &View) -> Option<tiny_skia::Path> {
    let (pts, min, max) = rings.places.get(&id)?;
    if !v.sees(*min, *max, 4.0) {
        return None;
    }
    let dot = || {
        let ((x0, y0), (x1, y1)) = (v.at(*min), v.at(*max));
        PathBuilder::from_circle((x0 + x1) / 2.0, (y0 + y1) / 2.0, 1.5)
    };
    match vmap::path_of(pts, v, true, false) {
        // under 2 px each way (a sliver of two points fills nothing): the dot
        Some(p) if p.bounds().width() >= 2.0 || p.bounds().height() >= 2.0 => Some(p),
        _ => dot(),
    }
}

pub fn project(lat: f64, lng: f64, z: f64) -> (f64, f64) {
    let n = 2f64.powf(z) * TILE;
    let x = (lng + 180.0) / 360.0 * n;
    let lat = lat.clamp(-85.0, 85.0);
    let lat_rad = lat.to_radians();
    let y = (1.0 - (lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / std::f64::consts::PI) / 2.0 * n;
    (x, y)
}

pub fn unproject(x: f64, y: f64, z: f64) -> (f64, f64) {
    let n = 2f64.powf(z) * TILE;
    let lng = x / n * 360.0 - 180.0;
    let merc = std::f64::consts::PI * (1.0 - 2.0 * y / n);
    let lat = merc.sinh().atan().to_degrees();
    (lat, lng)
}

/// Alert colours (design tokens): active red #ff5c5c / #c8102e, early amber #f2a93b / #9a5800,
/// stay nearby #f0a0a0 / #a8434f, event over a quiet grey.
const ACTIVE: ([u8; 3], [u8; 3]) = ([255, 92, 92], [200, 16, 46]);
const EARLY: ([u8; 3], [u8; 3]) = ([242, 169, 59], [154, 88, 0]);
const STAY: ([u8; 3], [u8; 3]) = ([240, 160, 160], [168, 67, 79]);
const OVER: ([u8; 3], [u8; 3]) = ([63, 193, 160], [11, 122, 96]);
const DRILL: ([u8; 3], [u8; 3]) = ([215, 155, 196], [156, 61, 126]);

fn pick(pair: ([u8; 3], [u8; 3]), dark: bool) -> [u8; 3] {
    if dark { pair.0 } else { pair.1 }
}

fn mix(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 4] {
    let t = t.clamp(0.0, 1.0);
    let m = |i: usize| (a[i] as f32 + (b[i] as f32 - a[i] as f32) * t).round() as u8;
    [m(0), m(1), m(2), 255]
}

/// Outline colour and fill alpha for a place. Fill alpha: active 0.45 dark / 0.40 light, early 0.16,
/// stay nearby 0.10, event over 0.15. An upgrade fades both colour and alpha from early to active.
fn city_paint(c: &MapCity, dark: bool) -> ([u8; 4], f32) {
    let active_a = if dark { 0.45 } else { 0.40 };
    if c.drill && c.state != 3 {
        return (mix(pick(DRILL, dark), pick(DRILL, dark), 1.0), 0.18);
    }
    match c.state {
        0 => {
            let t = c.upgrade;
            (mix(pick(EARLY, dark), pick(ACTIVE, dark), t), 0.16 + (active_a - 0.16) * t.clamp(0.0, 1.0))
        }
        1 => (mix(pick(EARLY, dark), pick(EARLY, dark), 1.0), 0.16),
        2 => (mix(pick(STAY, dark), pick(STAY, dark), 1.0), 0.10),
        _ => (mix(pick(OVER, dark), pick(OVER, dark), 1.0), 0.15),
    }
}

fn class_color(class: AlertClass, dark: bool) -> [u8; 4] {
    match class {
        AlertClass::Active => mix(pick(ACTIVE, dark), pick(ACTIVE, dark), 1.0),
        AlertClass::Preemptive => mix(pick(EARLY, dark), pick(EARLY, dark), 1.0),
        AlertClass::AllClear => mix(pick(OVER, dark), pick(OVER, dark), 1.0),
    }
}

/// A one-pixel ring, for the upgrade pulse.
pub fn screen_to_ll(cam: &Camera, sx: f64, sy: f64, width: f64, height: f64) -> (f64, f64) {
    let (cx, cy) = project(cam.lat, cam.lng, cam.zoom);
    let wx = cx - width / 2.0 + sx;
    let wy = cy - height / 2.0 + sy;
    unproject(wx, wy, cam.zoom)
}

pub fn pan(cam: &mut Camera, dx: f64, dy: f64, width: f64, height: f64) {
    let (cx, cy) = project(cam.lat, cam.lng, cam.zoom);
    let (lat, lng) = unproject(cx - dx, cy - dy, cam.zoom);
    cam.lat = lat;
    cam.lng = lng;
    clamp_view(cam, width, height);
}

/// The bundled basemap covers 29.5-41.5 E, 26-37 N (tool/map_build/build_map.py). The view never leaves it:
/// the camera centre is held so the viewport edges stay inside, or centred on it when the viewport is larger.
pub const MIN_ZOOM: f64 = 6.0;

pub fn clamp_view(cam: &mut Camera, width: f64, height: f64) {
    let world = TILE * 2f64.powf(cam.zoom);
    let (hw, hh) = (width * 0.3 / world, height * 0.3 / world);
    let (x0, x1) = (mx(29.5), mx(41.5));
    let (y0, y1) = (my(37.0), my(26.0));
    // A 60 % margin: the edge of the data may sit a little inside the viewport at the far end of a pan, never half of it.
    let fit = |c: f64, lo: f64, hi: f64, half: f64| if lo + half >= hi - half { (lo + hi) / 2.0 } else { c.clamp(lo + half, hi - half) };
    let cx = fit(mx(cam.lng), x0, x1, hw);
    let cy = fit(my(cam.lat), y0, y1, hh);
    cam.lng = cx * 360.0 - 180.0;
    cam.lat = unproject_lat(cy);
}

/// The furthest the hand may zoom out: the bundled map's bounds fill the viewport (no empty edge beyond the data), but
/// never closer than the home view, so the whole country still fits in a very wide or tall window. `width`/`height` in
/// bitmap px, `scale` bitmap px per logical px.
pub fn min_zoom(width: f64, height: f64, scale: f64) -> f64 {
    let fill_w = (width / (TILE * (mx(41.5) - mx(29.5)))).log2();
    let fill_h = (height / (TILE * (my(26.0) - my(37.0)))).log2();
    let home = frame_points(&COUNTRY, width, height, 48.0 * scale.max(1.0), None, MIN_ZOOM, 13.0).zoom;
    fill_w.max(fill_h).min(home).max(MIN_ZOOM)
}

/// The closest zoom: 40 logical px per km (twice the area step), at `lat`. The camera's zoom
/// counts bitmap px, `scale` of them per logical px.
pub fn max_zoom(scale: f64, lat: f64) -> f64 {
    (MAX_PX_PER_KM * scale.max(1.0) * 40_075.017 * lat.to_radians().cos() / TILE).log2()
}

/// Logical px per km at the closest zoom.
pub const MAX_PX_PER_KM: f64 = 40.0;

/// Set the zoom and keep the geographic point under (sx, sy) where it was.
/// sx, sy, width, and height are in the same pixel space as the bitmap; `scale` is bitmap px per logical px.
pub fn zoom_to_at(cam: &mut Camera, sx: f64, sy: f64, width: f64, height: f64, zoom: f64, scale: f64) {
    let (lat, lng) = screen_to_ll(cam, sx, sy, width, height);
    let low = min_zoom(width, height, scale);
    let next = zoom.clamp(low, max_zoom(scale, lat).max(low));
    if (next - cam.zoom).abs() < 1e-9 {
        return;
    }
    cam.zoom = next;
    let (px, py) = project(lat, lng, cam.zoom);
    let (nlat, nlng) = unproject(px - sx + width / 2.0, py - sy + height / 2.0, cam.zoom);
    cam.lat = nlat;
    cam.lng = nlng;
    clamp_view(cam, width, height);
}

/// Alert-coverage box: Golan and the West Bank included, matching the original
/// nationwide outline's bounding box.
const COUNTRY: [(f64, f64); 4] = [
    (33.30, 34.26758),
    (33.30, 35.82),
    (29.48671, 34.26758),
    (29.48671, 35.82),
];

pub fn country_corners() -> &'static [(f64, f64)] {
    &COUNTRY
}

/// Zoom and center so every `(lat, lng)` sits inside the viewport with padding.
/// An empty list is the country home view.
pub fn frame_points(
    points: &[(f64, f64)],
    width: f64,
    height: f64,
    padding: f64,
    free: Option<Region>,
    min_zoom: f64,
    max_zoom: f64,
) -> Camera {
    if points.is_empty() {
        return Camera::default();
    }
    let mut south = f64::MAX;
    let mut north = f64::MIN;
    let mut west = f64::MAX;
    let mut east = f64::MIN;
    for (lat, lng) in points {
        south = south.min(*lat);
        north = north.max(*lat);
        west = west.min(*lng);
        east = east.max(*lng);
    }
    // `free` is the part of the map the alert card does not cover; the box is framed in it.
    let (rx0, ry0, rx1, ry1) = free.unwrap_or((0.0, 0.0, width, height));
    let avail_w = (rx1 - rx0 - padding * 2.0).max(32.0);
    let avail_h = (ry1 - ry0 - padding * 2.0).max(32.0);
    let dx = (east - west).abs() / 360.0 * TILE;
    let dy = (merc_y(south) - merc_y(north)).abs() * TILE;
    let zoom = if dx < 1e-9 && dy < 1e-9 {
        max_zoom
    } else {
        let zx = if dx < 1e-9 { max_zoom } else { (avail_w / dx).log2() };
        let zy = if dy < 1e-9 { max_zoom } else { (avail_h / dy).log2() };
        zx.min(zy).clamp(min_zoom, max_zoom)
    };
    // The box must land on the centre of the free area, not of the viewport: move the camera
    // centre the opposite way by the offset between the two centres.
    let world = TILE * 2f64.powf(zoom);
    let off_x = (rx0 + rx1) / 2.0 - width / 2.0;
    let off_y = (ry0 + ry1) / 2.0 - height / 2.0;
    let lat = unproject_lat((merc_y(north) + merc_y(south)) / 2.0 - off_y / world);
    let lng = (west + east) / 2.0 - off_x / world * 360.0;
    let mut cam = Camera { lat, lng, zoom };
    clamp_view(&mut cam, width, height);
    cam
}

/// A rectangle in map pixels: left, top, right, bottom.
pub type Region = (f64, f64, f64, f64);

/// True when an automatic fit made `fitted_ms` ago used a card bottom edge (`fitted_bottom`) that is not the one the
/// card has now (`bottom`): the card is laid out after the tick that fills it. Only for a moment after the fit, so a
/// later change (the operator opening Details) never moves the map.
pub fn card_refit_due(now_ms: i64, fitted_ms: i64, fitted_bottom: f32, bottom: f32) -> bool {
    fitted_ms > 0 && now_ms.saturating_sub(fitted_ms) < 1_500 && (bottom - fitted_bottom).abs() > 1.0
}

/// The part of the map left once the alert card (already grown by its 16 px margin) is taken out: the full
/// width below the card's real bottom edge. The fit is centred in it, which moves
/// the alerted polygons and their labels clear of the card. The card never takes more than 60 % of the height.
pub fn free_region(width: f64, height: f64, card: Option<Region>) -> Region {
    let Some((_, _, _, bottom)) = card else {
        return (0.0, 0.0, width, height);
    };
    (0.0, bottom.clamp(0.0, height * 0.6), width, height)
}

fn merc_y(lat: f64) -> f64 {
    let lat = lat.clamp(-85.0, 85.0).to_radians();
    (1.0 - (lat.tan() + 1.0 / lat.cos()).ln() / std::f64::consts::PI) / 2.0
}

pub(crate) fn unproject_lat(y: f64) -> f64 {
    let merc = std::f64::consts::PI * (1.0 - 2.0 * y);
    merc.sinh().atan().to_degrees()
}

/// `cubic-bezier(0.2, 0, 0, 1)`: fast out of the blocks, long gentle landing.
pub fn ease_out(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let (x1, y1, x2, y2) = (0.2, 0.0, 0.0, 1.0);
    let bez = |a: f64, b: f64, u: f64| 3.0 * a * u * (1.0 - u).powi(2) + 3.0 * b * u * u * (1.0 - u) + u.powi(3);
    let (mut lo, mut hi) = (0.0f64, 1.0f64);
    for _ in 0..40 {
        let mid = (lo + hi) / 2.0;
        if bez(x1, x2, mid) < t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    bez(y1, y2, (lo + hi) / 2.0)
}

/// How long a framing move takes.
pub const FLY_MS: i64 = 280;

/// When the camera is framed on the alerts. This is state of the model, not of the pane: it runs on every tick whether or
/// not the map is on screen (another tab, a minimized or hidden window), so the camera is already on the current alerts
/// when the map comes back.
///
/// A change in what is alerted (a new place, a place gone, nationwide on or off, all clear) always frames, also within
/// the hold of a hand-made pan or zoom (`user_moved`: within the last 30 s), the operator must
/// see every live alert. Anything else (the card opening or closing, the map showing again, a resize) keeps a hand-made
/// view. A resize (fullscreen, maximize, a dragged window edge) frames again once the size has been still for
/// `RESIZE_SETTLE_MS`.
#[derive(Debug, Default)]
pub struct Framer {
    seen: Option<(bool, bool, u64)>,
    /// A framing owed while the operator's hand is on the map; true when it is owed to a change in what is alerted.
    pending: Option<bool>,
    was_visible: bool,
    settle: u8,
    size: (u32, u32),
    size_ms: i64,
    framed_size: (u32, u32),
}

/// Ticks after the map shows again before it is framed once more: the map box has its new size by then.
const SETTLE_TICKS: u8 = 3;

/// How long the map box must keep one size before it is framed for it (Flutter: 180 ms debounce).
pub const RESIZE_SETTLE_MS: i64 = 180;

/// What one framing tick sees.
#[derive(Clone, Copy, Debug)]
pub struct FrameInput {
    /// What the framing depends on: nationwide, a card open, the set of alerted places.
    pub key: (bool, bool, u64),
    /// The map box in logical px.
    pub size: (f32, f32),
    pub now_ms: i64,
    pub user_moved: bool,
    pub dragging: bool,
    pub visible: bool,
    pub has_alerts: bool,
}

impl Framer {
    /// Returns true when the camera should be framed now (the caller moves it at once while the map is hidden, with an
    /// ease when it shows).
    pub fn tick(&mut self, i: FrameInput) -> bool {
        let mut frame = false;
        if self.seen != Some(i.key) {
            let alerts_changed = self.seen.map(|(n, _, ids)| (n, ids)) != Some((i.key.0, i.key.2));
            self.seen = Some(i.key);
            if i.dragging {
                // the hand is on the map: frame when it lets go
                self.pending = Some(alerts_changed || self.pending == Some(true));
            } else if alerts_changed || !i.user_moved {
                frame = true;
            } else {
                self.pending = None;
            }
        } else if let Some(alerts) = self.pending.filter(|_| !i.dragging) {
            self.pending = None;
            frame = alerts || !i.user_moved;
        }
        if i.visible && !self.was_visible {
            self.settle = SETTLE_TICKS;
        }
        self.was_visible = i.visible;
        if i.visible && self.settle > 0 {
            self.settle -= 1;
            if self.settle == 0 && !i.user_moved && !i.dragging && i.has_alerts {
                frame = true;
            }
        }
        let size = (i.size.0.round().max(0.0) as u32, i.size.1.round().max(0.0) as u32);
        if size != self.size {
            self.size = size;
            self.size_ms = i.now_ms;
        }
        if i.visible && self.size != self.framed_size && i.now_ms - self.size_ms >= RESIZE_SETTLE_MS && !i.dragging {
            // A hand-made view keeps its place; the size is then taken as seen, so the end of the hold does not
            // bring back a resize from long ago.
            frame |= !i.user_moved;
            self.framed_size = self.size;
        }
        if frame {
            self.framed_size = self.size;
        }
        frame
    }

    /// The map has just come back into view (for the caller to repaint it at once).
    pub fn just_shown(&self) -> bool {
        self.settle == SETTLE_TICKS
    }
}

/// A 280 ms ease-out from the camera where the gesture started to a framed view.
#[derive(Clone, Debug)]
pub struct Fly {
    from_lat: f64,
    from_lng: f64,
    from_zoom: f64,
    pub to_lat: f64,
    pub to_lng: f64,
    pub to_zoom: f64,
    start_ms: i64,
}

impl Fly {
    pub fn start(from: &Camera, to: Camera, now_ms: i64) -> Self {
        Self {
            from_lat: from.lat,
            from_lng: from.lng,
            from_zoom: from.zoom,
            to_lat: to.lat,
            to_lng: to.lng,
            to_zoom: to.zoom,
            start_ms: now_ms,
        }
    }

    pub fn sample(&self, now_ms: i64) -> Camera {
        let t = (now_ms.saturating_sub(self.start_ms) as f64 / FLY_MS as f64).clamp(0.0, 1.0);
        let e = ease_out(t);
        Camera {
            lat: self.from_lat + (self.to_lat - self.from_lat) * e,
            lng: self.from_lng + (self.to_lng - self.from_lng) * e,
            zoom: self.from_zoom + (self.to_zoom - self.from_zoom) * e,
        }
    }

    pub fn done(&self, now_ms: i64) -> bool {
        now_ms.saturating_sub(self.start_ms) >= FLY_MS
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_frame_is_painted_at_the_exact_camera_zoom_so_the_window_never_rescales_it() {
        let cam = Camera { lat: 31.4, lng: 35.0, zoom: 7.6 };
        let (tx, rx) = std::sync::mpsc::channel();
        let (ftx, frx) = std::sync::mpsc::channel();
        spawn(PolygonSet::default(), rx, ftx);
        tx.send(MapRequest { width: 300, height: 200, camera: cam.clone(), cities: vec![], nationwide: None, dark: true, highlight: -1, seq: 1, scale: 1.0 }).unwrap();
        let f = frx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        assert_eq!((f.width, f.height, f.pixels.len()), (300, 200, 300 * 200 * 4));
        assert!((f.camera.zoom - 7.6).abs() < 1e-12, "the frame carries the zoom it was painted at");
        assert!(f.pixels.chunks_exact(4).all(|p| p[3] == 255), "a map frame is opaque");
    }

    #[test]
    fn the_view_never_leaves_the_bundled_basemap() {
        for zoom in [7.0, 8.0, 10.0, 13.0] {
            for (lat, lng) in [(20.0, 20.0), (45.0, 60.0), (26.0, 29.0), (37.0, 42.0), (31.5, 35.5)] {
                let mut cam = Camera { lat, lng, zoom };
                clamp_view(&mut cam, 1000.0, 700.0);
                let world = TILE * 2f64.powf(zoom);
                let (hw, hh) = (300.0 / world, 210.0 / world);
                let (cx, cy) = (mx(cam.lng), my(cam.lat));
                let (x0, x1, y0, y1) = (mx(29.5), mx(41.5), my(37.0), my(26.0));
                // Inside, or centred when the viewport is bigger than the data.
                let ok_x = (cx - hw >= x0 - 1e-9 && cx + hw <= x1 + 1e-9) || (cx - (x0 + x1) / 2.0).abs() < 1e-9;
                let ok_y = (cy - hh >= y0 - 1e-9 && cy + hh <= y1 + 1e-9) || (cy - (y0 + y1) / 2.0).abs() < 1e-9;
                assert!(ok_x && ok_y, "zoom {zoom} from ({lat},{lng}) landed at ({},{})", cam.lat, cam.lng);
            }
        }
    }

    #[test]
    fn zoom_keeps_the_point_under_the_cursor() {
        let mut cam = Camera { lat: 32.0, lng: 35.0, zoom: 7.0 };
        let (lat, lng) = screen_to_ll(&cam, 220.0, 140.0, 800.0, 600.0);
        let z = cam.zoom + 1.0;
        zoom_to_at(&mut cam, 220.0, 140.0, 800.0, 600.0, z, 1.0);
        let (lat2, lng2) = screen_to_ll(&cam, 220.0, 140.0, 800.0, 600.0);
        assert!((lat - lat2).abs() < 1e-6, "{lat} vs {lat2}");
        assert!((lng - lng2).abs() < 1e-6, "{lng} vs {lng2}");
    }

    #[test]
    fn a_country_box_frames_wider_than_one_city() {
        let country = frame_points(country_corners(), 1000.0, 700.0, 64.0, None, 7.0, 13.0);
        let city = frame_points(&[(32.08, 34.78), (32.07, 34.79)], 1000.0, 700.0, 80.0, None, 7.0, 13.5);
        assert!(country.zoom < city.zoom, "{} vs {}", country.zoom, city.zoom);
        assert!(country.zoom >= 7.0 && country.zoom <= 13.0);
    }

    #[test]
    fn far_apart_cities_all_fit_inside_the_padding_and_below_the_card() {
        // Eilat, Haifa, Kiryat Shmona: 3.7 degrees of latitude apart.
        let pts = [(29.55, 34.95), (32.8, 35.0), (33.21, 35.57)];
        let (w, h, pad, inset) = (1000.0, 640.0, 48.0, 250.0);
        let free = free_region(w, h, Some((280.0, 0.0, 720.0, inset)));
        assert_eq!(free, (0.0, inset, w, h), "a centred card leaves strips under 40 %: fit below it");
        let cam = frame_points(&pts, w, h, pad, Some(free), MIN_ZOOM, 13.0);
        let (cx, cy) = project(cam.lat, cam.lng, cam.zoom);
        for (lat, lng) in pts {
            let (x, y) = project(lat, lng, cam.zoom);
            let (sx, sy) = (x - cx + w / 2.0, y - cy + h / 2.0);
            assert!(sx >= pad - 1.0 && sx <= w - pad + 1.0, "x {sx}");
            assert!(sy >= pad + inset - 1.0 && sy <= h - pad + 1.0, "y {sy} for {lat} zoom {}", cam.zoom);
        }
    }

    #[test]
    fn a_fit_made_before_the_card_was_laid_out_is_redone_once_with_the_real_bottom_edge() {
        // the first fit read the previous card's bottom (300); the card turned out 398 tall
        assert!(card_refit_due(10_000, 9_900, 316.0, 414.0));
        assert!(!card_refit_due(10_000, 9_900, 414.0, 414.5), "the same edge does not refit");
        assert!(!card_refit_due(12_000, 9_900, 316.0, 414.0), "later (Details opened by hand) never moves the map");
        assert!(!card_refit_due(10_000, 0, 0.0, 414.0), "no fit yet, nothing to redo");
    }

    #[test]
    fn the_whole_gaza_envelope_clears_the_card_rect_plus_16_px_when_fed_the_cards_real_bottom() {
        let polys = PolygonSet::from_json(&std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/data/polygons.json")).unwrap()).unwrap();
        let rings: Vec<&[(f64, f64)]> = polys.iter().filter(|(_, r)| { let (la, ln) = r[0]; (31.2..31.75).contains(&la) && (34.2..34.75).contains(&ln) }).map(|(_, r)| r).collect();
        assert!(rings.len() > 5, "{} places", rings.len());
        let pts: Vec<(f64, f64)> = rings.iter().flat_map(|r| r.iter().copied()).collect();
        let (w, h, card_bottom) = (920.0, 756.0, 398.0);
        let free = free_region(w, h, Some((0.0, 0.0, w, card_bottom + 16.0)));
        let cam = frame_points(&pts, w, h, 48.0, Some(free), MIN_ZOOM, 13.0);
        let (cx, cy) = project(cam.lat, cam.lng, cam.zoom);
        let top = pts.iter().map(|(la, ln)| { let (_, y) = project(*la, *ln, cam.zoom); y - cy + h / 2.0 }).fold(f64::MAX, f64::min);
        assert!(top >= card_bottom + 16.0 + 47.0, "the northernmost place starts at y {top}, the card ends at {}", card_bottom + 16.0);
        let _ = cx;
    }

    #[test]
    fn the_card_is_a_top_inset_whatever_its_width_and_the_fit_is_centred_below_it() {
        // A narrow card docked left used to open a side column; now every card is a top inset of its real height.
        assert_eq!(free_region(1000.0, 640.0, Some((0.0, 0.0, 316.0, 300.0))), (0.0, 300.0, 1000.0, 640.0));
        assert_eq!(free_region(1000.0, 640.0, Some((280.0, 0.0, 720.0, 250.0))), (0.0, 250.0, 1000.0, 640.0));
        // It never takes more than 60 % of the height; no card is the whole map.
        assert_eq!(free_region(1000.0, 640.0, Some((0.0, 0.0, 1000.0, 600.0))), (0.0, 384.0, 1000.0, 640.0));
        assert_eq!(free_region(1000.0, 640.0, None), (0.0, 0.0, 1000.0, 640.0));
    }

    #[test]
    fn a_gaza_envelope_cluster_lands_below_the_card_with_its_padding() {
        // The 29 Nov shot: a 430 px tall card covered the area north of Ashkelon. Fit Sderot..Ashkelon..Netivot.
        let pts = [(31.52, 34.60), (31.67, 34.57), (31.42, 34.59), (31.55, 34.50)];
        let (w, h, card_bottom) = (920.0, 756.0, 340.0);
        let free = free_region(w, h, Some((200.0, 0.0, 720.0, card_bottom)));
        let cam = frame_points(&pts, w, h, 48.0, Some(free), MIN_ZOOM, 13.0);
        let (cx, cy) = project(cam.lat, cam.lng, cam.zoom);
        for (lat, lng) in pts {
            let (x, y) = project(lat, lng, cam.zoom);
            let (sx, sy) = (x - cx + w / 2.0, y - cy + h / 2.0);
            assert!(sy >= card_bottom + 47.0, "{lat},{lng} at y {sy} is inside the card's shadow");
            assert!(sy <= h - 47.0 && sx >= 47.0 && sx <= w - 47.0, "{lat},{lng} at ({sx},{sy}) outside the padding");
        }
    }

    #[test]
    fn the_idle_country_frame_is_tight_on_israel_with_eilat_at_the_bottom_padding() {
        let (w, h) = (920.0, 756.0);
        let cam = frame_points(country_corners(), w, h, 48.0, None, MIN_ZOOM, 13.0);
        let (cx, cy) = project(cam.lat, cam.lng, cam.zoom);
        let (_, ey) = project(29.48671, 35.0, cam.zoom);
        assert!((ey - cy + h / 2.0 - (h - 48.0)).abs() < 1.5, "Eilat sits on the bottom padding");
        let (_, ny) = project(33.30, 35.0, cam.zoom);
        assert!((ny - cy + h / 2.0 - 48.0).abs() < 1.5, "Metula sits on the top padding");
        let (wx, _) = project(29.5, 34.26758, cam.zoom);
        assert!(wx - cx + w / 2.0 > 100.0, "the width is not spent on neighbours: Israel is {} px wide of {w}", (project(29.5, 35.82, cam.zoom).0 - wx));
    }

    #[test]
    fn fly_eases_and_lands_on_the_target() {
        let from = Camera { lat: 31.6, lng: 34.9, zoom: 7.4 };
        let to = Camera { lat: 32.1, lng: 34.8, zoom: 12.0 };
        let fly = Fly::start(&from, to.clone(), 0);
        let mid = fly.sample(140);
        assert!(mid.lat > from.lat && mid.lat < to.lat);
        // cubic-bezier(0.2, 0, 0, 1) is front-loaded: past 80 % of the way at half time
        assert!((mid.lat - from.lat) / (to.lat - from.lat) > 0.8);
        assert!(!fly.done(140));
        let end = fly.sample(FLY_MS);
        assert!((end.lat - to.lat).abs() < 1e-9);
        assert!((end.zoom - to.zoom).abs() < 1e-9);
        assert!(fly.done(FLY_MS));
        assert_eq!(FLY_MS, 280, "framing takes 280 ms");
    }

    #[test]
    fn the_ease_is_monotone_from_zero_to_one() {
        assert!(ease_out(0.0).abs() < 1e-9 && (ease_out(1.0) - 1.0).abs() < 1e-9);
        let mut last = 0.0;
        for i in 1..=100 {
            let e = ease_out(i as f64 / 100.0);
            assert!(e >= last - 1e-12, "monotone at {i}");
            last = e;
        }
    }

    #[test]
    fn the_closest_zoom_is_forty_px_per_km_at_any_scale() {
        for scale in [1.0, 1.25, 1.5] {
            let cam = Camera { lat: 31.4, lng: 35.0, zoom: max_zoom(scale, 31.4) };
            assert!((vmap::px_per_km(&cam, scale as f32) - 40.0).abs() < 0.01, "scale {scale}");
        }
        let mut cam = Camera { lat: 32.0, lng: 34.8, zoom: 9.0 };
        zoom_to_at(&mut cam, 400.0, 300.0, 800.0, 600.0, 99.0, 1.0);
        assert!(cam.zoom <= max_zoom(1.0, 32.0) + 1e-9 && cam.zoom > 12.0);
        zoom_to_at(&mut cam, 400.0, 300.0, 800.0, 600.0, -5.0, 1.0);
        assert!((cam.zoom - min_zoom(800.0, 600.0, 1.0)).abs() < 1e-9);
    }

    #[test]
    fn a_continuous_zoom_keeps_the_point_under_the_cursor_fixed() {
        let mut cam = Camera { lat: 31.8, lng: 35.0, zoom: 8.0 };
        let (w, h, sx, sy) = (900.0, 700.0, 620.0, 210.0);
        let (lat, lng) = screen_to_ll(&cam, sx, sy, w, h);
        for z in [8.13, 8.4, 9.07, 10.5, 9.2] {
            zoom_to_at(&mut cam, sx, sy, w, h, z, 1.0);
            let (la, ln) = screen_to_ll(&cam, sx, sy, w, h);
            assert!((la - lat).abs() < 1e-7 && (ln - lng).abs() < 1e-7, "z {z}: ({la},{ln}) vs ({lat},{lng})");
        }
    }

    #[test]
    fn a_crowd_of_places_is_still_painted_in_the_alert_colour() {
        let polys = PolygonSet::from_json(&std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/data/polygons.json")).unwrap()).unwrap();
        let mesh = Mesh::new(&polys);
        let rings = Rings::new(&polys);
        let all: Vec<MapCity> = polys.iter().map(|(id, _)| MapCity { id, state: 0, upgrade: 1.0, ring: -1.0, pulse: -1.0, drill: false }).collect();
        assert!(all.len() > CROWD, "the catalog is a crowd");
        let req = MapRequest { width: 640, height: 400, camera: Camera { lat: 31.4, lng: 35.0, zoom: 7.2 }, cities: all, nationwide: None, dark: true, highlight: -1, seq: 1, scale: 1.0 };
        let px = render(&req, &rings, &mesh, &mut None);
        let reds = px.chunks_exact(4).filter(|p| p[0] > 150 && p[0] > p[1] + 60).count();
        assert!(reds > 2000, "{reds} alert-coloured pixels");
    }

    /// Country zoom joins places a few pixels apart into one shape (closing = grow, then shrink) and leaves lone ones.
    #[test]
    fn the_country_zoom_closing_joins_near_places_and_keeps_far_ones_apart() {
        let (w, h) = (60, 9);
        let mut img = vec![0u8; w * h];
        for (x0, x1) in [(4, 8), (12, 16), (50, 54)] {
            for y in 3..6 {
                for x in x0..x1 {
                    img[y * w + x] = 255;
                }
            }
        }
        let closed = rank_filter(&rank_filter(&img, w, h, 3, true), w, h, 3, false);
        assert!((8..12).all(|x| closed[4 * w + x] == 255), "a 4 px gap between two places is closed");
        assert!((20..46).all(|x| closed[4 * w + x] == 0), "a 34 px gap is not");
        assert!((4..8).all(|x| closed[4 * w + x] == 255) && (50..54).all(|x| closed[4 * w + x] == 255), "the places themselves stay");
    }

    /// Regression case, east of Kfar Saba: Tzur Itzhak, Tzur Natan, Tayibe, Salit, Kokhav Ya'ir - Tzur Yigal, Eyal, Azriel.
    pub const SHARON: [i64; 7] = [880, 881, 886, 882, 870, 864, 895];

    pub fn catalog() -> PolygonSet {
        PolygonSet::from_json(&std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/data/polygons.json")).unwrap()).unwrap()
    }

    #[test]
    fn every_alerted_place_draws_its_fill_at_every_zoom_of_the_range() {
        // Hypothesis (b) of the drift report: a place's polygon is missing at some zoom. Sample the continuous range, with the
        // place off-centre as well, and compare against the same frame with nothing alerted.
        let polys = catalog();
        let mesh = Mesh::new(&polys);
        let rings = Rings::new(&polys);
        let mut anchors = crate::marks::Anchors::default();
        let mut ids: Vec<i64> = SHARON.to_vec();
        ids.extend(polys.iter().map(|(id, _)| id).step_by(97));
        let (w, h) = (640u32, 420u32);
        let mut checked = 0;
        for id in ids {
            let Some(a) = anchors.place(&polys, id) else { continue };
            let (lat, lng) = (unproject_lat(a.at[1]), a.at[0] * 360.0 - 180.0);
            let top = max_zoom(1.0, lat);
            let mut z = 6.0;
            while z <= top {
                for (ox, oy) in [(0.0, 0.0), (230.0, -120.0)] {
                    // put the place's pole at (w/2 + ox, h/2 + oy): shift the camera the other way
                    let (cx, cy) = project(lat, lng, z);
                    let (clat, clng) = unproject(cx - ox, cy - oy, z);
                    let cam = Camera { lat: clat, lng: clng, zoom: z };
                    let city = MapCity { id, state: 0, upgrade: 1.0, ring: -1.0, pulse: -1.0, drill: false };
                    let mk = |cities: Vec<MapCity>| MapRequest { width: w, height: h, camera: cam.clone(), cities, nationwide: None, dark: true, highlight: -1, seq: 1, scale: 1.0 };
                    let with = render(&mk(vec![city]), &rings, &mesh, &mut None);
                    let without = render(&mk(vec![]), &rings, &mesh, &mut None);
                    let (px, py) = ((w as f64 / 2.0 + ox).round() as i64, (h as f64 / 2.0 + oy).round() as i64);
                    let mut best = 0i32;
                    for dy in -1..=1 {
                        for dx in -1..=1 {
                            let i = (((py + dy) as usize) * w as usize + (px + dx) as usize) * 4;
                            best = best.max((i32::from(with[i]) - i32::from(without[i])).abs());
                        }
                    }
                    assert!(best >= 8, "place {id} is not drawn at zoom {z:.2} (offset {ox},{oy}): max red change {best}");
                    checked += 1;
                }
                z += 0.37;
            }
        }
        assert!(checked > 300, "{checked}");
    }

    /// `cargo test --release -p warroom raster_times -- --ignored --nocapture`: worker raster time per
    /// zoom step (basemap + alert layer, then alert layer only) and with every catalog place active.
    #[test]
    #[ignore]
    fn raster_times() {
        let polys = PolygonSet::from_json(&std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/data/polygons.json")).unwrap()).unwrap();
        let mesh = Mesh::new(&polys);
        let rings = Rings::new(&polys);
        let ids: Vec<i64> = polys.iter().map(|(id, _)| id).collect();
        let few: Vec<MapCity> = ids.iter().take(12).map(|&id| MapCity { id, state: 0, upgrade: 1.0, ring: -1.0, pulse: -1.0, drill: false }).collect();
        let all: Vec<MapCity> = ids.iter().map(|&id| MapCity { id, state: 0, upgrade: 1.0, ring: -1.0, pulse: -1.0, drill: false }).collect();
        let med = |mut v: Vec<f64>| { v.sort_by(|a, b| a.partial_cmp(b).unwrap()); v[v.len() / 2] };
        for (name, zoom, lat, lng) in [("country", 7.2, 31.4, 35.0), ("region", 9.0, 31.9, 34.9), ("area", 11.5, 32.05, 34.8)] {
            for (set, cities) in [("12 places", &few), ("all places", &all)] {
                let mut full = vec![];
                let mut cached = vec![];
                for _ in 0..15 {
                    let req = MapRequest { width: 1280, height: 800, camera: Camera { lat, lng, zoom }, cities: cities.clone(), nationwide: None, dark: true, highlight: -1, seq: 1, scale: 1.0 };
                    let mut base = None;
                    let t = std::time::Instant::now();
                    render(&req, &rings, &mesh, &mut base);
                    full.push(t.elapsed().as_secs_f64() * 1e3);
                    let t = std::time::Instant::now();
                    render(&req, &rings, &mesh, &mut base);
                    cached.push(t.elapsed().as_secs_f64() * 1e3);
                }
                println!("RASTER {name:8} {set:10} full {:.1} ms  basemap cached {:.1} ms", med(full), med(cached));
            }
        }
    }

    /// The faster closing filter gives the very bytes the plain one gave: random images of every awkward size
    /// (one pixel wide or tall, smaller than the radius), both directions, several radii.
    #[test]
    fn the_rank_filter_gives_the_same_bytes_as_the_plain_one() {
        fn plain(src: &[u8], w: usize, h: usize, r: usize, grow: bool) -> Vec<u8> {
            let pick = |a: u8, b: u8| if grow { a.max(b) } else { a.min(b) };
            let mut tmp = vec![0u8; src.len()];
            for y in 0..h {
                let row = &src[y * w..(y + 1) * w];
                for x in 0..w {
                    let (lo, hi) = (x.saturating_sub(r), (x + r).min(w - 1));
                    tmp[y * w + x] = row[lo..=hi].iter().copied().fold(row[x], pick);
                }
            }
            let mut out = vec![0u8; src.len()];
            for x in 0..w {
                for y in 0..h {
                    let (lo, hi) = (y.saturating_sub(r), (y + r).min(h - 1));
                    let mut v = tmp[y * w + x];
                    for yy in lo..=hi {
                        v = pick(v, tmp[yy * w + x]);
                    }
                    out[y * w + x] = v;
                }
            }
            out
        }
        let mut seed: u32 = 0x9E37_79B9;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        };
        let mut cases = 0;
        for (w, h) in [(1, 1), (1, 9), (9, 1), (2, 3), (3, 2), (5, 5), (17, 4), (4, 17), (64, 48), (131, 77)] {
            for r in [0, 1, 3, 4, 7] {
                // sparse (mostly empty, like a coverage mask) and dense images
                for sparse in [true, false] {
                    let img: Vec<u8> = (0..w * h).map(|_| { let v = next(); if sparse && v < 200 { 0 } else { v } }).collect();
                    for grow in [true, false] {
                        assert_eq!(rank_filter(&img, w, h, r, grow), plain(&img, w, h, r, grow), "{w}x{h} r={r} grow={grow}");
                        cases += 1;
                    }
                }
            }
        }
        assert_eq!(cases, 200);
        assert!(rank_filter(&[], 0, 0, 3, true).is_empty());
    }

    /// `WARROOM_MAP_PNG=<dir> cargo test --release -p warroom map_preview_png -- --ignored`: writes the map at country
    /// and region zoom, dark and light, with a few places in each state and the nationwide outline, for a look at the
    /// palette without running the app.
    #[test]
    #[ignore]
    fn map_preview_png() {
        let Ok(dir) = std::env::var("WARROOM_MAP_PNG") else { return };
        let polys = PolygonSet::from_json(&std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/data/polygons.json")).unwrap()).unwrap();
        let (mesh, rings) = (Mesh::new(&polys), Rings::new(&polys));
        let ids: Vec<i64> = polys.iter().map(|(id, _)| id).collect();
        let cities: Vec<MapCity> = ids.iter().step_by(97).take(40).enumerate().map(|(i, &id)| MapCity { id, state: (i % 4) as u8, upgrade: 1.0, ring: -1.0, pulse: -1.0, drill: false }).collect();
        for (name, zoom, lat, lng, nat) in [("country", 7.4, 31.45, 35.0, None), ("region", 9.2, 32.0, 34.95, None), ("nationwide", 7.4, 31.45, 35.0, Some(AlertClass::Active))] {
            for dark in [true, false] {
                let req = MapRequest { width: 1100, height: 900, camera: Camera { lat, lng, zoom }, cities: cities.clone(), nationwide: nat, dark, highlight: -1, seq: 1, scale: 1.0 };
                let bytes = render(&req, &rings, &mesh, &mut None);
                let pm = Pixmap::from_vec(bytes, tiny_skia::IntSize::from_wh(1100, 900).unwrap()).unwrap();
                pm.save_png(format!("{dir}/map-{name}-{}.png", if dark { "dark" } else { "light" })).unwrap();
            }
        }
    }

    /// The nationwide outline is Israel and the West Bank as one closed shape, not a box: it holds Tel Aviv, Ariel,
    /// Katzrin and Eilat, and leaves out Gaza City, Amman and Beirut.
    #[test]
    fn the_nationwide_outline_is_israel_and_the_west_bank_without_gaza() {
        fn inside(ring: &[(f64, f64)], lat: f64, lng: f64) -> bool {
            let mut odd = false;
            for i in 0..ring.len() {
                let (a, b) = (ring[i], ring[(i + 1) % ring.len()]);
                if (a.0 > lat) != (b.0 > lat) && lng < a.1 + (lat - a.0) / (b.0 - a.0) * (b.1 - a.1) {
                    odd = !odd;
                }
            }
            odd
        }
        let rings = nationwide_outline();
        assert!(!rings.is_empty() && rings.iter().all(|r| r.len() > 50 && r.first() == r.last()));
        let any = |lat, lng| rings.iter().any(|r| inside(r, lat, lng));
        for (name, lat, lng) in [("Tel Aviv", 32.08, 34.78), ("Ariel", 32.105, 35.17), ("Katzrin", 32.99, 35.69), ("Eilat", 29.56, 34.95), ("Jerusalem", 31.77, 35.21)] {
            assert!(any(lat, lng), "{name} is inside");
        }
        for (name, lat, lng) in [("Gaza City", 31.50, 34.46), ("Amman", 31.95, 35.93), ("Beirut", 33.89, 35.50), ("the sea", 32.0, 34.5)] {
            assert!(!any(lat, lng), "{name} is outside");
        }
    }

    /// The hand cannot zoom out past the map's data: at the furthest zoom the bounds fill the view. In a window so wide
    /// that filling it would cut the country, the limit stops at the home view instead.
    #[test]
    fn zooming_out_stops_where_the_map_bounds_fill_the_view_but_never_closer_than_home() {
        let (w, h) = (1280.0, 800.0);
        let low = min_zoom(w, h, 1.0);
        assert!(low > MIN_ZOOM, "a normal window has a real limit: {low}");
        let world = TILE * 2f64.powf(low);
        assert!(w / world <= mx(41.5) - mx(29.5) + 1e-9 && h / world <= my(26.0) - my(37.0) + 1e-9, "the view fits inside the data");
        let mut cam = Camera { lat: 31.5, lng: 35.0, zoom: 9.0 };
        zoom_to_at(&mut cam, w / 2.0, h / 2.0, w, h, 2.0, 1.0);
        assert!((cam.zoom - low).abs() < 1e-9, "the wheel stops at the limit: {}", cam.zoom);
        let home = frame_points(&COUNTRY, w, h, 48.0, None, MIN_ZOOM, 13.0).zoom;
        assert!(low <= home);
        // an ultrawide strip: filling the width would hide the south, so the limit is the home view
        let (w, h) = (5120.0, 700.0);
        let home = frame_points(&COUNTRY, w, h, 48.0, None, MIN_ZOOM, 13.0).zoom;
        assert!((min_zoom(w, h, 1.0) - home).abs() < 1e-9);
    }
}
