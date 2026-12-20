//! Frame-time probe, off unless `WARROOM_FRAMESTATS=<file>` is set. It writes two kinds of lines to that file, local only
//! (no network, no telemetry): `F <unix_ms>` for every frame the renderer finishes, and `T <unix_ms> <micros>` for every map
//! tick on the UI thread (how long it held the UI). `tool/framestats.py` turns them into p50/p95/max per phase.
//! The renderer notifier is not available on every renderer; then only the `T` lines are written.

use std::io::Write;
use std::sync::Mutex;
use std::time::Instant;

use slint::{ComponentHandle, RenderingState};

use crate::AppWindow;

pub struct Probe {
    out: std::io::BufWriter<std::fs::File>,
}

static PROBE: Mutex<Option<Probe>> = Mutex::new(None);

fn with(f: impl FnOnce(&mut Probe)) {
    if let Ok(mut g) = PROBE.lock() {
        if let Some(p) = g.as_mut() {
            f(p);
        }
    }
}

fn unix_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
}

pub fn install(ui: &AppWindow) {
    let Ok(path) = std::env::var("WARROOM_FRAMESTATS") else { return };
    let Ok(file) = std::fs::File::create(&path) else { return };
    if let Ok(mut g) = PROBE.lock() {
        *g = Some(Probe { out: std::io::BufWriter::new(file) });
    }
    let ok = ui.window().set_rendering_notifier(|state, _| {
        if matches!(state, RenderingState::AfterRendering) {
            with(|p| {
                let _ = writeln!(p.out, "F {:.3}", unix_ms());
            });
        }
    });
    with(|p| {
        let _ = writeln!(p.out, "# rendering notifier: {}", if ok.is_ok() { "yes" } else { "no" });
    });
}

/// The camera the map is showing this tick (`C <unix_ms> <zoom> <lat> <lng>`), so a jump between two frames can be measured.
pub fn camera(zoom: f64, lat: f64, lng: f64) {
    with(|p| {
        let _ = writeln!(p.out, "C {:.3} {zoom:.5} {lat:.6} {lng:.6}", unix_ms());
    });
}

/// Time one UI-thread tick.
pub fn tick<R>(f: impl FnOnce() -> R) -> R {
    if !PROBE.lock().map(|g| g.is_some()).unwrap_or(false) {
        return f();
    }
    let started = Instant::now();
    let r = f();
    let us = started.elapsed().as_micros();
    with(|p| {
        let _ = writeln!(p.out, "T {:.3} {us}", unix_ms());
        let _ = p.out.flush();
    });
    r
}

/// One map raster painted on the worker thread (`R <unix_ms> <micros> <w> <h>`).
pub fn raster(took: std::time::Duration, w: u32, h: u32) {
    with(|p| {
        let _ = writeln!(p.out, "R {:.3} {} {w} {h}", unix_ms(), took.as_micros());
    });
}
