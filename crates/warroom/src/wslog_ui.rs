//! The connection log window: turns the ring into the few rows that are on screen.
//!
//! Newest first, so a new event appears at the top and nothing under the reader moves (while the list is
//! scrolled down, the offset is shifted by the height of what was added above). Rows are 32 px; an expanded
//! message row adds its raw JSON in a recessed box. Only the visible rows, plus one viewport of overscan on
//! each side, are given to the Slint model.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};
use warroom_core::{tr, Lang};

use crate::wslog::{self, Entry, Shared};
use crate::{AppWindow, WsRow};

pub const ROW_H: f32 = 32.0;
/// Line height of the 12 px monospace JSON, and the padding of its box (top and bottom) plus the gap under it.
pub const JSON_LINE_H: f32 = 15.6;
pub const JSON_PAD: f32 = 8.0;
pub const JSON_GAP: f32 = 8.0;
/// Advance of one IBM Plex Mono glyph at 12 px.
const GLYPH_W: f32 = 7.2;

/// Hard-wrap the pretty JSON to `cols` characters for display (long strings would otherwise run off the panel).
/// Continuation lines keep the line's indent plus two spaces. Copy and export are never wrapped.
pub fn wrap_lines(text: &str, cols: usize) -> Vec<String> {
    let cols = cols.max(16);
    let mut out = Vec::new();
    for line in text.lines() {
        let chars: Vec<char> = line.chars().collect();
        if chars.len() <= cols {
            out.push(line.to_string());
            continue;
        }
        let indent = chars.iter().take_while(|c| **c == ' ').count().min(cols / 2);
        let pad = " ".repeat(indent + 2);
        let mut start = 0;
        let mut first = true;
        while start < chars.len() {
            let room = if first { cols } else { cols - pad.chars().count() };
            let end = (start + room).min(chars.len());
            let piece: String = chars[start..end].iter().collect();
            out.push(if first { piece } else { format!("{pad}{piece}") });
            start = end;
            first = false;
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

pub fn json_box_h(lines: usize) -> f32 {
    lines as f32 * JSON_LINE_H + 2.0 * JSON_PAD
}

/// (y, h) for every entry in order, and the total height.
pub fn layout(heights: &[f32]) -> (Vec<(f32, f32)>, f32) {
    let mut y = 0.0;
    let mut out = Vec::with_capacity(heights.len());
    for h in heights {
        out.push((y, *h));
        y += *h;
    }
    (out, y)
}

/// Indices of the rows to build: those touching [scroll - view, scroll + 2·view].
pub fn visible(rows: &[(f32, f32)], scroll: f32, view_h: f32) -> std::ops::Range<usize> {
    let lo = scroll - view_h;
    let hi = scroll + 2.0 * view_h;
    let first = rows.iter().position(|(y, h)| y + h > lo).unwrap_or(rows.len());
    let last = rows.iter().rposition(|(y, _)| *y < hi).map(|i| i + 1).unwrap_or(first);
    first..last.max(first)
}

struct State {
    expanded: HashSet<u64>,
    /// Newest first.
    entries: Vec<Arc<Entry>>,
    geom: Vec<(f32, f32)>,
    heights: Vec<f32>,
    total: f32,
    json: HashMap<(u64, usize), Rc<Vec<String>>>,
    cols: usize,
    rev: u64,
    dropped: u64,
    lang: Option<Lang>,
    was_open: bool,
    last_vy: f32,
    last_range: (usize, usize),
    top_seq: Option<u64>,
    flash_until: Option<Instant>,
    dirty: bool,
    last_build: Instant,
}

fn cols_for(view_w: f32) -> usize {
    (((view_w - 2.0 * 16.0 - 2.0 * 8.0) / GLYPH_W).floor() as i64 - 1).max(16) as usize
}

fn note(lang: Lang, count: usize, dropped: u64) -> String {
    let mut s = tr(lang, "wslog.count").replace("{n}", &count.to_string());
    if dropped > 0 {
        s.push_str(" · ");
        s.push_str(&tr(lang, "wslog.dropped").replace("{n}", &dropped.to_string()));
    }
    s
}

fn flash(ui: &AppWindow, st: &mut State, text: String) {
    ui.set_wslog_flash(text.into());
    st.flash_until = Some(Instant::now() + Duration::from_secs(4));
}

fn tick(ui: &AppWindow, st: &mut State, shared: &Shared, lang: Lang) {
    if !ui.get_wslog_open() {
        if st.was_open {
            st.was_open = false;
            st.entries = Vec::new();
            st.json.clear();
        }
        return;
    }
    if let Some(t) = st.flash_until {
        if Instant::now() >= t {
            st.flash_until = None;
            ui.set_wslog_flash("".into());
        }
    }
    let opening = !st.was_open;
    if opening {
        st.was_open = true;
        st.top_seq = None;
        ui.set_wslog_vy(0.0);
        st.last_vy = 0.0;
        st.dirty = true;
    }
    let view_h = ui.get_wslog_view_h().max(120.0);
    let view_w = ui.get_wslog_view_w().max(200.0);
    let cols = cols_for(view_w);
    let rev = shared.rev();
    let dropped = shared.dropped();
    let vy = ui.get_wslog_vy();
    // New events alone repaint at most 4 times a second (a busy feed would otherwise repaint the panel at 30 fps);
    // a click, a resize, a language change or the first open rebuild at once.
    let urgent = st.dirty || cols != st.cols || st.lang != Some(lang);
    let fresh = (rev != st.rev || dropped != st.dropped) && st.last_build.elapsed() >= Duration::from_millis(250);
    let content_changed = urgent || fresh;
    if !content_changed && (vy - st.last_vy).abs() < 0.5 {
        return;
    }
    let mut vy_set = vy;
    if content_changed {
        let mut entries = shared.snapshot();
        entries.reverse();
        // Keep what the reader sees where it is: add the height that appeared above the old top entry.
        let prev_geom_top = st.top_seq;
        if cols != st.cols {
            st.json.clear();
        }
        let live: HashSet<u64> = entries.iter().map(|e| e.seq).collect();
        st.expanded.retain(|s| live.contains(s));
        st.json.retain(|(s, _), _| live.contains(s));
        let mut heights = Vec::with_capacity(entries.len());
        for e in &entries {
            let mut h = ROW_H;
            if st.expanded.contains(&e.seq) && wslog::has_raw(&e.ev) {
                let lines = st
                    .json
                    .entry((e.seq, cols))
                    .or_insert_with(|| Rc::new(wrap_lines(&wslog::pretty(&wslog::raw_of(&e.ev).unwrap_or_default()), cols)))
                    .len();
                h += json_box_h(lines) + JSON_GAP;
            }
            heights.push(h);
        }
        let (geom, total) = layout(&heights);
        if let Some(top) = prev_geom_top {
            if vy < -4.0 {
                if let Some(i) = entries.iter().position(|e| e.seq == top) {
                    vy_set = vy - geom[i].0;
                }
            }
        }
        st.top_seq = entries.first().map(|e| e.seq);
        st.entries = entries;
        st.geom = geom;
        st.heights = heights;
        st.total = total;
        st.rev = rev;
        st.dropped = dropped;
        st.cols = cols;
        st.lang = Some(lang);
        st.dirty = false;
        st.last_build = Instant::now();
        ui.set_wslog_note(note(lang, st.entries.len(), dropped).into());
        ui.set_wslog_total_h(total);
        let max_scroll = (total - view_h).max(0.0);
        vy_set = vy_set.clamp(-max_scroll, 0.0);
    }
    let scroll = -vy_set;
    let range = visible(&st.geom, scroll, view_h);
    st.last_range = (range.start, range.end);
    let mut rows = Vec::with_capacity(range.len());
    for i in range {
        let e = &st.entries[i];
        let (label, detail) = wslog::describe(&e.ev, lang);
        let msg = wslog::has_raw(&e.ev);
        let open = msg && st.expanded.contains(&e.seq);
        let (json, json_h) = if open {
            let lines = st.json.get(&(e.seq, cols)).cloned().unwrap_or_default();
            // Each line starts with a left-to-right mark so Hebrew strings cannot flip the layout.
            (wslog::ltr_lines(&lines.join("\n")), json_box_h(lines.len()))
        } else {
            (String::new(), 0.0)
        };
        rows.push(WsRow {
            key: e.seq as i32,
            y: st.geom[i].0,
            h: st.heights[i],
            time: wslog::clock(e.at_ms).into(),
            label: label.into(),
            detail: detail.into(),
            tone: wslog::tone(&e.ev),
            expandable: msg,
            open,
            json: json.into(),
            json_h,
        });
    }
    ui.set_wslog_rows(ModelRc::new(VecModel::from(rows)));
    if (vy_set - vy).abs() >= 0.5 {
        ui.set_wslog_vy(vy_set);
    }
    st.last_vy = vy_set;
}

/// Hook the log window to the UI. The returned timer must be kept alive.
pub fn wire(ui: &AppWindow, shared: Shared, lang: Rc<RefCell<Lang>>, data: PathBuf) -> Timer {
    let st = Rc::new(RefCell::new(State {
        expanded: HashSet::new(),
        entries: Vec::new(),
        geom: Vec::new(),
        heights: Vec::new(),
        total: 0.0,
        json: HashMap::new(),
        cols: 0,
        rev: u64::MAX,
        dropped: 0,
        lang: None,
        was_open: false,
        last_vy: 0.0,
        last_range: (0, 0),
        top_seq: None,
        flash_until: None,
        dirty: true,
        last_build: Instant::now(),
    }));

    {
        let st = st.clone();
        ui.on_wslog_toggle(move |key| {
            let mut s = st.borrow_mut();
            let key = key as u32 as u64;
            if !s.expanded.remove(&key) {
                s.expanded.insert(key);
            }
            s.dirty = true;
        });
    }
    {
        let ui_w = ui.as_weak();
        ui.on_wslog_close(move || {
            if let Some(ui) = ui_w.upgrade() {
                ui.set_wslog_open(false);
            }
        });
    }
    {
        let (ui_w, st, shared, lang) = (ui.as_weak(), st.clone(), shared.clone(), lang.clone());
        ui.on_wslog_copy(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let text = wslog::export_text(&shared.snapshot(), shared.dropped());
            ui.invoke_wslog_copy_text(text.into());
            let l = *lang.borrow();
            flash(&ui, &mut st.borrow_mut(), tr(l, "wslog.copied"));
        });
    }
    {
        let (ui_w, st, shared, lang) = (ui.as_weak(), st.clone(), shared.clone(), lang.clone());
        ui.on_wslog_export(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let l = *lang.borrow();
            let msg = match wslog::export_to(&data, &shared.snapshot(), shared.dropped()) {
                // The file name only, never the folder. It is Latin text: isolate it so it keeps its own direction inside a Hebrew sentence.
                Ok(p) => {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    tr(l, "wslog.saved").replace("{p}", &format!("\u{2066}{name}\u{2069}"))
                }
                Err(_) => tr(l, "wslog.save_failed"),
            };
            flash(&ui, &mut st.borrow_mut(), msg);
        });
    }

    let timer = Timer::default();
    let ui_w = ui.as_weak();
    timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
        let Some(ui) = ui_w.upgrade() else { return };
        let l = *lang.borrow();
        tick(&ui, &mut st.borrow_mut(), &shared, l);
    });
    timer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_json_lines_wrap_to_the_columns_and_keep_their_text() {
        let line = format!("      \"{}\"", "x".repeat(200));
        let w = wrap_lines(&line, 60);
        assert!(w.len() >= 4);
        assert!(w.iter().all(|l| l.chars().count() <= 60), "{w:?}");
        assert!(w[1].starts_with("        "), "continuation is indented two more");
        let joined: String = w.iter().map(|l| l.trim_start().to_string()).collect();
        assert_eq!(joined, line.trim_start());
        assert_eq!(wrap_lines("a\nb", 60), vec!["a".to_string(), "b".to_string()]);
        assert_eq!(wrap_lines("", 60), vec![String::new()]);
        // Hebrew counts by characters, not bytes.
        let he = format!("\"{}\"", "ש".repeat(50));
        assert_eq!(wrap_lines(&he, 60).len(), 1);
    }

    #[test]
    fn layout_stacks_rows_and_the_window_is_the_viewport_with_one_screen_of_overscan() {
        let heights = vec![ROW_H; 1000];
        let (geom, total) = layout(&heights);
        assert_eq!(total, 32_000.0);
        assert_eq!(geom[10].0, 320.0);
        let r = visible(&geom, 0.0, 400.0);
        assert_eq!(r.start, 0);
        assert!(r.end <= 40, "a 400 px view plus 2 screens of lookahead: {r:?}");
        let r = visible(&geom, 16_000.0, 400.0);
        assert!(r.start >= 480 && r.end <= 540, "{r:?}");
        assert!(r.len() < 40, "never the whole list");
        // A tall expanded row in the middle is still found.
        let mut h = heights.clone();
        h[5] = 600.0;
        let (g, _) = layout(&h);
        let r = visible(&g, 400.0, 100.0);
        assert_eq!(r.start, 5, "the tall row is first, it spans the viewport: {r:?}");
        assert_eq!(r.end, 6, "nothing else is within a screen of it: {r:?}");
        assert!(visible(&[], 0.0, 100.0).is_empty());
    }

    #[test]
    fn an_expanded_box_grows_with_its_lines() {
        assert!((json_box_h(10) - (156.0 + 16.0)).abs() < 0.01);
    }

    #[test]
    fn the_panel_wraps_to_what_fits() {
        assert_eq!(cols_for(560.0), 70);
        assert_eq!(cols_for(100.0), 16);
    }
}
