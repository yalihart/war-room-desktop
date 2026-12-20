//! The camera's hand-driven motion: wheel and pinch zoom that glides to rest, anchored at the
//! cursor, and a pan that carries on after release and stops in about 400 ms. Pure state stepped by the map timer with a
//! `dt`, so it is tested without a window. Framing moves (a fit, a new alert) are `map::Fly`; nothing here moves the
//! camera unless the user's hand started it.

use crate::map::{self, Camera};

/// Octaves of zoom per px of wheel delta: a 120 px notch of a wheel is about half an octave, and a trackpad's small
/// deltas add up smoothly.
const OCTAVES_PER_PX: f64 = 0.0045;
/// The most one wheel event may ask for, so a free-spinning wheel cannot throw the zoom across the range.
const MAX_STEP: f64 = 0.6;
/// The zoom closes `1 - e^(-dt/TAU)` of the gap each tick: about 210 ms to 95 %.
const ZOOM_TAU: f64 = 0.07;
/// Inertial pan: the velocity decays with this time constant, so 2000 px/s stops in about 400 ms.
const PAN_TAU: f64 = 0.085;
/// Below this speed (bitmap px per second) the pan is at rest.
const REST_SPEED: f64 = 14.0;
/// A release this long after the last drag sample carries no momentum (the pointer had stopped).
const HOLD_MS: i64 = 80;

#[derive(Default, Debug)]
pub struct Motion {
    /// The zoom the wheel is heading for, and the bitmap px point it is anchored at.
    zoom_to: Option<(f64, f64, f64)>,
    /// Pan velocity in bitmap px per second (the picture's direction of travel).
    vel: (f64, f64),
    last_drag_ms: i64,
}

impl Motion {
    /// A wheel notch or trackpad scroll of `delta` px (positive zooms in) at the bitmap point (sx, sy).
    pub fn wheel(&mut self, cam: &Camera, sx: f64, sy: f64, delta: f64, scale: f64) {
        self.zoom_by(cam, sx, sy, (delta * OCTAVES_PER_PX).clamp(-MAX_STEP, MAX_STEP), scale);
    }

    /// Head `step` octaves further (from where the last request was heading) about (sx, sy).
    pub fn zoom_by(&mut self, cam: &Camera, sx: f64, sy: f64, step: f64, scale: f64) {
        let from = self.zoom_to.map(|t| t.0).unwrap_or(cam.zoom);
        let top = map::max_zoom(scale, cam.lat).max(map::MIN_ZOOM);
        self.zoom_to = Some(((from + step).clamp(map::MIN_ZOOM, top), sx, sy));
        self.vel = (0.0, 0.0);
    }

    /// The pointer moved the picture by (dx, dy) bitmap px at `now_ms`; the camera has already been panned.
    pub fn drag(&mut self, dx: f64, dy: f64, now_ms: i64) {
        self.zoom_to = None;
        let dt = (now_ms - self.last_drag_ms) as f64 / 1000.0;
        if self.last_drag_ms > 0 && dt > 0.0005 && dt < 0.1 {
            let inst = (dx / dt, dy / dt);
            self.vel = (self.vel.0 * 0.5 + inst.0 * 0.5, self.vel.1 * 0.5 + inst.1 * 0.5);
        } else {
            self.vel = (0.0, 0.0);
        }
        self.last_drag_ms = now_ms;
    }

    /// The pointer was released: carry on with the speed the hand had, unless it had stopped before letting go.
    pub fn release(&mut self, now_ms: i64) {
        if now_ms - self.last_drag_ms > HOLD_MS {
            self.vel = (0.0, 0.0);
        }
        self.last_drag_ms = 0;
    }

    /// The user grabbed the map, or a framing move took over: drop every pending motion.
    pub fn stop(&mut self) {
        self.zoom_to = None;
        self.vel = (0.0, 0.0);
        self.last_drag_ms = 0;
    }

    pub fn is_moving(&self) -> bool {
        self.zoom_to.is_some() || self.vel != (0.0, 0.0)
    }

    pub fn zoom_target(&self) -> Option<f64> {
        self.zoom_to.map(|t| t.0)
    }

    /// Advance by `dt` seconds. `holding` is true while the pointer is down (no inertia then). Returns whether the
    /// camera moved. `w`, `h` are the viewport in bitmap px, `scale` bitmap px per logical px.
    pub fn step(&mut self, cam: &mut Camera, w: f64, h: f64, scale: f64, dt: f64, holding: bool) -> bool {
        let mut moved = false;
        if let Some((target, sx, sy)) = self.zoom_to {
            let gap = target - cam.zoom;
            let next = if gap.abs() < 0.002 { target } else { cam.zoom + gap * (1.0 - (-dt / ZOOM_TAU).exp()) };
            map::zoom_to_at(cam, sx, sy, w, h, next, scale);
            moved = true;
            if (next - target).abs() < 1e-9 || (cam.zoom - next).abs() > 1e-6 {
                // arrived, or the range stopped it
                self.zoom_to = None;
            }
        }
        if !holding && self.vel != (0.0, 0.0) {
            let speed = self.vel.0.hypot(self.vel.1);
            if speed < REST_SPEED {
                self.vel = (0.0, 0.0);
            } else {
                let before = (cam.lat, cam.lng);
                map::pan(cam, self.vel.0 * dt, self.vel.1 * dt, w, h);
                if (cam.lat, cam.lng) == before {
                    self.vel = (0.0, 0.0); // the edge of the data
                } else {
                    let k = (-dt / PAN_TAU).exp();
                    self.vel = (self.vel.0 * k, self.vel.1 * k);
                    moved = true;
                }
            }
        }
        moved
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cam() -> Camera {
        Camera { lat: 31.8, lng: 35.0, zoom: 8.0 }
    }

    const DT: f64 = 1.0 / 60.0;

    #[test]
    fn a_wheel_notch_glides_to_its_target_without_a_jump_and_never_overshoots() {
        let (w, h) = (900.0, 700.0);
        let mut c = cam();
        let mut m = Motion::default();
        m.wheel(&c, 300.0, 200.0, 120.0, 1.0);
        let target = m.zoom_target().unwrap();
        assert!((target - 8.54).abs() < 1e-9, "a 120 px notch is about half an octave");
        let mut last = c.zoom;
        let mut frames = 0;
        while m.is_moving() {
            m.step(&mut c, w, h, 1.0, DT, false);
            assert!(c.zoom >= last - 1e-12 && c.zoom <= target + 1e-9, "monotone, no overshoot");
            assert!(c.zoom - last < 0.2, "no frame jumps more than a fifth of an octave: {}", c.zoom - last);
            last = c.zoom;
            frames += 1;
            assert!(frames < 120);
        }
        assert!((c.zoom - target).abs() < 1e-9);
        assert!(frames > 8, "it takes more than a few frames: {frames}");
    }

    #[test]
    fn the_point_under_the_cursor_stays_put_through_the_whole_glide() {
        let (w, h, sx, sy) = (900.0, 700.0, 640.0, 180.0);
        let mut c = cam();
        let (lat, lng) = map::screen_to_ll(&c, sx, sy, w, h);
        let mut m = Motion::default();
        m.wheel(&c, sx, sy, 240.0, 1.0);
        while m.is_moving() {
            m.step(&mut c, w, h, 1.0, DT, false);
            let (la, ln) = map::screen_to_ll(&c, sx, sy, w, h);
            assert!((la - lat).abs() < 1e-6 && (ln - lng).abs() < 1e-6);
        }
    }

    #[test]
    fn notches_in_a_row_add_up_and_the_range_holds() {
        let mut c = cam();
        let mut m = Motion::default();
        for _ in 0..3 {
            m.wheel(&c, 100.0, 100.0, 120.0, 1.0);
        }
        assert!((m.zoom_target().unwrap() - 9.62).abs() < 1e-9);
        for _ in 0..80 {
            m.wheel(&c, 100.0, 100.0, 120.0, 1.0);
        }
        assert!(m.zoom_target().unwrap() <= map::max_zoom(1.0, c.lat) + 1e-9);
        while m.is_moving() {
            m.step(&mut c, 900.0, 700.0, 1.0, DT, false);
        }
        assert!(c.zoom <= map::max_zoom(1.0, c.lat) + 1e-9);
        for _ in 0..80 {
            m.wheel(&c, 100.0, 100.0, -120.0, 1.0);
        }
        while m.is_moving() {
            m.step(&mut c, 900.0, 700.0, 1.0, DT, false);
        }
        assert!((c.zoom - map::min_zoom(900.0, 700.0, 1.0)).abs() < 1e-6, "zooming out stops where the map bounds fill the view");
    }

    #[test]
    fn a_fling_carries_on_and_is_at_rest_in_about_400_ms() {
        let mut c = cam();
        let mut m = Motion::default();
        // the hand moves 33 px every 16 ms (about 2000 px/s), then lets go
        for i in 1..=8 {
            map::pan(&mut c, 33.0, 0.0, 900.0, 700.0);
            m.drag(33.0, 0.0, 1000 + i * 16);
        }
        m.release(1000 + 8 * 16 + 4);
        assert!(m.is_moving());
        let start = (c.lat, c.lng);
        let mut t = 0.0;
        while m.is_moving() {
            m.step(&mut c, 900.0, 700.0, 1.0, DT, false);
            t += DT;
            assert!(t < 1.0);
        }
        assert!(t > 0.25 && t < 0.55, "stops in about 400 ms: {t}");
        assert!(c.lng < start.1, "the picture carried on in the direction it was thrown (the camera went west)");
    }

    #[test]
    fn a_pointer_that_stopped_before_release_leaves_no_momentum_and_a_new_grab_stops_it() {
        let mut m = Motion::default();
        m.drag(30.0, 0.0, 1000);
        m.drag(30.0, 0.0, 1016);
        m.release(1016 + 200);
        assert!(!m.is_moving());
        m.drag(30.0, 0.0, 2000);
        m.drag(30.0, 0.0, 2016);
        m.release(2020);
        assert!(m.is_moving());
        m.stop();
        assert!(!m.is_moving());
    }

    #[test]
    fn nothing_moves_by_itself() {
        let mut c = cam();
        let before = (c.lat, c.lng, c.zoom);
        let mut m = Motion::default();
        for _ in 0..30 {
            assert!(!m.step(&mut c, 900.0, 700.0, 1.0, DT, false));
        }
        assert_eq!(before, (c.lat, c.lng, c.zoom));
    }

    #[test]
    fn while_the_pointer_is_down_there_is_no_inertia() {
        let mut c = cam();
        let mut m = Motion::default();
        m.drag(30.0, 0.0, 1000);
        m.drag(30.0, 0.0, 1016);
        let at = (c.lat, c.lng);
        m.step(&mut c, 900.0, 700.0, 1.0, DT, true);
        assert_eq!(at, (c.lat, c.lng));
    }
}
