//! The vector basemap: layers 0-9 rasterised with tiny-skia on the map worker thread,
//! never on the UI thread, from the bundled Natural Earth data and the catalog polygons.
//! Colours are the `map-*` tokens (tokens.slint); a test keeps the two in step.

use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, StrokeDash, Transform,
};
use warroom_core::PolygonSet;

use crate::map::Camera;
use crate::mapdata::{self, mx, my};

/// One entry per theme. Hex values are
pub struct Pal {
    pub sea: [u8; 3],
    pub out: [u8; 3],
    pub home: [u8; 3],
    pub road: [u8; 3],
    pub mesh: [u8; 3],
    pub area: [u8; 3],
    pub intl: [u8; 3],
    pub coast: [u8; 3],
    pub river: [u8; 3],
}

// Dark: a navy sea so the coast reads at a glance,
// Israel a clear step above the sea and the neighbours, and lines that hold up on it (borders 4.5:1, areas 2.3:1).
pub const DARK: Pal = Pal {
    sea: [0x0a, 0x15, 0x20],
    out: [0x1b, 0x20, 0x27],
    home: [0x27, 0x2d, 0x35],
    road: [0x45, 0x4e, 0x59],
    mesh: [0x35, 0x3c, 0x45],
    area: [0x5a, 0x64, 0x70],
    intl: [0x8b, 0x94, 0x9f],
    coast: [0x5d, 0x6b, 0x7a],
    river: [0x4f, 0x7e, 0xa3],
};

pub const LIGHT: Pal = Pal {
    sea: [0xd7, 0xdd, 0xe2],
    out: [0xeb, 0xe9, 0xe4],
    home: [0xf7, 0xf6, 0xf3],
    road: [0xd9, 0xd6, 0xcf],
    mesh: [0xe3, 0xe1, 0xdb],
    area: [0xc4, 0xc1, 0xb9],
    intl: [0x8a, 0x87, 0x7f],
    coast: [0xa3, 0xaa, 0xb1],
    river: [0x8f, 0x98, 0xa0],
};

pub fn pal(dark: bool) -> &'static Pal {
    if dark { &DARK } else { &LIGHT }
}

/// Stroke widths in logical px (`map-*-w` tokens).
pub const COAST_W: f32 = 0.75;
pub const INTL_W: f32 = 1.0;
pub const MESH_W: f32 = 0.5;
pub const AREA_W: f32 = 1.0;
pub const ROAD_W: f32 = 1.5;
/// Design /: the Jordan River 1 px, lake coast 0.5 px, the thin highway network 0.75 px at 60 %.
pub const RIVER_W: f32 = 1.0;
pub const LAKE_W: f32 = 0.5;
pub const ROAD_Z1_W: f32 = 0.75;
pub const ROAD_Z1_OP: f32 = 0.6;
/// Zoom ladder, screen px per km (`map-z1-pxkm`, `map-z2-pxkm`).
pub const Z1_PXKM: f64 = 5.0;
pub const Z2_PXKM: f64 = 20.0;
/// The fill ramp bottoms out at this multiple (`map-fill-ramp-min`), between 2.5 and 40 px/km.
pub const FILL_RAMP_MIN: f32 = 0.65;

/// The zoom steps of the ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    Country,
    Region,
    Area,
}

/// Logical screen px per km at the camera. The camera's zoom counts bitmap px, `scale` of them per logical px.
pub fn px_per_km(cam: &Camera, scale: f32) -> f64 {
    let world = 256.0 * 2f64.powf(cam.zoom);
    world / (40_075.017 * cam.lat.to_radians().cos()) / f64::from(scale.max(1.0))
}

pub fn step(pxkm: f64) -> Step {
    if pxkm < Z1_PXKM {
        Step::Country
    } else if pxkm < Z2_PXKM {
        Step::Region
    } else {
        Step::Area
    }
}

/// How far past `threshold` a layer is (0 below, 1 above), over a +-10 % band of px/km, eased: the steps are level-of-detail
/// thresholds, not cuts, so a layer fades in as the zoom glides across one.
pub fn band(pxkm: f64, threshold: f64) -> f32 {
    let t = ((pxkm / threshold - 0.9) / 0.2).clamp(0.0, 1.0) as f32;
    t * t * (3.0 - 2.0 * t)
}

/// Alert fill multiplier: 1.00 at 2.5 px/km and below, `FILL_RAMP_MIN` at 40 and above, linear in log(px/km).
pub fn fill_ramp(pxkm: f64) -> f32 {
    let t = ((pxkm.max(1e-6).ln() - 2.5f64.ln()) / (40f64.ln() - 2.5f64.ln())).clamp(0.0, 1.0) as f32;
    1.0 - (1.0 - FILL_RAMP_MIN) * t
}

/// A viewport: bitmap size and the unit-Mercator point at its centre.
#[derive(Clone, Copy)]
pub struct View {
    pub w: f32,
    pub h: f32,
    cx: f64,
    cy: f64,
    pub world: f64,
}

impl View {
    pub fn new(cam: &Camera, w: u32, h: u32) -> Self {
        Self {
            w: w as f32,
            h: h as f32,
            cx: mx(cam.lng),
            cy: my(cam.lat),
            world: 256.0 * 2f64.powf(cam.zoom),
        }
    }

    pub fn at(&self, p: [f64; 2]) -> (f32, f32) {
        (
            ((p[0] - self.cx) * self.world + f64::from(self.w) / 2.0) as f32,
            ((p[1] - self.cy) * self.world + f64::from(self.h) / 2.0) as f32,
        )
    }

    /// The unit-Mercator point under a bitmap px (the inverse of `at`).
    pub fn un(&self, p: (f32, f32)) -> [f64; 2] {
        [(f64::from(p.0) - f64::from(self.w) / 2.0) / self.world + self.cx, (f64::from(p.1) - f64::from(self.h) / 2.0) / self.world + self.cy]
    }

    pub fn ll(&self, lat: f64, lng: f64) -> (f32, f32) {
        self.at([mx(lng), my(lat)])
    }

    /// Does a unit-Mercator box touch the viewport (with a margin in px)?
    pub fn sees(&self, min: [f64; 2], max: [f64; 2], margin: f32) -> bool {
        let (x0, y0) = self.at(min);
        let (x1, y1) = self.at(max);
        x1 >= -margin && y1 >= -margin && x0 <= self.w + margin && y0 <= self.h + margin
    }
}

/// A ring or line as a screen path. Vertices closer than a third of a pixel to the last kept one are
/// dropped (the mesh has 41,000 of them); `skip_edge` lifts the pen where the data was clipped, so the
/// clip box is never drawn as a coastline.
pub fn path_of(pts: &[[f64; 2]], v: &View, close: bool, skip_edge: bool) -> Option<Path> {
    let mut pb = PathBuilder::new();
    let mut last: Option<(f32, f32)> = None;
    let mut last_raw: Option<[f64; 2]> = None;
    let mut open = false;
    let mut n = 0;
    for p in pts {
        let (x, y) = v.at(*p);
        if let Some((lx, ly)) = last {
            if (x - lx).abs() < 0.33 && (y - ly).abs() < 0.33 {
                continue;
            }
        }
        let on_edge = skip_edge && last_raw.is_some_and(|q| clipped_edge(q, *p));
        if open && !on_edge {
            pb.line_to(x, y);
        } else {
            pb.move_to(x, y);
            open = true;
        }
        last = Some((x, y));
        last_raw = Some(*p);
        n += 1;
    }
    if n < 2 {
        return None;
    }
    if close {
        pb.close();
    }
    pb.finish()
}

/// Both ends on the same side of the clip box that build_map.py used.
fn clipped_edge(a: [f64; 2], b: [f64; 2]) -> bool {
    let e = 2.5e-6;
    let (x0, x1, y0, y1) = (mx(29.5), mx(41.5), my(37.0), my(26.0));
    let near = |u: f64, t: f64| (u - t).abs() < e;
    (near(a[0], x0) && near(b[0], x0))
        || (near(a[0], x1) && near(b[0], x1))
        || (near(a[1], y0) && near(b[1], y0))
        || (near(a[1], y1) && near(b[1], y1))
}

fn paint(c: [u8; 3], a: f32) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(Color::from_rgba8(c[0], c[1], c[2], (a.clamp(0.0, 1.0) * 255.0).round() as u8));
    p.anti_alias = true;
    p
}

fn hair(width: f32, dash: Option<&[f32]>) -> Stroke {
    Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        dash: dash.and_then(|d| StrokeDash::new(d.to_vec(), 0.0)),
        ..Stroke::default()
    }
}

/// The catalog mesh in unit-Mercator, built once from the polygons the app already holds.
pub struct Mesh(Vec<mapdata::Path>);

impl Mesh {
    pub fn new(polys: &PolygonSet) -> Self {
        let mut v: Vec<(i64, mapdata::Path)> = polys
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
                (id, mapdata::Path { pts, min, max })
            })
            .collect();
        v.sort_by_key(|(id, _)| *id);
        Mesh(v.into_iter().map(|(_, p)| p).collect())
    }
}

/// Layers 0-9. `s` is bitmap px per logical px, so hairlines stay hairlines on a high-DPI screen.
pub fn paint_base(pm: &mut Pixmap, cam: &Camera, dark: bool, s: f32, mesh: &Mesh) {
    let (w, h) = (pm.width(), pm.height());
    let v = View::new(cam, w, h);
    let pk = px_per_km(cam, s);
    let c = pal(dark);
    let data = mapdata::base();
    let id = Transform::identity();
    let m = 8.0 * s;

    pm.fill(Color::from_rgba8(c.sea[0], c.sea[1], c.sea[2], 255));

    // 1-2. Neighbour land recedes into the sea at country zoom (22.12) and returns from region zoom (fading over the band).
    let region = band(pk, Z1_PXKM);
    if region > 0.0 {
        for p in data.out.iter().filter(|p| v.sees(p.min, p.max, m)) {
            if let Some(path) = path_of(&p.pts, &v, true, false) {
                pm.fill_path(&path, &paint(c.out, region), FillRule::EvenOdd, id, None);
            }
        }
    }
    for p in data.home.iter().filter(|p| v.sees(p.min, p.max, m)) {
        if let Some(path) = path_of(&p.pts, &v, true, false) {
            pm.fill_path(&path, &paint(c.home, 1.0), FillRule::EvenOdd, id, None);
        }
    }
    // 3. Lakes are sea, with a coast line.
    for p in data.lakes.iter().filter(|p| v.sees(p.min, p.max, m)) {
        if let Some(path) = path_of(&p.pts, &v, true, false) {
            pm.fill_path(&path, &paint(c.sea, 1.0), FillRule::EvenOdd, id, None);
            pm.stroke_path(&path, &paint(c.coast, 1.0), &hair(LAKE_W * s, None), id, None);
        }
    }
    // 3b. The thin highway network, region zoom only: in with the step, out by area zoom (NE roads misalign there). The 3
    // corridors below keep their 1.5 px look.
    let net = ROAD_Z1_OP * region * (1.0 - band(pk, Z2_PXKM / 1.1));
    if net > 0.001 {
        let (stroke, ink) = (hair(ROAD_Z1_W * s, None), paint(c.road, net));
        for p in data.roads_z1.iter().filter(|p| v.sees(p.min, p.max, m)) {
            if let Some(path) = path_of(&p.pts, &v, false, false) {
                pm.stroke_path(&path, &ink, &stroke, id, None);
            }
        }
    }
    // 3c. The Jordan River, from region zoom.
    if region > 0.0 {
        let (stroke, ink) = (hair(RIVER_W * s, None), paint(c.river, region));
        for p in data.rivers.iter().filter(|p| v.sees(p.min, p.max, m)) {
            if let Some(path) = path_of(&p.pts, &v, false, false) {
                pm.stroke_path(&path, &ink, &stroke, id, None);
            }
        }
    }
    // 4. Highways.
    for p in data.roads.iter().filter(|p| v.sees(p.min, p.max, m)) {
        if let Some(path) = path_of(&p.pts, &v, false, false) {
            pm.stroke_path(&path, &paint(c.road, 1.0), &hair(ROAD_W * s, None), id, None);
        }
    }
    // 5. Place mesh, from region zoom.
    if region > 0.0 {
        let stroke = hair(MESH_W * s, None);
        let ink = paint(c.mesh, region);
        for p in mesh.0.iter().filter(|p| v.sees(p.min, p.max, m)) {
            if let Some(path) = path_of(&p.pts, &v, true, false) {
                pm.stroke_path(&path, &ink, &stroke, id, None);
            }
        }
    }
    // 6. Area outlines: faint and thin at country zoom, full weight from region zoom.
    {
        let (wd, a) = (0.75 + (AREA_W - 0.75) * region, 0.8 + 0.2 * region);
        let stroke = hair(wd * s, None);
        let ink = paint(c.area, a);
        for p in data.areas.iter().filter(|p| v.sees(p.min, p.max, m)) {
            if let Some(path) = path_of(&p.pts, &v, true, false) {
                pm.stroke_path(&path, &ink, &stroke, id, None);
            }
        }
    }
    // 7-8. International borders solid, disputed and ceasefire lines dashed 4 3.
    for p in data.intl.iter().filter(|p| v.sees(p.min, p.max, m)) {
        if let Some(path) = path_of(&p.pts, &v, false, false) {
            pm.stroke_path(&path, &paint(c.intl, 1.0), &hair(INTL_W * s, None), id, None);
        }
    }
    let dash = [4.0 * s, 3.0 * s];
    for p in data.disputed.iter().filter(|p| v.sees(p.min, p.max, m)) {
        if let Some(path) = path_of(&p.pts, &v, false, false) {
            pm.stroke_path(&path, &paint(c.intl, 1.0), &hair(INTL_W * s, Some(&dash)), id, None);
        }
    }
    // 9. Coastline, painted over the borders where they meet it.
    for p in data.land.iter().filter(|p| v.sees(p.min, p.max, m)) {
        if let Some(path) = path_of(&p.pts, &v, false, true) {
            pm.stroke_path(&path, &paint(c.coast, 1.0), &hair(COAST_W * s, None), id, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> [u8; 3] {
        let s = s.trim().trim_start_matches('#');
        [0, 2, 4].map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
    }

    /// `out property <color> map-sea: dark ? #0e1114: #d7dde2;` -> (dark, light)
    fn token(name: &str) -> ([u8; 3], [u8; 3]) {
        let src = include_str!("../ui/tokens.slint");
        let line = src
            .lines()
            .find(|l| l.contains(&format!("property <color> {name}:")))
            .unwrap_or_else(|| panic!("tokens.slint has no {name}"));
        let hexes: Vec<&str> = line.split('#').skip(1).map(|t| &t[..6]).collect();
        assert_eq!(hexes.len(), 2, "{name}: {line}");
        (hex(hexes[0]), hex(hexes[1]))
    }

    #[test]
    fn the_rust_palette_is_the_token_palette() {
        for (name, dark, light) in [
            ("map-sea", DARK.sea, LIGHT.sea),
            ("map-out", DARK.out, LIGHT.out),
            ("map-home", DARK.home, LIGHT.home),
            ("map-road", DARK.road, LIGHT.road),
            ("map-mesh", DARK.mesh, LIGHT.mesh),
            ("map-area", DARK.area, LIGHT.area),
            ("map-intl", DARK.intl, LIGHT.intl),
            ("map-coast", DARK.coast, LIGHT.coast),
            ("map-river", DARK.river, LIGHT.river),
        ] {
            assert_eq!(token(name), (dark, light), "{name}");
        }
    }

    #[test]
    fn a_layer_fades_over_a_ten_percent_band_around_its_threshold() {
        assert_eq!(band(4.4, 5.0), 0.0);
        assert!(band(5.0, 5.0) > 0.45 && band(5.0, 5.0) < 0.55);
        assert_eq!(band(5.6, 5.0), 1.0);
        let mut last = 0.0;
        for i in 0..=200 {
            let b = band(4.0 + f64::from(i) * 0.01, 5.0);
            assert!(b >= last);
            last = b;
        }
    }

    #[test]
    fn the_zoom_ladder_and_fill_ramp_follow_the_spec() {
        assert_eq!(step(4.99), Step::Country);
        assert_eq!(step(5.0), Step::Region);
        assert_eq!(step(19.99), Step::Region);
        assert_eq!(step(20.0), Step::Area);
        assert!((fill_ramp(1.0) - 1.0).abs() < 1e-6);
        assert!((fill_ramp(2.5) - 1.0).abs() < 1e-6);
        assert!((fill_ramp(40.0) - FILL_RAMP_MIN).abs() < 1e-6);
        assert!((fill_ramp(400.0) - FILL_RAMP_MIN).abs() < 1e-6);
        let mid = fill_ramp(10.0);
        assert!(mid < 1.0 && mid > FILL_RAMP_MIN, "{mid}");
        // The idle country frame sits in the country step, a city frame in the area step.
        let home = Camera { lat: 31.4, lng: 35.0, zoom: 7.6 };
        assert_eq!(step(px_per_km(&home, 1.0)), Step::Country);
        let city = Camera { lat: 32.08, lng: 34.78, zoom: 12.0 };
        assert_eq!(step(px_per_km(&city, 1.0)), Step::Area);
    }

    #[test]
    fn a_frame_is_land_tone_over_israel_and_sea_off_the_coast_in_both_themes() {
        let mesh = Mesh::new(&PolygonSet::default());
        let cam = Camera { lat: 31.4, lng: 35.0, zoom: 7.6 };
        for dark in [true, false] {
            let mut pm = Pixmap::new(800, 700).unwrap();
            paint_base(&mut pm, &cam, dark, 1.0, &mesh);
            let v = View::new(&cam, 800, 700);
            let px = |lat: f64, lng: f64| {
                let (x, y) = v.ll(lat, lng);
                let p = pm.pixel(x as u32, y as u32).unwrap();
                [p.red(), p.green(), p.blue()]
            };
            let c = pal(dark);
            assert!([(30.4, 35.0), (30.7, 34.8), (30.2, 35.1)].iter().any(|(la, ln)| px(*la, *ln) == c.home), "the Negev is home land (dark {dark})");
            assert_eq!(px(32.2, 34.2), c.sea, "off Netanya is sea (dark {dark})");
            assert_eq!(px(31.0, 37.0), c.sea, "Jordan recedes into the sea at country zoom (dark {dark})");
        }
    }

    /// `WARROOM_MAP_DUMP=/dir cargo test -p warroom dump_sample_frames -- --ignored` writes PNGs to look at.
    #[test]
    #[ignore]
    fn dump_sample_frames() {
        let Ok(dir) = std::env::var("WARROOM_MAP_DUMP") else { return };
        let polys = PolygonSet::from_json(&std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/data/polygons.json")).unwrap()).unwrap();
        let mesh = Mesh::new(&polys);
        let t = std::time::Instant::now();
        for (name, cam) in [
            ("country", Camera { lat: 31.4, lng: 35.0, zoom: 7.6 }),
            ("region", Camera { lat: 32.0, lng: 34.9, zoom: 9.8 }),
            ("area", Camera { lat: 32.08, lng: 34.8, zoom: 12.2 }),
            ("jordan", Camera { lat: 33.0, lng: 35.62, zoom: 10.8 }),
            ("deadsea", Camera { lat: 31.55, lng: 35.45, zoom: 10.0 }),
        ] {
            for dark in [true, false] {
                let mut pm = Pixmap::new(1000, 700).unwrap();
                paint_base(&mut pm, &cam, dark, 1.0, &mesh);
                pm.save_png(format!("{dir}/{name}-{}.png", if dark { "dark" } else { "light" })).unwrap();
            }
        }
        eprintln!("6 frames in {:?}", t.elapsed());
    }
}
