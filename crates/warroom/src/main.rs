//! War Room desktop shell. The window only observes state and emits commands.
//! Parsing, rules, and history live on the alert thread.

// UI wiring functions take the window plus the shared cells they update; bundling them into structs would only rename the arguments.
#![allow(clippy::too_many_arguments)]

mod assets;
mod baselabels;
mod labels;
mod audio;
mod focus;
mod framestats;
mod gesture;
mod markslots;
mod fontw;
mod map;
mod mapdata;
mod marks;
mod vmap;
mod net;
mod places;
mod rules_ctl;
mod custom_sounds;
mod pickers;

thread_local! {
    /// Bumped whenever a playback preview starts, stops or is interrupted, so stale timers do nothing.
    static PREVIEW_GEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static PREVIEW_AUDIO: std::cell::RefCell<Option<std::sync::mpsc::Sender<audio::AudioCmd>>> = const { std::cell::RefCell::new(None) };
}
mod rules_ui;
mod runtime;
mod safety;
mod setup_ui;
mod updater_ui;
mod sidebar;
mod motion;
mod sim;
mod sim_ui;
mod tray;
mod viewsync;
mod wslog;
mod news;
mod ops;
mod wslog_ui;
mod windowing;
mod awake;
mod bundled_sounds;

use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use warroom_core::{
    tr, AppSettings, CityIndex, FeedSource, FeedSourceOrder, Lang,
    PolygonSet, PriorityRule, ThreatKind,
};
use warroom_persist::Db;
use warroom_security::{data_dir, AuditLog};

use crate::map::{frame_points, country_corners, Camera, Fly, MapCity, MapRequest};
use crate::runtime::{kinds_from, priority_from, Cmd};

slint::include_modules!();

fn main() {
    // A crash is written to logs/crash.log and the app starts again (see safety.rs), instead of a silent exit.
    safety::install(data_dir().join("logs"));
    if let Err(err) = run() {
        eprintln!("{err}");
        std::process::exit(1);
    }
}

thread_local! {
    /// The single-copy lock, kept until exit or until this process starts the next copy (updater_ui releases it).
    static INSTANCE: std::cell::OnceCell<std::cell::RefCell<Option<windowing::Instance>>> = const { std::cell::OnceCell::new() };
}

/// Release the single-copy lock so a copy this process starts can take it.
pub fn release_instance_lock() {
    INSTANCE.with(|c| {
        if let Some(slot) = c.get() {
            if let Some(i) = slot.borrow_mut().take() {
                i.release();
            }
        }
    });
}

fn run() -> Result<(), String> {
    let exe = std::env::current_exe().unwrap_or_default();
    let exe_dir = exe.parent().unwrap_or(Path::new(".")).to_path_buf();
    let data = data_dir();
    let _ = std::fs::create_dir_all(&data);
    // One copy only. A second start asks the running one to show its window and ends here. (The wait covers a
    // copy that is just ending: the restart after an update or a crash.)
    // A copy started by the update supervisor of an older version (0.1.0, emergency.1 to .4) finds that old copy still
    // running and holding the single-copy lock while it watches this start. That lock is not a second user start:
    // take the lock if it is free, otherwise carry on without it.
    let supervised = std::env::var_os("WARROOM_SUPERVISED").is_some();
    let instance = match windowing::Instance::acquire(&data, Duration::from_secs(4)) {
        Some(i) => Some(i),
        None if supervised => None,
        None => return Ok(()),
    };
    INSTANCE.with(|c| { let _ = c.set(std::cell::RefCell::new(instance)); });
    // A staged update is swapped in (and started) before anything else opens; a bad one is rolled back.
    let early = updater_ui::early(&data);
    // Detect a new install BEFORE reading/writing settings, rules, or opening history.db (SPEC §25.1).
    let first_run = warroom_core::is_first_run(&data);
    if first_run {
        let _ = warroom_core::mark_setup_pending(&data);
    }
    // One-time move of the old default sounds to the voice clips (settings and the seed rules), before either is used.
    let default_sounds_pending = if first_run { false } else { migrate_default_sounds(&data) };
    let mut settings = load_settings(&data);
    if first_run {
        settings.lang = warroom_core::os_default_lang();
    }
    let mut rules = load_rules(&data);
    if default_sounds_pending && warroom_core::migrate_seed_default_sounds(&mut rules) > 0 {
        let _ = safety::write_atomic(&data.join("rules.json"), &rules_ui::file_bytes(&rules));
    }
    let audit = AuditLog::open();

    let cities_hash = assets::sha256_hex(assets::CITIES_JSON);
    let polygons_hash = assets::sha256_hex(assets::POLYGONS_JSON);
    let mut boot_error = String::new();
    if cities_hash != assets::CITIES_SHA256 || polygons_hash != assets::POLYGONS_SHA256 {
        boot_error = "embedded catalog hash mismatch".into();
        audit.record("integrity_fail", "embedded-catalog");
    }
    #[cfg(windows)]
    {
        match focus::authenticode(&exe) {
            Ok(()) => audit.record("signature", "authenticode-ok"),
            Err(err) => {
                audit.record("signature", "unsigned-or-untrusted");
                if cfg!(feature = "require-integrity") {
                    boot_error = err;
                }
            }
        }
    }

    let cities = CityIndex::bundled(assets::CITIES_JSON).map_err(|e| format!("cities: {e}"))?;
    // Saved rules that name a place by an id the current catalog replaced follow it (one-time rewrite).
    if warroom_core::migrate_rule_cities(&mut rules, &cities) > 0 {
        let _ = safety::write_atomic(&data.join("rules.json"), &serde_json::to_vec_pretty(&rules).unwrap_or_default());
    }
    let polygons = PolygonSet::from_json(assets::POLYGONS_JSON).unwrap_or_default();
    let polygons_fit = Rc::new(polygons.clone());
    if cities.is_empty() && boot_error.is_empty() {
        boot_error = "city catalog is empty".into();
    }

    // Only a failed integrity check blocks (the embedded catalog hash, or an unsigned binary in a require-integrity build).
    let blocked = !boot_error.is_empty();

    let db = Db::open(&data.join("history.db"));
    // An older updater swaps only the binary, so sounds/ may be from an older version: write the clips built into this
    // executable that are missing or outdated. If the folder cannot be written, they play from memory instead.
    let mut sounds = find_dir(&sound_candidates(&exe_dir));
    {
        let target = sounds.clone().unwrap_or_else(|| exe_dir.join("sounds"));
        let healed = bundled_sounds::heal(&target);
        if sounds.is_none() && target.is_dir() {
            sounds = Some(target.clone());
        }
        if !healed.written.is_empty() || !healed.failed.is_empty() {
            eprintln!("[sounds] built-in clips written: {:?}; not writable (played from memory): {:?}", healed.written, healed.failed);
        }
    }
    // The connection log: a bounded ring, fed off the hot path, read only by the log window.
    let (ws_recorder, ws_shared) = wslog::start();
    let runtime = if blocked {
        None
    } else {
        let rt = runtime::start(
            cities.clone(),
            rules.clone(),
            settings.clone(),
            db,
            sounds,
            data.join("logs").join("warroom.log"),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let source_order = Arc::new(std::sync::atomic::AtomicU8::new(settings.feed_source_order.as_u8()));
        net::spawn(rt.cmd_tx.clone(), stop.clone(), ws_recorder, source_order.clone());
        Some((rt, stop, source_order))
    };

    let (map_tx, map_rx) = std::sync::mpsc::channel();
    let (frame_tx, frame_rx) = std::sync::mpsc::channel();
    map::spawn(polygons, map_rx, frame_tx);

    let ui = AppWindow::new().map_err(|e| e.to_string())?;
    // Closing the window must not stop the alerts: it minimizes. Quit is in Settings (and Mod+Q).
    let ui_close = ui.as_weak();
    ui.window().on_close_requested(move || {
        if let Some(ui) = ui_close.upgrade() {
            ui.window().set_minimized(true);
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
    let lang = Rc::new(RefCell::new(settings.lang));
    let _wslog_timer = wslog_ui::wire(&ui, ws_shared, lang.clone(), data.clone());
    let lang_cb = lang.clone();
    ui.on_translate(move |key| tr(*lang_cb.borrow(), key.as_str()).into());
    ui.set_rtl(settings.lang.is_rtl());
    ui.set_lang_rev(1);
    labels::apply_labels(&ui, settings.lang);
    ui.set_set_lang(if settings.lang == Lang::He { 1 } else { 0 });
    ui.set_muted(settings.muted);
    ui.set_set_muted(settings.muted);
    ui.set_set_silent_exit(settings.silent_exit);
    ui.set_set_mute_unmatched(settings.mute_unmatched);
    ui.set_set_log(settings.file_log);
    ui.set_set_log_cities(settings.log_cities);
    ui.set_set_alert_vol(pct(settings.alert_volume));
    ui.set_set_base_vol(pct(settings.baseline_volume));
    ui.set_set_clear_vol(pct(settings.all_clear_volume));
    ui.set_set_master_vol(pct(settings.master_volume));
    ui.set_set_ack_idx(ack_index(settings.auto_ack_secs));
    ui.set_set_theme(i32::from(settings.appearance));
    ui.global::<Tokens>().set_appearance(i32::from(settings.appearance));
    let os_motion = motion::watch_os();
    ui.global::<Tokens>().set_os_reduce_motion(os_motion.load(std::sync::atomic::Ordering::Relaxed));
    ui.global::<Tokens>().set_motion(i32::from(settings.motion));
    ui.set_set_motion(i32::from(settings.motion));
    ui.set_set_source_order(settings.feed_source_order.as_index());
    ui.set_set_auto_update(settings.auto_update);
    if let Some(p) = early.resume_page {
        ui.set_page(p);
    }
    show_sounds(&ui, &settings, settings.lang);
    refresh_my_sounds(&ui, &data, settings.lang);
    show_about(&ui, settings.lang, &data, false);
    ui.set_boot_error(boot_error.clone().into());
    ui.set_block_detail(boot_error.into());
    let blank = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(8, 8);
    ui.set_map_image(slint::Image::from_rgba8(blank));
    framestats::install(&ui);

    let rules_ui = Rc::new(RefCell::new(rules));
    let settings_ui = Rc::new(RefCell::new(settings));
    let cities_ui = cities;
    let cmd = runtime.as_ref().map(|(rt, _, _)| rt.cmd_tx.clone());
    let audio = runtime.as_ref().map(|(rt, _, _)| rt.audio_tx.clone());
    let view = runtime.as_ref().map(|(rt, _, _)| rt.view.clone());
    let source_order = runtime.as_ref().map(|(_, _, so)| so.clone());
    // The Rules tab: list, editor state, reorder, Save; the first rule is open at start.
    let rules_ctl = rules_ctl::RulesCtl::new(&ui, cmd.clone(), rules_ui.clone(), settings_ui.clone(), lang.clone(), cities_ui.clone(), data.clone());
    PREVIEW_AUDIO.with(|a| *a.borrow_mut() = audio.clone());
    audio::set_custom_data_dir(data.clone());
    {
        let data_my = data.clone();
        let lang_my = lang.clone();
        let settings_my = settings_ui.clone();
        let rules_my = rules_ctl.clone();
        let cmd_my = cmd.clone();
        let audio_my = audio.clone();
        let audio_del = audio.clone();
        let settings_del = settings_my.clone();
        let ui_my = ui.as_weak();
        ui.on_my_sound_play(move |id| {
            let Some(ui) = ui_my.upgrade() else { return };
            if ui.get_my_playing_id() == id {
                if let Some(tx) = &audio_my {
                    let _ = tx.send(audio::AudioCmd::StopPreview);
                }
                ui.set_my_playing_id(slint::SharedString::default());
                return;
            }
            if let (Some(tx), Some(path)) = (&audio_my, custom_sounds::path_for(&data_my, id.as_str())) {
                let _ = path;
                let steps = vec![warroom_core::SoundPlay { sound_id: id.to_string(), repeat: 1, pause_s: 0 }];
                let _ = tx.send(audio::AudioCmd::Preview { steps, volume: settings_my.borrow().master_volume });
                ui.set_my_playing_id(id.clone());
                let weak = ui_my.clone();
                let id2 = id.clone();
                slint::Timer::single_shot(std::time::Duration::from_millis(custom_sounds::load(&data_my).iter().find(|s| s.id == id.as_str()).map(|s| s.duration_ms).unwrap_or(3000) + 200), move || {
                    if let Some(ui) = weak.upgrade() {
                        if ui.get_my_playing_id() == id2 {
                            ui.set_my_playing_id(slint::SharedString::default());
                        }
                    }
                });
            }
        });
        let data_my = data.clone();
        let lang_my2 = lang.clone();
        let settings_my2 = settings_ui.clone();
        let ui_my = ui.as_weak();
        ui.on_my_sound_rename(move |id, name| {
            let Some(ui) = ui_my.upgrade() else { return };
            let lang = *lang_my2.borrow();
            if name.trim().is_empty() {
                ui.set_my_sounds_error(tr(lang, "mysounds.err.name").into());
                return;
            }
            match custom_sounds::rename(&data_my, id.as_str(), name.as_str()) {
                Ok(_) => {
                    ui.set_my_sounds_error(slint::SharedString::default());
                    ui.set_my_rename_id(slint::SharedString::default());
                    refresh_my_sounds(&ui, &data_my, lang);
                    show_sounds(&ui, &settings_my2.borrow(), lang);
                }
                Err(()) => ui.set_my_sounds_error(tr(lang, "mysounds.err.rename").into()),
            }
        });
        let data_my = data.clone();
        let ui_my = ui.as_weak();
        ui.on_my_sound_delete(move |id, confirmed| {
            let Some(ui) = ui_my.upgrade() else { return };
            let lang = *lang_my.borrow();
            let id = id.to_string();
            let rules = rules_my.all_rules();
            let n = rules_using(&rules, &id);
            let in_settings = settings_del.borrow();
            let used_settings = settings_using(&in_settings, &id);
            drop(in_settings);
            if !confirmed && (n > 0 || used_settings) {
                let name = custom_sounds::name_of(&data_my, &id).unwrap_or_default();
                ui.set_my_delete_text(delete_confirm_text(lang, &name, n, used_settings).into());
                ui.set_my_delete_id(id.clone().into());
                ui.set_my_rename_id(slint::SharedString::default());
                return;
            }
            if ui.get_my_playing_id() == id.as_str() {
                if let Some(tx) = &audio_del {
                    let _ = tx.send(audio::AudioCmd::StopPreview);
                }
                ui.set_my_playing_id(slint::SharedString::default());
            }
            // Save rules and settings without the sound first; only then remove the file.
            rules_my.forget_sound(&id);
            {
                let mut s = settings_del.borrow_mut();
                let mut rules_unused: Vec<PriorityRule> = Vec::new();
                forget_custom_sound(&mut rules_unused, &mut s, &id);
                save_settings(&data_my, &s);
                if let Some(tx) = &cmd_my {
                    let _ = tx.send(Cmd::Settings(s.engine()));
                }
            }
            match custom_sounds::remove(&data_my, &id) {
                Ok(()) => ui.set_my_sounds_error(slint::SharedString::default()),
                Err(()) => ui.set_my_sounds_error(tr(lang, "mysounds.err.delete").into()),
            }
            ui.set_my_delete_id(slint::SharedString::default());
            refresh_my_sounds(&ui, &data_my, lang);
            show_sounds(&ui, &settings_del.borrow(), lang);
        });
    }
    rules_ctl.wire(&ui);
    rules_ctl.initial();
    let _setup_timer = setup_ui::wire(
        &ui,
        first_run && !blocked,
        cities_ui.clone(),
        rules_ui.clone(),
        settings_ui.clone(),
        lang.clone(),
        cmd.clone(),
        rules_ctl.clone(),
        data.clone(),
    );

    wire(
        &ui,
        cmd.clone(),
        audio.clone(),
        source_order.clone(),
        settings_ui.clone(),
        lang.clone(),
        rules_ctl.clone(),
        cities_ui.clone(),
        data.clone(),
    );


    let camera = Rc::new(RefCell::new(Camera::default()));
    let shown = Rc::new(RefCell::new(Camera::default()));
    let shown_scale = Rc::new(RefCell::new(map_scale(&ui)));
    let drag = Rc::new(RefCell::new(None::<(f32, f32)>));
    let dragging = Rc::new(RefCell::new(false));
    let fly = Rc::new(RefCell::new(None::<Fly>));
    let gest = Rc::new(RefCell::new(gesture::Motion::default()));
    let pinch_last = Rc::new(Cell::new(1.0f32));
    let glance = Rc::new(RefCell::new(None::<String>));
    let force_frame = Rc::new(RefCell::new(false));
    let map_seq = Rc::new(RefCell::new(0u64));
    let focus_seen = Rc::new(RefCell::new(0u64));
    let picked_seen = Rc::new(RefCell::new(String::from("\u{0}")));
    let area_seen = Rc::new(RefCell::new(String::from("\u{0}")));
    let sim_seen = Rc::new(RefCell::new(String::new()));
    let map_seen = Rc::new(RefCell::new(String::new()));
    let ack_deadline = Rc::new(RefCell::new(0i64));
    let popup_ids = Rc::new(RefCell::new(Vec::<String>::new()));
    let ack_card = Rc::new(RefCell::new(String::new()));

    let _ui_map = ui.as_weak();
    let cam_cb = camera.clone();
    let drag_cb = drag.clone();
    let ui_pan = ui.as_weak();
    let shown_pan = shown.clone();
    let scale_pan = shown_scale.clone();
    let dragging_pan = dragging.clone();
    let fly_pan = fly.clone();
    let gest_pan = gest.clone();
    ui.on_map_pan(move |x, y, w, h| {
        let Some(ui) = ui_pan.upgrade() else { return };
        let scale = map_scale(&ui);
        let mut drag = drag_cb.borrow_mut();
        let mut cam = cam_cb.borrow_mut();
        if let Some((lx, ly)) = *drag {
            // The picture follows the pointer 1:1; the velocity the hand has is kept for the release.
            let (dx, dy) = ((x - lx) as f64 * scale as f64, (y - ly) as f64 * scale as f64);
            map::pan(&mut cam, dx, dy, w as f64 * scale as f64, h as f64 * scale as f64);
            gest_pan.borrow_mut().drag(dx, dy, unix_ms());
            // A real drag belongs to the user. Do not ease back to the frame.
            *fly_pan.borrow_mut() = None;
        } else {
            // A press catches a glide in flight.
            gest_pan.borrow_mut().stop();
            *fly_pan.borrow_mut() = None;
        }
        *drag = Some((x, y));
        touch_map();
        *dragging_pan.borrow_mut() = true;
        follow_map(&ui, &cam, &shown_pan.borrow(), *scale_pan.borrow());
    });
    let cam_wheel = camera.clone();
    let ui_wheel = ui.as_weak();
    let shown_wheel = shown.clone();
    let scale_wheel = shown_scale.clone();
    let fly_wheel = fly.clone();
    let gest_wheel = gest.clone();
    ui.on_map_wheel(move |x, y, w, h, delta| {
        if delta == 0.0 {
            return;
        }
        let Some(ui) = ui_wheel.upgrade() else { return };
        let scale = map_scale(&ui) as f64;
        let mut cam = cam_wheel.borrow_mut();
        let (sx, sy) = (x as f64 * scale, y as f64 * scale);
        let mut g = gest_wheel.borrow_mut();
        // Continuous zoom, anchored at the cursor: each event moves the zoom target and the camera glides to it.
        g.wheel(&cam, sx, sy, delta as f64, scale);
        if ui.global::<Tokens>().get_reduce_motion() {
            // Reduced motion: the zoom lands at once.
            if let Some(t) = g.zoom_target() {
                map::zoom_to_at(&mut cam, sx, sy, w as f64 * scale, h as f64 * scale, t, scale);
            }
            g.stop();
        }
        *fly_wheel.borrow_mut() = None;
        touch_map();
        follow_map(&ui, &cam, &shown_wheel.borrow(), *scale_wheel.borrow());
    });
    let cam_pinch = camera.clone();
    let ui_pinch = ui.as_weak();
    let shown_pinch = shown.clone();
    let scale_pinch = shown_scale.clone();
    let fly_pinch = fly.clone();
    let gest_pinch = gest.clone();
    let last_pinch = pinch_last.clone();
    ui.on_map_pinch(move |factor, x, y, w, h| {
        let Some(ui) = ui_pinch.upgrade() else { return };
        // `factor` is the whole pinch so far; the zoom moves by the change since the last event, about the fingers' centre.
        let ratio = (factor / last_pinch.replace(factor).max(1e-3)).clamp(0.5, 2.0);
        let scale = map_scale(&ui) as f64;
        let mut cam = cam_pinch.borrow_mut();
        let z = cam.zoom + f64::from(ratio).log2();
        map::zoom_to_at(&mut cam, x as f64 * scale, y as f64 * scale, w as f64 * scale, h as f64 * scale, z, scale);
        gest_pinch.borrow_mut().stop();
        *fly_pinch.borrow_mut() = None;
        touch_map();
        follow_map(&ui, &cam, &shown_pinch.borrow(), *scale_pinch.borrow());
    });
    let last_pinch_end = pinch_last.clone();
    ui.on_map_pinch_end(move || last_pinch_end.set(1.0));
    let ui_hover = ui.as_weak();
    let cam_hover = camera.clone();
    let drag_up = drag.clone();
    let dragging_up = dragging.clone();
    let seen_up = map_seen.clone();
    let force_up = force_frame.clone();
    let gest_up = gest.clone();
    ui.on_map_up(move || {
        gest_up.borrow_mut().release(unix_ms());
        *drag_up.borrow_mut() = None;
        *dragging_up.borrow_mut() = false;
        seen_up.borrow_mut().clear();
        *force_up.borrow_mut() = true;
    });
    ui.on_map_hover(move |x, y, w, h| {
        let Some(ui) = ui_hover.upgrade() else { return };
        let scale = map_scale(&ui) as f64;
        let cam = cam_hover.borrow();
        let (lat, lng) = map::screen_to_ll(&cam, x as f64 * scale, y as f64 * scale, w as f64 * scale, h as f64 * scale);
        ui.set_pointer(format!("{lat:6.3}  {lng:6.3}").into());
    });

    let ui_timer = ui.as_weak();
    let view_timer = view.clone();
    let lang_timer = lang.clone();
    let focus_timer = focus_seen.clone();
    let picked_timer = picked_seen.clone();
    let area_timer = area_seen.clone();
    let sim_timer = sim_seen.clone();
    let cities_timer = cities_ui.clone();
    let rules_timer = rules_ui.clone();
    let data_timer = data.clone();
    let ack_timer = ack_deadline.clone();
    let popup_ids_timer = popup_ids.clone();
    let ack_card_timer = ack_card.clone();
    // The sidebar, Earlier and History lists keep one model each for the life of the window;
    // the tick edits only the rows that changed (see viewsync).
    let side = Rc::new(RefCell::new(sidebar::SideUi::default()));
    ui.set_side_items(side.borrow().items.model());
    ui.set_open_lines(side.borrow().lines.model());
    let side_timer = side.clone();
    let mut history_sync: viewsync::RowSync<Row> = viewsync::RowSync::default();
    ui.set_history_rows(history_sync.model());
    let seen_timer = Rc::new(RefCell::new(viewsync::Seen::default()));
    let os_motion_timer = os_motion.clone();
    let cmd_timer = cmd.clone();
    let settings_timer = settings_ui.clone();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
        let Some(ui) = ui_timer.upgrade() else { return };
        let now = unix_ms();
        let mut seen = seen_timer.borrow_mut();
        {
            let tokens = ui.global::<Tokens>();
            let os = os_motion_timer.load(std::sync::atomic::Ordering::Relaxed);
            if tokens.get_os_reduce_motion() != os {
                tokens.set_os_reduce_motion(os);
            }
        }
        // Once a second: the card's shelter line, the only countdown left. The sidebar
        // has nothing that counts down, so it is not refreshed here.
        let now_s = now.div_euclid(1000);
        let second_changed = seen.now_s != now_s;
        if second_changed {
            seen.now_s = now_s;
        }
        // Mouse-up is not a separate callback: if the pointer left, the next
        // pan starts fresh because we clear the drag when the button is up
        // by watching a hover without pan. Cleared below when no pan arrives
        // is handled by map-pan itself. A click with no move keeps one point.
        if let Some(view) = view_timer.as_ref() {
            if let Ok(state) = view.lock() {
                let lang = *lang_timer.borrow();
                // The board's events, built once per tick and only if a block below needs them: the
                // sidebar, the open row, the card queue and the card all read the same grouping.
                let events = std::cell::LazyCell::new(|| sidebar::group_events(&state.active, now, lang));
                // Each block below repaints only when what it shows has changed: the state
                // generation counters come from the alert thread, the language and the
                // History filter from the UI side.
                let lang_changed = seen.lang != Some(lang);
                if ui.get_db_memory() != state.db_memory {
                    ui.set_db_memory(state.db_memory);
                    show_about(&ui, lang, &data_timer, state.db_memory);
                }
                // Flood guard: 5 alerts in 1 s pauses alert-path motion until 2 s of quiet.
                let flooding = seen.flood.update(state.diag.acted, now);
                if flooding != seen.flooding {
                    seen.flooding = flooding;
                    ui.global::<Tokens>().set_flood(flooding);
                }
                // The rows fit their text to the sidebar width, which the window size decides (300 / 360).
                let side_w = sidebar::window_side_width(&ui);
                let width_changed = seen.side_width_changed(side_w);
                let earlier_open = ui.get_earlier_open();
                let earlier_changed = seen.earlier_open.replace(earlier_open) != Some(earlier_open);
                let board_changed = lang_changed || width_changed || earlier_changed || seen.rev != state.rev;
                if board_changed {
                    seen.rev = state.rev;
                    let ui_conn = ui_conn_state(state.conn);
                    ui.set_conn(ui_conn);
                    ui.set_conn_label(conn_label(lang, ui_conn, state.backoff_ms, state.conn_source, state.conn_relay_source_down).into());
                    ui.set_backoff(if state.backoff_ms == 0 {
                        SharedString::default()
                    } else {
                        format!("{}ms", state.backoff_ms).into()
                    });
                    let mut side = side_timer.borrow_mut();
                    sidebar::refresh_list(&ui, &state, &mut side, &cities_timer, &rules_timer.borrow(), lang, now, flooding, &events);
                    sidebar::refresh_open(&ui, &state, &mut side, &cities_timer, lang, now, &events);
                    ui.set_diag_line(diag_line(&state, lang).into());
                } else {
                    // a row that left finishes its fade, then it is dropped from the list
                    let mut side = side_timer.borrow_mut();
                    if side.dying_due(now) {
                        sidebar::refresh_list(&ui, &state, &mut side, &cities_timer, &rules_timer.borrow(), lang, now, flooding, &events);
                    }
                }
                let hist_query = ui.get_hist_query();
                let hist_filter = ui.get_hist_filter();
                if lang_changed
                    || seen.history_rev != state.history_rev
                    || seen.hist_query != hist_query
                    || seen.hist_filter != hist_filter
                {
                    seen.history_rev = state.history_rev;
                    seen.hist_query = hist_query.clone();
                    seen.hist_filter = hist_filter;
                    history_sync.sync(rows_history(&state.history, lang, &hist_query, hist_filter, &cities_timer));
                    ui.set_hist_total(state.stats.total.to_string().into());
                    ui.set_hist_today(state.stats.last_24h.to_string().into());
                    ui.set_hist_summary(if state.stats.total == 0 {
                        tr(lang, "history.empty")
                    } else if state.stats.last_24h == state.stats.total {
                        // Same number twice reads as noise: say it once.
                        tr(lang, "history.summary_24h").replace("{n24}", &state.stats.last_24h.to_string())
                    } else {
                        tr(lang, "history.summary")
                            .replace("{n24}", &state.stats.last_24h.to_string())
                            .replace("{total}", &state.stats.total.to_string())
                    }.into());
                    ui.set_hist_top(top_line(&state.stats, lang, &cities_timer).into());
                }
                // the visible window state is remembered every tick, and a state an un-minimize lost is put back
                focus::tick(ui.window());
                if state.focus_gen != *focus_timer.borrow() {
                    *focus_timer.borrow_mut() = state.focus_gen;
                    focus::raise(ui.window());
                }
                let popups_changed = seen.popup_rev != state.popup_rev;
                let mut index = ui.get_popup_index().max(0) as usize;
                // The shown finished card was dropped for a live one: the swap is the ordinary paging
                // swap, no motion, no cross-fade.
                let mut quiet_swap = false;
                // the order follows the board too (an early warning upgraded to active moves up)
                if popups_changed || (board_changed && !state.popups.is_empty()) {
                    seen.popup_rev = state.popup_rev;
                    // pager order = the sidebar's comparator (sidebar::card_order)
                    // a finished card leaves the queue when something live is queued; it is hidden here
                    // at once and the runtime is asked (once) to remove it. Nothing is announced or played.
                    let plan = sidebar::plan_cards(&state.popups, &events, now);
                    seen.finished = plan.finished.clone();
                    seen.drop_sent.retain(|id| state.popups.iter().any(|a| a.id == *id));
                    let fresh: Vec<String> = plan.drop.iter().filter(|id| !seen.drop_sent.contains(*id)).cloned().collect();
                    if !fresh.is_empty() {
                        seen.drop_sent.extend(fresh.iter().cloned());
                        if let Some(tx) = &cmd_timer {
                            let _ = tx.send(Cmd::DropFinished(fresh));
                        }
                    }
                    let ids: Vec<String> = plan.order.iter().map(|a| a.id.clone()).collect();
                    if ids != *popup_ids_timer.borrow() {
                        let shown_before = popup_ids_timer.borrow().get(index).cloned();
                        quiet_swap = shown_before.is_some_and(|s| plan.drop.contains(&s));
                        let critical: Vec<String> = plan.order.iter().filter(|a| a.priority == warroom_core::AlertPriority::Critical).map(|a| a.id.clone()).collect();
                        index = runtime::choose_popup_index_focus(&popup_ids_timer.borrow(), index, &ids, &plan.drop, &critical);
                        *popup_ids_timer.borrow_mut() = ids;
                        ui.set_popup_index(index as i32);
                        *ack_timer.borrow_mut() = 0;
                    }
                    ui.set_popup_count(popup_ids_timer.borrow().len() as i32);
                }
                // An event-over card closes itself 10 s after it finished, shown or not.
                // Nothing waits on the user, and nothing is played.
                {
                    let finished = std::mem::take(&mut seen.finished);
                    for id in runtime::finished_due(&mut seen.over_since, &finished, now) {
                        if let Some(tx) = &cmd_timer {
                            let _ = tx.send(Cmd::Ack(id));
                        }
                    }
                    seen.finished = finished;
                }
                let shown = popup_ids_timer.borrow().get(index).cloned();
                if let Some(alert) = shown.and_then(|id| state.popups.iter().find(|a| a.id == id)) {
                    let card_changed = alert.id != *ack_card_timer.borrow();
                    let prev_card = ack_card_timer.borrow().clone();
                    if card_changed {
                        *ack_card_timer.borrow_mut() = alert.id.clone();
                        *ack_timer.borrow_mut() = 0;
                    }
                    // The card's own text only changes when the queue, the shown page or the
                    // language changes (or the card was closed under us); the countdown below
                    // runs every tick.
                    if popups_changed
                        || card_changed
                        || board_changed
                        || lang_changed
                        || seen.popup_index != index as i32
                        || !ui.get_popup_open()
                    {
                        seen.popup_index = index as i32;
                        ui.set_popup_open(true);
                        ui.set_popup_id(alert.id.clone().into());
                        ui.set_popup_page_label(
                            tr(lang, "card.pager_a11y")
                                .replace("{i}", &(index + 1).to_string())
                                .replace("{n}", &popup_ids_timer.borrow().len().to_string())
                                .into(),
                        );
                        let view = card_view(alert, &state, lang, now, &cities_timer, &events, &rules_timer.borrow());
                        ui.set_popup_kicker(tr(lang, view.threat.i18n_key()).into());
                        ui.set_popup_drill(alert.is_drill);
                        ui.set_popup_kind(sidebar::glyph_kind(view.threat));
                        // The same card changing state cross-fades; a card that replaces another
                        // because of an upgrade does too. A new alert never tweens colour.
                        let was_open = ui.get_popup_open();
                        let prev_in_queue = state.popups.iter().any(|a| a.id == prev_card);
                        let crossfade = was_open
                            && seen.card_state >= 0
                            && seen.card_state != view.state
                            && (!card_changed || !prev_in_queue)
                            && !quiet_swap;
                        ui.set_popup_crossfade(crossfade);
                        if card_changed && !crossfade && !quiet_swap && !seen.shown_cards.contains(&alert.id) {
                            ui.set_popup_enter_seq(ui.get_popup_enter_seq() + 1);
                        }
                        seen.shown_cards.insert(alert.id.clone());
                        if seen.shown_cards.len() > 200 {
                            seen.shown_cards.clear();
                            seen.shown_cards.insert(alert.id.clone());
                        }
                        seen.card_state = view.state;
                        ui.set_popup_state(view.state);
                        ui.set_popup_badge(view.badge.into());
                        ui.set_popup_early_note(early_warning_note(alert, &state, lang).into());
                        ui.set_popup_headline(view.headline.clone().into());
                        ui.set_popup_todo(view.todo.clone().into());
                        ui.set_popup_names(ModelRc::new(VecModel::from(
                            view.names.iter().map(|n| CardName { text: n.text.as_str().into(), matched: n.matched, ended: n.ended }).collect::<Vec<_>>(),
                        )));
                        ui.set_popup_names_tail(view.tail.clone().into());
                        ui.set_popup_names_lines(view.lines as i32);
                        ui.set_popup_names_a11y(view.names_a11y.clone().into());
                        ui.set_popup_where(view.where_text.clone().into());
                        ui.set_popup_where_label(if view.where_text.is_empty() { String::new() } else { format!("{}, {}", tr(lang, "v4.showAll"), view.where_text) }.into());
                        ui.set_popup_details(tr(lang, "card.details").into());
                        ui.set_popup_stamp_full(sidebar::card_stamp_full(lang, view.top.map_or(0, |t| t.stamp_ms)).into());
                        ui.set_popup_pager_short(sidebar::pager_short(index, popup_ids_timer.borrow().len()).into());
                        // The Details disclosure starts closed on every card.
                        if card_changed {
                            ui.set_popup_details_open(false);
                        }
                        ui.set_popup_event_key(view.key.clone().into());
                        seen.shelter = (view.rockets, view.top);
                        seen.shelter_text = None;
                        seen.when_text = None;
                        ui.set_popup_place_ids(
                            if alert.is_nationwide {
                                "country".to_string()
                            } else {
                                alert.cities.iter().map(|c| c.id.to_string()).collect::<Vec<_>>().join(",")
                            }
                            .into(),
                        );
                    }
                    // The shelter line changes its text once a second and never otherwise (no motion).
                    // "Alert at 08:41 \u{b7} 2 min ago": the text only changes at minute marks, so it is set
                    // only when it differs; no list is touched.
                    if second_changed || seen.when_text.is_none() {
                        let (text, spoken) = sidebar::card_when(lang, seen.shelter.1.map_or(0, |t| t.first_ms), seen.shelter.1.map_or(0, |t| t.last_ms), now);
                        if seen.when_text.as_deref() != Some(text.as_str()) {
                            ui.set_popup_when(text.as_str().into());
                            ui.set_popup_when_a11y(spoken.as_str().into());
                            seen.when_text = Some(text);
                        }
                    }
                    if second_changed || seen.shelter_text.is_none() {
                        let text = sidebar::shelter_line(lang, seen.shelter.0, seen.shelter.1, now);
                        if seen.shelter_text.as_deref() != Some(text.as_str()) {
                            ui.set_popup_shelter_line(text.as_str().into());
                            seen.shelter_text = Some(text);
                        }
                    }
                    let ack = settings_timer.borrow().auto_ack_secs;
                    if ack > 0 && *ack_timer.borrow() == 0 {
                        *ack_timer.borrow_mut() = now + ack as i64 * 1000;
                    }
                    let left_ms = (*ack_timer.borrow() - now).max(0);
                    if ack > 0 && *ack_timer.borrow() > 0 {
                        ui.set_popup_auto_text(runtime::ack_countdown_text(&tr(lang, "popup.auto"), left_ms).into());
                    } else {
                        ui.set_popup_auto_text(SharedString::default());
                    }
                    if *ack_timer.borrow() > 0 && now >= *ack_timer.borrow() {
                        if let Some(tx) = &cmd_timer {
                            let _ = tx.send(Cmd::Ack(alert.id.clone()));
                        }
                        *ack_timer.borrow_mut() = 0;
                    }
                } else {
                    ui.set_popup_open(false);
                    seen.card_state = -1;
                    ui.set_popup_id(SharedString::default());
                    *ack_timer.borrow_mut() = 0;
                    *ack_card_timer.borrow_mut() = String::new();
                }
                seen.lang = Some(lang);
                let _ = state.export_note;
            }
        }
        drop(seen);
        let query = ui.get_rule_search().to_string();
        let picked = ui.get_rule_cities().to_string();
        let city_key = format!("{query}|{picked}|{}", ui.get_lang_rev());
        if city_key != *picked_timer.borrow() {
            *picked_timer.borrow_mut() = city_key;
            let lang = *lang_timer.borrow();
            let chosen: Vec<i64> = picked
                .split(',')
                .filter_map(|part| part.trim().parse::<i64>().ok())
                .collect();
            let chips: Vec<Chip> = chosen
                .iter()
                .filter_map(|id| cities_timer.by_id(*id).map(|city| city_chip(city, lang)))
                .collect();
            ui.set_rule_chips(ModelRc::new(VecModel::from(chips)));
            let hits: Vec<Hit> = cities_timer
                .search(&query, SEARCH_LIMIT + chosen.len())
                .into_iter()
                .filter(|city| !chosen.contains(&city.id))
                .take(SEARCH_LIMIT)
                .map(|city| city_hit(city, lang, &cities_timer))
                .collect();
            ui.set_city_hits(ModelRc::new(VecModel::from(hits)));
        }
        let area_query = ui.get_area_search().to_string();
        let area_key = format!("{area_query}|{}|{}", ui.get_rule_areas(), ui.get_lang_rev());
        if area_key != *area_timer.borrow() {
            *area_timer.borrow_mut() = area_key;
            let lang = *lang_timer.borrow();
            let chosen: Vec<String> = ui
                .get_rule_areas()
                .split(',')
                .map(|part| part.trim().to_string())
                .filter(|part| !part.is_empty())
                .collect();
            let hits: Vec<Hit> = cities_timer
                .search_areas(&area_query, SEARCH_LIMIT + chosen.len())
                .into_iter()
                .filter(|area| !chosen.iter().any(|code| code == &area.code.to_string()))
                .take(SEARCH_LIMIT)
                .map(|area| area_hit(area, lang))
                .collect();
            ui.set_area_hits(ModelRc::new(VecModel::from(hits)));
            let chips: Vec<Chip> = chosen
                .iter()
                .filter_map(|code| code.parse::<i64>().ok())
                .filter_map(|n| cities_timer.areas().iter().find(|area| area.code == n))
                .map(|area| Chip { id: area.code as i32, label: area.display(lang).into() })
                .collect();
            ui.set_area_chips(ModelRc::new(VecModel::from(chips)));
        }
        let sim_query = ui.get_sim_search().to_string();
        let sim_picked = ui.get_sim_cities().to_string();
        let sim_key = format!("{sim_query}|{sim_picked}|{}", ui.get_lang_rev());
        if sim_key != *sim_timer.borrow() {
            *sim_timer.borrow_mut() = sim_key;
            let lang = *lang_timer.borrow();
            let chosen = parse_ids(&sim_picked);
            let hits: Vec<Hit> = cities_timer
                .search(&sim_query, SEARCH_LIMIT + chosen.len())
                .into_iter()
                .filter(|c| !chosen.contains(&c.id))
                .take(SEARCH_LIMIT)
                .map(|c| city_hit(c, lang, &cities_timer))
                .collect();
            ui.set_sim_hits(ModelRc::new(VecModel::from(hits)));
            let chips: Vec<Chip> = chosen
                .iter()
                .filter_map(|id| cities_timer.by_id(*id))
                .map(|c| city_chip(c, lang))
                .collect();
            ui.set_sim_chips(ModelRc::new(VecModel::from(chips)));
        }
    });

    let ui_focus = ui.as_weak();
    let view_focus = view.clone();
    let polys_focus = polygons_fit.clone();
    let cam_focus = camera.clone();
    let fly_focus = fly.clone();
    let shown_focus = shown.clone();
    let scale_focus = shown_scale.clone();
    ui.on_focus_city(move |id| {
        let id = id.to_string();
        if id.is_empty() {
            return;
        }
        let Some(ui) = ui_focus.upgrade() else { return };
        ui.set_focused_id(if id == "country" {
            SharedString::default()
        } else {
            id.clone().into()
        });
        aim_map(
            &ui,
            view_focus.as_ref(),
            &polys_focus,
            &cam_focus,
            &fly_focus,
            &shown_focus.borrow(),
            *scale_focus.borrow(),
            &id,
        );
    });
    // ---- the sidebar's expandable rows: one row open, one place highlighted.
    let side_refresh = {
        let view = view.clone();
        let side = side.clone();
        let cities = cities_ui.clone();
        let lang = lang.clone();
        Rc::new(move |ui: &AppWindow| {
            if let Some(view) = view.as_ref() {
                if let Ok(state) = view.lock() {
                    {
                        let (now, lang) = (unix_ms(), *lang.borrow());
                        let events = sidebar::group_events(&state.active, now, lang);
                        sidebar::refresh_open(ui, &state, &mut side.borrow_mut(), &cities, lang, now, &events);
                    }
                }
            }
        })
    };
    let ui_toggle = ui.as_weak();
    let side_toggle = side.clone();
    let refresh_toggle = side_refresh.clone();
    ui.on_side_toggle(move |key, ids| {
        let Some(ui) = ui_toggle.upgrade() else { return };
        {
            let mut sd = side_toggle.borrow_mut();
            if sd.open.as_deref() == Some(key.as_str()) {
                sd.close();
            } else {
                sd.open_key(&key);
            }
        }
        refresh_toggle(&ui);
        // First click opens and frames the whole event; closing leaves the framing alone.
        if ui.get_open_key() == key && !ids.is_empty() {
            ui.invoke_focus_city(ids);
        }
    });
    // The card's "All N places" button: open the event's row in the sidebar (if it is not open
    // already), scroll it into view and frame the event.
    let ui_all_places = ui.as_weak();
    let side_all_places = side.clone();
    let refresh_all_places = side_refresh.clone();
    let all_places_timer = Rc::new(Timer::default());
    ui.on_card_all_places(move || {
        let Some(ui) = ui_all_places.upgrade() else { return };
        let key = ui.get_popup_event_key().to_string();
        if key.is_empty() {
            return;
        }
        let (ids, at) = {
            let mut sd = side_all_places.borrow_mut();
            let ids = sd.row_ids(&key).unwrap_or_else(|| ui.get_popup_place_ids().to_string());
            if sd.open.as_deref() != Some(key.as_str()) {
                sd.open_key(&key);
            }
            (ids, sd.keys.iter().position(|k| *k == key))
        };
        refresh_all_places(&ui);
        if !ids.is_empty() {
            ui.invoke_focus_city(ids.into());
        }
        if let Some(i) = at {
            ui.set_nav_row(i as i32);
            let weak = ui.as_weak();
            all_places_timer.start(TimerMode::SingleShot, Duration::from_millis(250), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_nav_row(-1);
                }
            });
        }
    });
    let ui_place = ui.as_weak();
    let side_place = side.clone();
    let refresh_place = side_refresh.clone();
    ui.on_side_frame_place(move |id| {
        let Some(ui) = ui_place.upgrade() else { return };
        side_place.borrow_mut().highlighted = i64::from(id);
        refresh_place(&ui);
        ui.invoke_focus_city(id.to_string().into());
    });
    let ui_area = ui.as_weak();
    let side_area = side.clone();
    let refresh_area = side_refresh.clone();
    ui.on_side_frame_area(move |id| {
        let Some(ui) = ui_area.upgrade() else { return };
        let ids = {
            let mut sd = side_area.borrow_mut();
            let area = i64::from(id);
            if sd.summary_mode {
                // nationwide: one area open at a time, its places under it
                sd.opts.open_area = if sd.opts.open_area == Some(area) { None } else { Some(area) };
                sd.opts.show_all = None;
            } else {
                // a capped list: open the whole list at that area
                sd.opts.show_all = Some(-1);
            }
            sd.area_ids(area)
        };
        refresh_area(&ui);
        if !ids.is_empty() {
            ui.invoke_focus_city(ids.into());
        }
    });
    let ui_fold = ui.as_weak();
    let side_fold = side.clone();
    let refresh_fold = side_refresh.clone();
    ui.on_side_fold_area(move |id, open, matches| {
        let Some(ui) = ui_fold.upgrade() else { return };
        side_fold.borrow_mut().opts.set_area(i64::from(id), open, matches.max(0) as usize);
        refresh_fold(&ui);
    });
    let ui_all = ui.as_weak();
    let side_all = side.clone();
    let refresh_all = side_refresh.clone();
    ui.on_side_show_all(move |id| {
        let Some(ui) = ui_all.upgrade() else { return };
        {
            let mut sd = side_all.borrow_mut();
            let want = Some(i64::from(id));
            sd.opts.show_all = if sd.opts.show_all == want { None } else { want };
        }
        refresh_all(&ui);
    });
    let ui_hover = ui.as_weak();
    ui.on_side_hover_place(move |id, over| {
        let Some(ui) = ui_hover.upgrade() else { return };
        // The map draws one pulse when the hovered place changes; -1 means none.
        ui.set_hover_place(if over { id } else { -1 });
    });
    let ui_nav = ui.as_weak();
    let side_nav = side.clone();
    let nav_timer = Rc::new(Timer::default());
    ui.on_side_row_nav(move |key, dir| {
        let Some(ui) = ui_nav.upgrade() else { return };
        let sd = side_nav.borrow();
        let Some(at) = sd.keys.iter().position(|k| k == key.as_str()) else { return };
        let step = if dir < 0 { -1 } else { 1 };
        let mut i = at as i64 + step;
        while i >= 0 && (i as usize) < sd.keys.len() && sd.keys[i as usize].is_empty() {
            i += step;
        }
        if i < 0 || i as usize >= sd.keys.len() {
            return;
        }
        // Move the cursor: the ListView scrolls the row into view, the row takes focus when it
        // exists. Both properties are cleared again so the next press starts fresh.
        ui.set_nav_row(i as i32);
        ui.set_nav_key(sd.keys[i as usize].clone().into());
        let weak = ui.as_weak();
        nav_timer.start(TimerMode::SingleShot, Duration::from_millis(250), move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_nav_key(SharedString::default());
                ui.set_nav_row(-1);
            }
        });
    });
    let ui_page = ui.as_weak();
    let ack_page = ack_deadline.clone();
    ui.on_popup_page(move |dir| {
        let Some(ui) = ui_page.upgrade() else { return };
        let count = ui.get_popup_count();
        if count <= 1 {
            return;
        }
        let next = (ui.get_popup_index() + dir).clamp(0, count - 1);
        if next != ui.get_popup_index() {
            ui.set_popup_index(next);
            *ack_page.borrow_mut() = 0;
        }
    });
    let glance_frame = glance.clone();
    let ui_frame = ui.as_weak();
    ui.on_frame_map(move || {
        if let Some(ui) = ui_frame.upgrade() {
            ui.set_focused_id(SharedString::default());
        }
        // "Show all alerts": frame every live alert, and let go of the hand hold so new alerts are framed again.
        clear_map_hold();
        *glance_frame.borrow_mut() = Some("*".into());
    });
    let glance_reset = glance.clone();
    let ui_reset = ui.as_weak();
    ui.on_reset_map(move || {
        if let Some(ui) = ui_reset.upgrade() {
            ui.set_focused_id(SharedString::default());
        }
        *glance_reset.borrow_mut() = Some("home".into());
    });
    let cam_zoom_btn = camera.clone();
    let ui_zoom_btn = ui.as_weak();
    let shown_zoom_btn = shown.clone();
    let scale_zoom_btn = shown_scale.clone();
    let fly_zoom_btn = fly.clone();
    let gest_zoom_btn = gest.clone();
    ui.on_map_zoom(move |dir| {
        if dir == 0.0 {
            return;
        }
        let Some(ui) = ui_zoom_btn.upgrade() else { return };
        let scale = map_scale(&ui) as f64;
        let w = f64::from(ui.get_map_w()) * scale;
        let h = f64::from(ui.get_map_h()) * scale;
        let mut cam = cam_zoom_btn.borrow_mut();
        let mut g = gest_zoom_btn.borrow_mut();
        // A key or button step is one octave about the centre, and it glides like the wheel (it lands at once under reduced motion).
        g.zoom_by(&cam, w / 2.0, h / 2.0, dir as f64, scale);
        if ui.global::<Tokens>().get_reduce_motion() {
            if let Some(t) = g.zoom_target() {
                map::zoom_to_at(&mut cam, w / 2.0, h / 2.0, w, h, t, scale);
            }
            g.stop();
        }
        *fly_zoom_btn.borrow_mut() = None;
        touch_map();
        follow_map(&ui, &cam, &shown_zoom_btn.borrow(), *scale_zoom_btn.borrow());
    });

    let ui_map_timer = ui.as_weak();
    let view_map = view.clone();
    let cam_map = camera.clone();
    let shown_map = shown.clone();
    let scale_map = shown_scale.clone();
    let seq_map = map_seq.clone();
    let seen_map = map_seen.clone();
    let tx_map = map_tx.clone();
    let dragging_map = dragging.clone();
    let fly_map = fly.clone();
    let glance_map = glance.clone();
    let polys_map = polygons_fit.clone();
    let cam_sent: Rc<Cell<(u64, u64, u64)>> = Rc::new(Cell::new((0, 0, 0)));
    let gest_map = gest.clone();
    let last_tick = Rc::new(Cell::new(std::time::Instant::now()));
    let got_seq = Rc::new(Cell::new(0u64));
    let layout_cam = Rc::new(RefCell::new(Camera::default()));
    // The clusters of the last marks layout (with the camera it was laid out for): a click on one frames its places.
    let clusters: Rc<RefCell<ClusterHits>> = Rc::new(RefCell::new((Vec::new(), Camera::default())));
    let clusters_marks = clusters.clone();
    let (ui_click, cam_click) = (ui.as_weak(), camera.clone());
    ui.on_map_click(move |x, y| {
        let Some(ui) = ui_click.upgrade() else { return };
        let (list, laid) = &*clusters.borrow();
        // the click is in today's px; the boxes are in the layout's: the same thing while the camera rests
        let cam = cam_click.borrow();
        if (cam.zoom - laid.zoom).abs() > 0.02 || (cam.lat - laid.lat).abs() > 1e-4 || (cam.lng - laid.lng).abs() > 1e-4 {
            return;
        }
        let layout = marks::Layout { marks: Vec::new(), legend: Vec::new(), clusters: list.clone() };
        if let Some(ids) = layout.cluster_at(x, y) {
            let ids: Vec<String> = ids.iter().take(400).map(|i| i.to_string()).collect();
            drop(cam);
            ui.invoke_focus_city(ids.join(",").into());
        }
    });
    let last_place = Rc::new(Cell::new(std::time::Instant::now() - Duration::from_secs(1)));
    let slots = Rc::new(RefCell::new(markslots::Slots::default()));
    let mark_rows: Rc<RefCell<Vec<MapMark>>> = Rc::new(RefCell::new(Vec::new()));
    let mark_model = Rc::new(VecModel::<MapMark>::default());
    ui.set_map_marks(ModelRc::from(mark_model.clone()));
    let map_cache = Rc::new(RefCell::new(MapCache::default()));
    let hover_seen: Rc<Cell<(i32, i64)>> = Rc::new(Cell::new((-1, 0)));
    let map_extra: Rc<Cell<(bool, i64)>> = Rc::new(Cell::new((true, -1)));
    let framer = Rc::new(RefCell::new(map::Framer::default()));
    // When the last automatic fit ran and the card bottom it used (the card is laid out after the tick that fills it).
    let fit_card: Rc<Cell<(i64, f32)>> = Rc::new(Cell::new((0, 0.0)));
    let force_map = force_frame.clone();
    let last_request = Rc::new(RefCell::new(std::time::Instant::now() - Duration::from_secs(1)));
    let pending: Rc<RefCell<Option<map::MapFrame>>> = Rc::new(RefCell::new(None));
    let lang_marks = lang.clone();
    let cities_marks = cities_ui.clone();
    let anchors_marks = Rc::new(RefCell::new(marks::Anchors::default()));
    let area_names_marks: Rc<RefCell<AreaNamesFor>> = Rc::new(RefCell::new((None, Default::default(), Vec::new())));
    let marks_seen: Rc<Cell<u64>> = Rc::new(Cell::new(0));
    let map_timer = Timer::default();
    map_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || framestats::tick(|| {
        let Some(ui) = ui_map_timer.upgrade() else { return };
        while let Ok(frame) = frame_rx.try_recv() {
            *pending.borrow_mut() = Some(frame);
        }
        let drag = *dragging_map.borrow();
        // Every finished raster is shown at once: it is moved to the live camera below, so it is never late.
        if let Some(frame) = pending.borrow_mut().take() {
            if frame.pixels.len() == frame.width as usize * frame.height as usize * 4 {
                let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(frame.width, frame.height);
                buf.make_mut_bytes().copy_from_slice(&frame.pixels);
                ui.set_map_image(slint::Image::from_rgba8(buf));
                let sc = frame.scale.max(1.0);
                SHOWN_DIM.with(|d| d.set((frame.width as f32 / sc, frame.height as f32 / sc)));
                got_seq.set(frame.seq);
                *shown_map.borrow_mut() = frame.camera;
                *scale_map.borrow_mut() = sc;
            }
        }
        let now = unix_ms();
        let mw = ui.get_map_w().max(32.0);
        let mh = ui.get_map_h().max(32.0);
        let (nationwide, card_due) = if let Some(view) = view_map.as_ref() {
            if let Ok(state) = view.lock() {
                // The board only changes with `rev`; whether a city has aged also depends on the
                // clock, so that is re-read every tick - as one hash, with no allocation.
                let tokens = ui.global::<Tokens>();
                let (still, calm) = (tokens.get_alert_still(), tokens.get_reduce_motion());
                let dark = tokens.get_dark();
                let hover = ui.get_hover_place();
                if hover != hover_seen.get().0 {
                    hover_seen.set((hover, now));
                }
                let hover_t = if calm || hover < 0 { -1.0 } else { (now - hover_seen.get().1) as f32 / 240.0 };
                let highlight = ui.get_highlighted();
                let mut hasher = DefaultHasher::new();
                (dark, highlight, std::mem::discriminant(&*lang_marks.borrow())).hash(&mut hasher);
                for c in &state.active {
                    let m = map_city(c, now, still, hover, hover_t);
                    (m.id, m.state, (m.upgrade * 10.0) as i32, (m.ring * 10.0) as i32, (m.pulse * 10.0) as i32, m.drill).hash(&mut hasher);
                }
                let city_hash = hasher.finish();
                map_extra.set((dark, i64::from(highlight)));
                let mut cache = map_cache.borrow_mut();
                if cache.rev != state.rev {
                    cache.rev = state.rev;
                    cache.spots = state.active.iter().map(|c| (c.city_id, c.lat, c.lng)).collect();
                    let mut ids: Vec<i64> = cache.spots.iter().map(|(id, _, _)| *id).collect();
                    ids.sort_unstable();
                    let mut hasher = DefaultHasher::new();
                    ids.hash(&mut hasher);
                    cache.ids_hash = hasher.finish();
                    cache.city_hash = u64::MAX;
                }
                if cache.city_hash != city_hash {
                    cache.city_hash = city_hash;
                    cache.cities = map_cities(&state.active, now, still, hover, hover_t);
                    cache.places = mark_places(&state.active, now, *lang_marks.borrow());
                }
                (state.nationwide.as_ref().map(|n| n.class), !state.popups.is_empty())
            } else {
                (None, false)
            }
        } else {
            (None, false)
        };
        let cache = map_cache.borrow();
        let spots = &cache.spots;
        // The card opening or closing changes what part of the map is free (acknowledge refits to
        // the full map), so the card state is part of the key.
        let card_now = card_due || ui.get_popup_open();
        let fit_key = (nationwide.is_some(), card_now, cache.ids_hash);
        // Framing is decided here on every tick, visible or not: a new alert while the map is hidden moves the camera
        // target (at once, nobody sees it), and the map shows up already framed.
        let visible = ui.get_page() == 0 && !ui.window().is_minimized();
        let moved = user_moved_recently(now);
        let frame_now = framer.borrow_mut().tick(map::FrameInput {
            key: fit_key,
            size: (mw, mh),
            now_ms: now,
            user_moved: moved,
            dragging: drag,
            visible,
            has_alerts: !spots.is_empty() || nationwide.is_some(),
        });
        if frame_now {
            // An automatic frame (a change in what is alerted overrides the hold) replaces the hand-made view.
            clear_map_hold();
            if glance_map.borrow().is_none() {
                *glance_map.borrow_mut() = Some("*".into());
            }
        }
        if visible && framer.borrow().just_shown() {
            // back in view: paint it at once, and lay the names out again
            *force_map.borrow_mut() = true;
            marks_seen.set(0);
        }
        // The card is laid out after the tick that fills it, so the first fit read the previous card's bottom edge:
        // when the real one differs within a moment of that fit, fit again (card rect + 16 px).
        if visible && !drag && card_now && glance_map.borrow().is_none() && !user_moved_recently(now) {
            let (at, used) = fit_card.get();
            if map::card_refit_due(now, at, used, ui.get_card_bottom()) {
                *glance_map.borrow_mut() = Some("*".into());
            }
        }
        if !drag {
            if let Some(kind) = glance_map.borrow_mut().take() {
                fit_card.set((now, ui.get_card_bottom()));
                let scale = map_scale(&ui) as f64;
                let to = target_for(
                    &kind,
                    &polys_map,
                    spots,
                    nationwide.is_some(),
                    f64::from(mw) * scale,
                    f64::from(mh) * scale,
                    scale,
                    card_obstruction(&ui, card_due),
                );
                let from = cam_map.borrow().clone();
                gest_map.borrow_mut().stop();
                if ui.global::<Tokens>().get_reduce_motion() || !visible {
                    // Reduced motion, or nobody is looking: the camera jumps to the framed view, it does not travel there.
                    *cam_map.borrow_mut() = to;
                    *fly_map.borrow_mut() = None;
                } else {
                    begin_fly(&fly_map, &from, to, now);
                }
            }
            let step = fly_map.borrow().as_ref().map(|f| (f.sample(now), f.done(now)));
            if let Some((next, done)) = step {
                *cam_map.borrow_mut() = next;
                if done {
                    *fly_map.borrow_mut() = None;
                }
            }
        }
        {
            // Hand-driven motion (wheel glide, pan inertia) advances by the real time since the last tick.
            let dt = last_tick.replace(std::time::Instant::now()).elapsed().as_secs_f64().clamp(0.001, 0.05);
            let mut g = gest_map.borrow_mut();
            if g.is_moving() {
                let scale = f64::from(map_scale(&ui));
                g.step(&mut cam_map.borrow_mut(), f64::from(mw) * scale, f64::from(mh) * scale, scale, dt, drag);
            }
        }
        let cam = cam_map.borrow().clone();
        framestats::camera(cam.zoom, cam.lat, cam.lng);
        follow_map(&ui, &cam, &shown_map.borrow(), *scale_map.borrow());
        // Badges and labels  are placed against the camera of the moment and then ride the
        // live camera by the same transform as the land, so they never drift off it. They are placed again when what
        // they show changes, and while the camera moves at most every 100 ms (and once more when it settles) - never per frame.
        {
            let lang_now = *lang_marks.borrow();
            let card = card_obstruction(&ui, card_due);
            let mut h = DefaultHasher::new();
            (mw.to_bits(), mh.to_bits(), cache.city_hash, cache.rev).hash(&mut h);
            (std::mem::discriminant(&lang_now), ui.get_rtl()).hash(&mut h);
            if let Some((l, t, r, b)) = card {
                ((l * 8.0) as i64, (t * 8.0) as i64, (r * 8.0) as i64, (b * 8.0) as i64).hash(&mut h);
            }
            let key = h.finish();
            let cam_changed = {
                let l = layout_cam.borrow();
                (l.zoom, l.lat, l.lng) != (cam.zoom, cam.lat, cam.lng)
            };
            let calm = ui.global::<Tokens>().get_reduce_motion();
            let due = visible && key != marks_seen.get() || visible && (cam_changed && last_place.get().elapsed() >= Duration::from_millis(100));
            if due {
                marks_seen.set(key);
                last_place.set(std::time::Instant::now());
                *layout_cam.borrow_mut() = cam.clone();
                let mut names = area_names_marks.borrow_mut();
                if names.0 != Some(lang_now) {
                    *names = (
                        Some(lang_now),
                        sidebar::AreaNames::new(&cities_marks, lang_now).all().clone(),
                        cities_marks.cities().iter().map(|c| baselabels::CatalogName { id: c.id, name: c.display(lang_now).to_string(), lat: c.lat, lng: c.lng }).collect(),
                    );
                }
                let mut obstacles = Vec::new();
                if let Some((l, t, r, b)) = card {
                    obstacles.push(marks::Rect { x: l as f32, y: t as f32, w: (r - l) as f32, h: (b - t) as f32 });
                }
                let reset = 56.0;
                obstacles.push(marks::Rect { x: if ui.get_rtl() { 0.0 } else { mw - reset }, y: mh - reset, w: reset, h: reset });
                let out = marks::layout(
                    &marks::Cfg { w: mw, h: mh, scale: map_scale(&ui), cam: &cam, he: lang_now == Lang::He, obstacles, area_names: &names.1, catalog: &names.2 },
                    &cache.places,
                    &polys_map,
                    &mut anchors_marks.borrow_mut(),
                );
                sync_marks(&mark_model, &mut mark_rows.borrow_mut(), &mut slots.borrow_mut(), &out.marks, now, calm);
                *clusters_marks.borrow_mut() = (out.clusters.clone(), cam.clone());
                ui.set_map_legend(ModelRc::new(VecModel::from(
                    out.legend.iter().map(|l| MapLegendItem { glyph: l.glyph, state: i32::from(l.state), name: l.name.as_str().into() }).collect::<Vec<_>>(),
                )));
            }
            let (mag, ox, oy) = cam_transform(&cam, &layout_cam.borrow(), map_scale(&ui), mw, mh);
            ui.set_marks_mag(mag);
            ui.set_marks_ox(ox);
            ui.set_marks_oy(oy);
        }
        // The raster is asked for at the live camera, bigger than the box by a margin so a pan never shows its edge,
        // as often as the worker can paint (it takes 3-10 ms): a camera move asks every tick unless two are already
        // out; a change that only touches the alert layer (a place lit, a fade step) asks at most every 100 ms.
        let scale = map_scale(&ui);
        let (rw, rh) = raster_dims(mw, mh, scale);
        let cam_bits = (cam.zoom.to_bits(), cam.lat.to_bits(), cam.lng.to_bits());
        let cam_moved = cam_bits != cam_sent.get();
        let in_flight = seq_map.borrow().saturating_sub(got_seq.get());
        let map_key = format!("{cam_bits:?}|{rw}x{rh}|{}|{}", cache.city_hash, nationwide.map(|c| c as u8).unwrap_or(9));
        // While the map is not on screen nothing is painted: the camera is kept up to date, the picture waits for the show.
        let request_due = visible
            && (*force_map.borrow()
            || if cam_moved { in_flight < 2 } else { last_request.borrow().elapsed() >= Duration::from_millis(100) });
        if request_due {
            *force_map.borrow_mut() = false;
        }
        if map_key != *seen_map.borrow() && request_due {
            *last_request.borrow_mut() = std::time::Instant::now();
            *seen_map.borrow_mut() = map_key;
            cam_sent.set(cam_bits);
            let mut seq = seq_map.borrow_mut();
            *seq = seq.saturating_add(1);
            let _ = tx_map.send(MapRequest {
                width: rw,
                height: rh,
                camera: cam,
                cities: cache.cities.clone(),
                nationwide,
                dark: map_extra.get().0,
                highlight: map_extra.get().1,
                seq: *seq,
                scale,
            });
        }
    }));

    // Drop the drag anchor when the pointer is released. The pan callback
    // cannot see button-up, so a full-window pointer listener is not available;
    // clearing on each timer tick if the UI reports no pressed button is not
    // exposed. The anchor is reset when a pan delta would be huge by clamping
    // inside map::pan.
    let _ = drag;

    // The Updates row in About. Its worker is a separate low-priority thread.
    let _news = wire_news(&ui, &data, lang.clone(), settings_ui.clone());
    let _wall = wire_wall(&ui, &data, lang.clone(), settings_ui.clone(), view.clone(), polygons_fit.clone(), cities_ui.clone());
    let _health_timer = wire_health(&ui, settings_ui.clone(), lang.clone(), audio.clone(), cmd.clone(), data.clone(), view.is_some());
    let _updater_timer = updater_ui::wire(&ui, &data, lang.clone(), settings_ui.borrow().auto_update, view.clone());
    let _ops_timer = wire_ops(&ui, settings_ui.clone(), lang.clone(), rules_ctl.clone(), data.clone(), view.is_some());
    let _window_timer = wire_window(&ui, &data, settings_ui.clone(), lang.clone());
    // Developer aid: WARROOM_SNAPSHOT=<file.png> saves a picture of the window as the app drew it, a few seconds
    // after the start and then every 5 s (no screen capture, nothing brought to the front).
    let _snapshot_timer = std::env::var("WARROOM_SNAPSHOT").ok().map(|path| {
        let weak = ui.as_weak();
        let snap_news = _news.1.clone();
        let snap_wall = _wall.1.clone();
        let t = Timer::default();
        t.start(TimerMode::Repeated, Duration::from_secs(5), move || {
            let Some(ui) = weak.upgrade() else { return };
            let save = |w: &slint::Window, to: &str| {
                if let Ok(buf) = w.take_snapshot() {
                    if let Some(pm) = tiny_skia::IntSize::from_wh(buf.width(), buf.height()).and_then(|size| tiny_skia::Pixmap::from_vec(buf.as_bytes().to_vec(), size)) {
                        let _ = pm.save_png(to);
                    }
                }
            };
            save(ui.window(), &path);
            // with news on, the news window too (opened for the picture), as <file>.news.png
            if ui.get_news_on() {
                if snap_news.borrow().is_none() {
                    ui.invoke_open_news();
                }
                if let Some(nw) = snap_news.borrow().as_ref() {
                    save(nw.window(), &format!("{path}.news.png"));
                }
            }
            if let Some(nw) = snap_wall.borrow().as_ref() {
                save(nw.window(), &format!("{path}.wall.png"));
            }
        });
        t
    });
    // (The window is not touched before the event loop runs: its first placement happens on the first timer tick.)
    ui.run().map_err(|e| e.to_string())?;
    if let Some((rt, stop, _)) = runtime {
        stop.store(true, Ordering::Relaxed);
        let _ = rt.cmd_tx.send(Cmd::Shutdown);
        let _ = rt.audio_tx.send(audio::AudioCmd::Stop);
    }
    // An update restart asked for by the updater (never during an alert): start again, on the same tab.
    updater_ui::relaunch_if_requested();
    Ok(())
}

/// The wall map: a second window with the map alone, framed on every live alert, for a monitor of its own. It has
/// its own map worker (started when the window first opens) and reads the same board the console shows; it never
/// touches the alert thread. Returns what must stay alive.
fn wire_wall(
    ui: &AppWindow,
    data: &Path,
    lang: Rc<RefCell<Lang>>,
    settings: Rc<RefCell<AppSettings>>,
    view: Option<std::sync::Arc<std::sync::Mutex<runtime::ViewState>>>,
    polys: Rc<PolygonSet>,
    cities: CityIndex,
) -> (Timer, Rc<RefCell<Option<WallWindow>>>) {
    type Worker = (std::sync::mpsc::Sender<MapRequest>, std::sync::mpsc::Receiver<map::MapFrame>);
    let window: Rc<RefCell<Option<WallWindow>>> = Rc::new(RefCell::new(None));
    let worker: Rc<RefCell<Option<Worker>>> = Rc::new(RefCell::new(None));
    let placed = Rc::new(Cell::new(true));
    let win_file = data.join("wall-window.json");

    let (slot, wk, weak, st, dir, placed_open, polys_open) = (window.clone(), worker.clone(), ui.as_weak(), settings.clone(), data.to_path_buf(), placed.clone(), polys.clone());
    ui.on_toggle_wall_window(move || {
        let Some(ui) = weak.upgrade() else { return };
        let mut w = slot.borrow_mut();
        let showing = w.as_ref().is_some_and(|nw| nw.window().is_visible());
        if showing {
            if let Some(nw) = w.as_ref() {
                let _ = nw.hide();
            }
        } else {
            if w.is_none() {
                let Ok(nw) = WallWindow::new() else { return };
                let me = ui.as_weak();
                nw.on_leave(move || {
                    if let Some(ui) = me.upgrade() {
                        if ui.get_wall_window_open() {
                            ui.invoke_toggle_wall_window();
                        }
                    }
                });
                let own = nw.as_weak();
                nw.on_toggle_fullscreen(move || {
                    if let Some(nw) = own.upgrade() {
                        nw.window().set_fullscreen(!nw.window().is_fullscreen());
                    }
                });
                *w = Some(nw);
            }
            if wk.borrow().is_none() {
                let (req_tx, req_rx) = std::sync::mpsc::channel();
                let (frame_tx, frame_rx) = std::sync::mpsc::channel();
                map::spawn((*polys_open).clone(), req_rx, frame_tx);
                *wk.borrow_mut() = Some((req_tx, frame_rx));
            }
            if let Some(nw) = w.as_ref() {
                let _ = nw.show();
                placed_open.set(false);
            }
        }
        ui.set_wall_window_open(!showing);
        let mut s = st.borrow_mut();
        if s.wall_window == showing {
            s.wall_window = !showing;
            save_settings(&dir, &s);
        }
    });

    let weak = ui.as_weak();
    let slot = window.clone();
    let mut anchors = marks::Anchors::default();
    let mut seen: (u64, u64, u32, u32, i64, bool, Lang) = (0, u64::MAX, 0, 0, -1, false, Lang::En);
    let mut seq: u64 = 0;
    // what the last repaint request held: size, scale, theme, nationwide, camera, places
    #[allow(clippy::type_complexity)]
    let mut last_sent: Option<(u32, u32, u32, bool, Option<warroom_core::AlertClass>, (u64, u64, u64), Vec<MapCity>)> = None;
    let mut last_saved = windowing::load_from(&win_file);
    let mut ticks: u32 = 0;
    let mut reopen = settings.borrow().wall_window;
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(ui) = weak.upgrade() else { return };
        ticks = ticks.wrapping_add(1);
        if reopen {
            // it was open when the program last ran: open it again, once the main window is up
            if ticks < 10 {
                return;
            }
            reopen = false;
            ui.invoke_toggle_wall_window();
        }
        let guard = slot.borrow();
        let Some(nw) = guard.as_ref() else { return };
        if !nw.window().is_visible() {
            if ui.get_wall_window_open() {
                // closed with its own close button: the setting follows
                drop(guard);
                ui.set_wall_window_open(false);
                let mut s = settings.borrow_mut();
                s.wall_window = false;
                save_settings(&win_file.parent().map(Path::to_path_buf).unwrap_or_default(), &s);
            }
            return;
        }
        let l = *lang.borrow();
        nw.global::<Tokens>().set_appearance(i32::from(settings.borrow().appearance));
        nw.global::<Dir>().set_rtl(l.is_rtl());
        // ---- where it sits: where it was; else fullscreen on the monitor chosen for the wall. The monitors are read
        // only when they are used: on every tick until it is placed, then once a second.
        let want_place = !placed.get();
        let want_save = !want_place && ticks.is_multiple_of(10) && !nw.window().is_minimized();
        let mons = if want_place || want_save { windowing::monitors(nw.window()) } else { Vec::new() };
        if want_place {
            if !mons.is_empty() {
                placed.set(true);
                match windowing::place(last_saved.as_ref(), "", &mons) {
                    Some(p) => windowing::apply(nw.window(), &p),
                    None => windowing::fullscreen_on(nw.window(), &settings.borrow().wall_monitor, true, &mons),
                }
            }
        } else if want_save {
            if let Some(now) = windowing::capture(nw.window(), &mons) {
                if !mons.is_empty() && !now.fullscreen && !windowing::on_any(&mons, now.x, now.y, now.w) {
                    if let Some(p) = windowing::place(Some(&windowing::Saved { monitor: String::new(), ..now.clone() }), "", &mons) {
                        windowing::apply(nw.window(), &p);
                    }
                } else if last_saved.as_ref() != Some(&now) {
                    windowing::save_to(&win_file, &now);
                    last_saved = Some(now);
                }
            }
        }
        // ---- the picture
        let wk = worker.borrow();
        let Some((req_tx, frame_rx)) = wk.as_ref() else { return };
        let mut newest = None;
        while let Ok(frame) = frame_rx.try_recv() {
            newest = Some(frame);
        }
        if let Some(frame) = newest {
            if frame.pixels.len() == frame.width as usize * frame.height as usize * 4 {
                let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(frame.width, frame.height);
                buf.make_mut_bytes().copy_from_slice(&frame.pixels);
                nw.set_map_image(slint::Image::from_rgba8(buf));
            }
        }
        // the words in the corner and the feed warning are the console's own
        nw.set_t_title(tr(l, "wall.title").into());
        nw.set_status(ui.get_active_text());
        nw.set_alerting(ui.get_active_count() > 0);
        nw.set_warn(ui.get_feed_warn());
        let now = unix_ms();
        let clock = clock_text(now);
        if nw.get_clock() != clock.as_str() {
            nw.set_clock(clock.into());
        }
        let Some(view) = view.as_ref() else { return };
        let scale = nw.window().scale_factor().clamp(1.0, 1.5);
        let (w, h) = (nw.get_map_w().max(32.0), nw.get_map_h().max(32.0));
        let (rw, rh) = ((w * scale).round() as u32, (h * scale).round() as u32);
        let dark = nw.global::<Tokens>().get_dark();
        let Ok(state) = view.lock() else { return };
        // repaint when the board, the size, the theme or the language changed, and once a second (states turn with
        // the clock: active to stay-nearby, an ended place leaving)
        let key = (1, state.rev, rw, rh, now / 1000, dark, l);
        if key == seen {
            return;
        }
        seen = key;
        let spots: Vec<(i64, f64, f64)> = state.active.iter().map(|c| (c.city_id, c.lat, c.lng)).collect();
        let nationwide = state.nationwide.as_ref().map(|n| n.class);
        let cities_now = map_cities(&state.active, now, true, -1, -1.0);
        let places = mark_places(&state.active, now, l);
        drop(state);
        let cam = target_for("*", &polys, &spots, nationwide.is_some(), f64::from(rw), f64::from(rh), f64::from(scale), None);
        // a repaint is asked for only when the picture would differ from the one last asked for (the once-a-second
        // pass is there for states that turn with the clock; most seconds nothing has turned)
        let want = (rw, rh, scale.to_bits(), dark, nationwide, (cam.lat.to_bits(), cam.lng.to_bits(), cam.zoom.to_bits()), cities_now);
        if last_sent.as_ref() != Some(&want) {
            seq += 1;
            let _ = req_tx.send(MapRequest { width: rw, height: rh, camera: cam.clone(), cities: want.6.clone(), nationwide, dark, highlight: -1, seq, scale });
            last_sent = Some(want);
        }
        // the marks, laid out for this camera (the corner chip is kept clear)
        let names = sidebar::AreaNames::new(&cities, l);
        let area_names: std::collections::HashMap<i64, String> = places.iter().map(|p| (p.area, names.label(p.area).to_string())).collect();
        let chip = marks::Rect { x: if l.is_rtl() { w - 280.0 } else { 0.0 }, y: 0.0, w: 280.0, h: 80.0 };
        let out = marks::layout(&marks::Cfg { w, h, scale, cam: &cam, he: l == Lang::He, obstacles: vec![chip], area_names: &area_names, catalog: &[] }, &places, &polys, &mut anchors);
        nw.set_marks(ModelRc::new(VecModel::from(out.marks.iter().map(mark_row).collect::<Vec<_>>())));
        nw.set_legend(ModelRc::new(VecModel::from(out.legend.iter().map(|g| MapLegendItem { glyph: g.glyph, state: i32::from(g.state), name: g.name.as_str().into() }).collect::<Vec<_>>())));
    });
    (timer, window)
}

/// Open a web link in the user's browser (news posts). Only http(s) addresses.
fn open_url(url: &str) {
    if url.starts_with("https://") || url.starts_with("http://") {
        open_folder(Path::new(url));
    }
}

/// The optional news: its settings, its worker (idle while news is off) and its own window. Returns what must stay
/// alive: the timer and the window.
fn wire_news(ui: &AppWindow, data: &Path, lang: Rc<RefCell<Lang>>, settings: Rc<RefCell<AppSettings>>) -> (Timer, Rc<RefCell<Option<NewsWindow>>>) {
    use std::sync::atomic::AtomicBool;
    const REFRESH: [u32; 4] = [60, 120, 300, 600];
    let config = std::sync::Arc::new(std::sync::Mutex::new(news::load(data)));
    let feed: std::sync::Arc<std::sync::Mutex<news::Feed>> = Default::default();
    let kick = std::sync::Arc::new(AtomicBool::new(true));
    news::spawn(config.clone(), feed.clone(), kick.clone());
    let window: Rc<RefCell<Option<NewsWindow>>> = Rc::new(RefCell::new(None));

    let show_config = |ui: &AppWindow, c: &news::Config| {
        ui.set_news_on(c.enabled);
        ui.set_news_refresh_idx(REFRESH.iter().position(|r| *r == c.refresh_s).unwrap_or(1) as i32);
        ui.set_news_boost(c.boost.clone().into());
        ui.set_news_mute(c.mute.clone().into());
        let rows: Vec<NewsSourceRow> = c.sources.iter().map(|s| NewsSourceRow { id: s.id.clone().into(), name: s.name.clone().into(), on: s.enabled }).collect();
        ui.set_news_sources(ModelRc::new(VecModel::from(rows)));
    };
    if let Ok(c) = config.lock() {
        show_config(ui, &c);
    }
    // every change in Settings: into the config, to the file, and a round at once
    let change = {
        let (config, kick, dir, weak) = (config.clone(), kick.clone(), data.to_path_buf(), ui.as_weak());
        Rc::new(move |f: &dyn Fn(&AppWindow, &mut news::Config)| {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(mut c) = config.lock() else { return };
            f(&ui, &mut c);
            news::save(&dir, &c);
            show_config(&ui, &c);
            kick.store(true, Ordering::Relaxed);
        })
    };
    let ch = change.clone();
    ui.on_news_apply(move || {
        ch(&|ui, c| {
            c.enabled = ui.get_news_on();
            c.refresh_s = REFRESH.get(ui.get_news_refresh_idx().max(0) as usize).copied().unwrap_or(120);
            c.boost = ui.get_news_boost().to_string();
            c.mute = ui.get_news_mute().to_string();
        })
    });
    let ch = change.clone();
    ui.on_news_source_toggled(move |id, on| {
        ch(&|_, c| {
            if let Some(s) = c.sources.iter_mut().find(|s| s.id == id.as_str()) {
                s.enabled = on;
            }
        })
    });
    let ch = change.clone();
    ui.on_news_source_remove(move |id| ch(&|_, c| c.sources.retain(|s| s.id != id.as_str())));
    let (ch, lg) = (change, lang.clone());
    ui.on_news_source_add(move || {
        let l = *lg.borrow();
        ch(&|ui, c| match news::source_from_input(&ui.get_news_add_text()) {
            Some(s) => {
                if !c.sources.iter().any(|x| x.id == s.id) {
                    c.sources.push(s);
                }
                ui.set_news_add_text(SharedString::default());
                ui.set_news_msg(SharedString::default());
            }
            None => ui.set_news_msg(tr(l, "news.bad_source").into()),
        })
    });

    let win_file = data.join("news-window.json");
    let placed = Rc::new(Cell::new(true));
    let (slot, kick_open, placed_open) = (window.clone(), kick.clone(), placed.clone());
    ui.on_open_news(move || {
        let mut w = slot.borrow_mut();
        if w.is_none() {
            let Ok(nw) = NewsWindow::new() else { return };
            let k = kick_open.clone();
            nw.on_refresh(move || k.store(true, Ordering::Relaxed));
            nw.on_open(|link| open_url(link.as_str()));
            *w = Some(nw);
        }
        if let Some(nw) = w.as_ref() {
            let _ = nw.show();
            nw.window().set_minimized(false);
            placed_open.set(false); // put it where it was, once it has a real window
        }
    });

    let weak = ui.as_weak();
    let slot = window.clone();
    let mut seen: (u64, i32, i64, Lang) = (u64::MAX, -1, -1, Lang::En);
    let mut last_saved = windowing::load_from(&win_file);
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
        let Some(ui) = weak.upgrade() else { return };
        let guard = slot.borrow();
        let Some(nw) = guard.as_ref() else { return };
        if !nw.window().is_visible() {
            return;
        }
        let l = *lang.borrow();
        // the window follows the main one: theme, direction, language
        nw.global::<Tokens>().set_appearance(i32::from(settings.borrow().appearance));
        nw.global::<Dir>().set_rtl(l.is_rtl());
        let mons = windowing::monitors(nw.window());
        if !placed.get() && !mons.is_empty() {
            placed.set(true);
            if let Some(p) = windowing::place(last_saved.as_ref(), "", &mons) {
                windowing::apply(nw.window(), &p);
            }
        } else if placed.get() && !nw.window().is_minimized() {
            if let Some(now) = windowing::capture(nw.window(), &mons) {
                if !mons.is_empty() && !now.fullscreen && !windowing::on_any(&mons, now.x, now.y, now.w) {
                    // its monitor is gone: back to one that exists
                    if let Some(p) = windowing::place(Some(&windowing::Saved { monitor: String::new(), ..now.clone() }), "", &mons) {
                        windowing::apply(nw.window(), &p);
                    }
                } else if last_saved.as_ref() != Some(&now) {
                    windowing::save_to(&win_file, &now);
                    last_saved = Some(now);
                }
            }
        }
        let (Ok(c), Ok(f)) = (config.lock(), feed.lock()) else { return };
        let now = unix_ms();
        let key = (f.rev, nw.get_tab(), now / 60_000, l);
        if key == seen && ui.get_news_on() {
            return;
        }
        seen = key;
        let on: Vec<&news::Source> = c.sources.iter().filter(|s| s.enabled).collect();
        let mut tabs = vec![SharedString::from(tr(l, "news.hot")), SharedString::from(tr(l, "news.all"))];
        tabs.extend(on.iter().map(|s| SharedString::from(s.name.as_str())));
        let tab = nw.get_tab().clamp(0, tabs.len() as i32 - 1);
        let tab_key = match tab {
            0 => "hot".to_string(),
            1 => "all".to_string(),
            i => on.get(i as usize - 2).map(|s| s.id.clone()).unwrap_or_else(|| "all".into()),
        };
        let rows: Vec<NewsRow> = news::select(&f.items, &tab_key, &c.boost, &c.mute, now)
            .into_iter()
            .map(|i| NewsRow { source: i.source_name.into(), age: news::age(now, i.published_ms).into(), text: i.text.chars().take(900).collect::<String>().into(), link: i.link.into() })
            .collect();
        let status = if !f.failed.is_empty() {
            tr(l, "news.failed").replace("{names}", &f.failed.join(", "))
        } else if f.last_ok_ms > 0 {
            tr(l, "news.status").replace("{n}", &f.items.len().to_string()).replace("{s}", &on.len().to_string()).replace("{t}", &clock_text(f.last_ok_ms))
        } else {
            String::new()
        };
        nw.set_t_title(tr(l, "news.title").into());
        nw.set_t_refresh(tr(l, "news.refresh_now").into());
        nw.set_t_empty(tr(l, "news.empty").into());
        nw.set_tabs(ModelRc::new(VecModel::from(tabs)));
        nw.set_tab(tab);
        nw.set_status(status.into());
        nw.set_rows(ModelRc::new(VecModel::from(rows)));
    });
    (timer, window)
}

/// "14:05": a time of day, local.
fn clock_text(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string()).unwrap_or_default()
}

/// Startup, the daily self-test, the rules file and the shift log (Settings). One 20 s timer for the self-test.
fn wire_ops(ui: &AppWindow, settings: Rc<RefCell<AppSettings>>, lang: Rc<RefCell<Lang>>, rules: Rc<rules_ctl::RulesCtl>, data: PathBuf, running: bool) -> Timer {
    const HOURS: [i8; 7] = [6, 7, 8, 9, 12, 18, 20];
    {
        let s = settings.borrow();
        ui.set_set_autostart(s.autostart);
        ui.set_set_start_min(s.start_minimized);
        ui.set_selftest_idx(HOURS.iter().position(|h| *h == s.self_test_hour).map(|i| i as i32 + 1).unwrap_or(0));
    }
    let (weak, st, dir) = (ui.as_weak(), settings.clone(), data.clone());
    ui.on_set_startup(move || {
        let Some(ui) = weak.upgrade() else { return };
        let mut s = st.borrow_mut();
        s.autostart = ui.get_set_autostart();
        s.start_minimized = ui.get_set_start_min();
        save_settings(&dir, &s);
        if let Err(e) = ops::set_autostart(s.autostart, s.start_minimized) {
            ui.set_rulesfile_msg(e.into());
        }
    });
    // Keep screen awake: the saved choice is applied at start, and every change is saved and applied at once.
    {
        let on = settings.borrow().keep_awake;
        ui.set_set_keep_awake(on);
        if on {
            let note = awake_note(awake::set(true), *lang.borrow());
            ui.set_keep_awake_status(note.into());
        }
    }
    let (weak, st, dir, lg) = (ui.as_weak(), settings.clone(), data.clone(), lang.clone());
    ui.on_set_keep_awake_toggled(move || {
        let Some(ui) = weak.upgrade() else { return };
        let on = ui.get_set_keep_awake();
        {
            let mut s = st.borrow_mut();
            s.keep_awake = on;
            save_settings(&dir, &s);
        }
        let note = awake_note(awake::set(on), *lg.borrow());
        ui.set_keep_awake_status(note.into());
    });
    let (st, dir) = (settings.clone(), data.clone());
    ui.on_set_selftest(move |i| {
        let mut s = st.borrow_mut();
        s.self_test_hour = if i <= 0 { -1 } else { HOURS.get(i as usize - 1).copied().unwrap_or(-1) };
        save_settings(&dir, &s);
    });
    let (weak, ctl, dir, lg) = (ui.as_weak(), rules.clone(), data.clone(), lang.clone());
    ui.on_export_rules(move || {
        let Some(ui) = weak.upgrade() else { return };
        let stamp = chrono::Local::now().format("%Y-%m-%d-%H%M").to_string();
        let said = match ops::export_rules(&dir, &ctl.saved_rules(), &stamp) {
            Ok(path) => {
                open_folder(&ops::transfer_dir(&dir));
                tr(*lg.borrow(), "rulesfile.exported").replace("{file}", &path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
            }
            Err(e) => e.to_string(),
        };
        ui.set_rulesfile_msg(said.into());
    });
    let ctl_test = rules.clone();
    let (weak, ctl, dir, lg) = (ui.as_weak(), rules, data.clone(), lang.clone());
    ui.on_import_rules(move || {
        let Some(ui) = weak.upgrade() else { return };
        let l = *lg.borrow();
        let _ = std::fs::create_dir_all(ops::transfer_dir(&dir));
        let said = match ops::newest_import(&dir) {
            None => {
                open_folder(&ops::transfer_dir(&dir));
                tr(l, "rulesfile.none")
            }
            Some(path) => {
                let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                match std::fs::read(&path).map_err(|e| e.to_string()).and_then(|b| ops::read_rules_file(&b)) {
                    Ok(list) => {
                        let n = list.len();
                        ctl.replace_all(list);
                        tr(l, "rulesfile.imported").replace("{n}", &n.to_string()).replace("{file}", &name)
                    }
                    Err(_) => tr(l, "rulesfile.bad").replace("{file}", &name),
                }
            }
        };
        ui.set_rulesfile_msg(said.into());
    });
    let dir = data.clone();
    ui.on_open_shift_log(move || {
        let logs = dir.join("logs");
        let _ = std::fs::create_dir_all(&logs);
        open_folder(&logs);
    });

    // the self-test: asked for by the button, or due at its hour. The sound device is probed on its own thread.
    let ask = Rc::new(Cell::new(false));
    let ask_btn = ask.clone();
    ui.on_run_selftest(move || ask_btn.set(true));
    let probe: std::sync::Arc<std::sync::Mutex<Option<bool>>> = Default::default();
    let mut probing = false;
    let mut last_day: i64 = -1;
    let mut shown: Option<(Lang, bool)> = None;
    let weak = ui.as_weak();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
        let Some(ui) = weak.upgrade() else { return };
        let l = *lang.borrow();
        if shown.is_none_or(|(sl, _)| sl != l) {
            let mut v = vec![SharedString::from(tr(l, "selftest.off"))];
            v.extend(ui.get_selftest_hours().iter());
            ui.set_selftest_options(ModelRc::new(VecModel::from(v)));
            shown = Some((l, true));
        }
        if !running {
            return;
        }
        let local = chrono::Local::now();
        let today = (local.timestamp() + i64::from(local.offset().local_minus_utc())).div_euclid(86_400);
        let hour = { use chrono::Timelike; local.hour() };
        if !probing && (ask.get() || ops::self_test_due(settings.borrow().self_test_hour, hour, today, last_day)) {
            ask.set(false);
            last_day = today;
            probing = true;
            let slot = probe.clone();
            std::thread::spawn(move || {
                let ok = audio::device_available();
                if let Ok(mut s) = slot.lock() {
                    *s = Some(ok);
                }
            });
        }
        let device = probe.lock().ok().and_then(|mut s| s.take());
        if let (true, Some(sound_device)) = (probing, device) {
            probing = false;
            let s = settings.borrow();
            let heard = net::LAST_HEARD_MS.load(Ordering::Relaxed);
            let test = ops::SelfTest {
                feed_connected: ui.get_conn() == 0,
                feed_heard: heard > 0 && unix_ms() - heard < 60_000,
                sound_device,
                sound_file: sound_file(&s.alert_sound).is_some(),
                rules_on: ctl_test.saved_rules().iter().filter(|r| r.enabled).count(),
                muted: s.muted,
            };
            let line = test.line(l, &local.format("%H:%M").to_string());
            ui.set_selftest_line(line.clone().into());
            ui.set_selftest_warn(if test.problems(l).is_empty() { SharedString::default() } else { line.clone().into() });
            let _ = std::fs::create_dir_all(data.join("logs"));
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(data.join("logs").join("selftest.log")) {
                use std::io::Write;
                let _ = writeln!(f, "{} {}", local.format("%Y-%m-%d"), line);
            }
        }
    });
    timer
}

/// How long the feed may be down before the window says so in the red strip (and sounds), and how often it sounds again.
const FEED_DOWN_WARN_MS: i64 = 60_000;
const FEED_DOWN_REPEAT_MS: i64 = 5 * 60_000;
/// Connected, but nothing heard for this long (a ping went unanswered): the header says so.
const FEED_QUIET_MS: i64 = 25_000;

/// What the header and the strip say about the feed. `down_ms`: how long it has not been connected (0 = connected);
/// `quiet_ms`: how long since anything arrived. Returns (the strip's text or "", the header label or "" for the usual one).
fn feed_words(lang: Lang, down_ms: i64, quiet_ms: i64) -> (String, String) {
    if down_ms >= FEED_DOWN_WARN_MS {
        let t = if down_ms < 120_000 { tr(lang, "health.sec").replace("{n}", &(down_ms / 1000).to_string()) } else { tr(lang, "health.min").replace("{n}", &(down_ms / 60_000).to_string()) };
        return (tr(lang, "health.feed_down").replace("{t}", &t), String::new());
    }
    if down_ms == 0 && quiet_ms >= FEED_QUIET_MS {
        return (String::new(), tr(lang, "health.feed_quiet").replace("{s}", &(quiet_ms / 1000).to_string()));
    }
    (String::new(), String::new())
}

/// The feed watch (the red strip and its sound), the timed mute, and the test sound. One 1 s timer.
fn wire_health(
    ui: &AppWindow,
    settings: Rc<RefCell<AppSettings>>,
    lang: Rc<RefCell<Lang>>,
    audio: Option<std::sync::mpsc::Sender<audio::AudioCmd>>,
    cmd: Option<std::sync::mpsc::Sender<Cmd>>,
    data: PathBuf,
    running: bool,
) -> Timer {
    let (st, tx) = (settings.clone(), audio.clone());
    let weak = ui.as_weak();
    ui.on_test_sound(move || {
        // the alert sound at its own volume, also while muted: this is the check that the speakers work
        let s = st.borrow();
        let steps = vec![warroom_core::SoundPlay { sound_id: s.alert_sound.clone(), repeat: 1, pause_s: 0 }];
        let said = play_preview(tx.as_ref(), steps, s.alert_volume * s.master_volume);
        if let Some(ui) = weak.upgrade() {
            ui.set_sound_status(said.into());
        }
    });
    let (st, weak, cmd_mute, dir) = (settings.clone(), ui.as_weak(), cmd.clone(), data.clone());
    let audio_stop_mute = audio.clone();
    ui.on_mute_for(move |minutes| {
        let mut s = st.borrow_mut();
        s.muted = true;
        s.mute_until_ms = if minutes > 0 { unix_ms() + i64::from(minutes) * 60_000 } else { 0 };
        if let Some(tx) = &audio_stop_mute {
            let _ = tx.send(audio::AudioCmd::Stop);
        }
        if let Some(ui) = weak.upgrade() {
            ui.set_muted(true);
            ui.set_set_muted(true);
        }
        save_settings(&dir, &s);
        if let Some(tx) = &cmd_mute {
            let _ = tx.send(Cmd::Settings(s.engine()));
        }
    });
    // the Earlier fold and the legend are remembered
    ui.set_earlier_open(settings.borrow().earlier_open);
    ui.set_legend_on(settings.borrow().legend);
    let weak = ui.as_weak();
    let mut down_since: Option<i64> = None;
    let mut next_sound: i64 = 0;
    let started = unix_ms();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
        let Some(ui) = weak.upgrade() else { return };
        let now = unix_ms();
        let l = *lang.borrow();
        {
            let (earlier, legend) = (ui.get_earlier_open(), ui.get_legend_on());
            let mut s = settings.borrow_mut();
            if s.earlier_open != earlier || s.legend != legend {
                s.earlier_open = earlier;
                s.legend = legend;
                save_settings(&data, &s);
            }
        }
        // ---- a timed mute ends by itself
        let (muted, until) = {
            let s = settings.borrow();
            (s.muted, s.mute_until_ms)
        };
        if muted && until > 0 {
            if now >= until {
                ui.invoke_toggle_mute();
                ui.set_mute_label(SharedString::default());
            } else {
                let left = (until - now + 59_999) / 60_000;
                let text = tr(l, "status.muted_for").replace("{n}", &left.to_string());
                if ui.get_mute_label() != text.as_str() {
                    ui.set_mute_label(text.into());
                }
            }
        } else if !ui.get_mute_label().is_empty() {
            ui.set_mute_label(SharedString::default());
        }
        // ---- the feed
        if !running {
            return;
        }
        let connected = ui.get_conn() == 0;
        if connected {
            down_since = None;
            next_sound = 0;
        } else if down_since.is_none() {
            down_since = Some(now);
        }
        let down_ms = down_since.map_or(0, |t| (now - t).max(1));
        let heard = net::LAST_HEARD_MS.load(Ordering::Relaxed);
        let quiet_ms = if heard > 0 { now - heard } else { now - started };
        let (strip, label) = feed_words(l, down_ms, quiet_ms);
        if ui.get_feed_warn() != strip.as_str() {
            ui.set_feed_warn(strip.clone().into());
        }
        if !label.is_empty() && ui.get_conn_label() != label.as_str() {
            ui.set_conn_label(label.into());
        } else if label.is_empty() && connected {
            let expected = connected_label(l, net::active_source());
            if ui.get_conn_label() != expected.as_str() {
                ui.set_conn_label(expected.into());
            }
        }
        // a sound when the strip first shows, and again every few minutes while it stays (not while muted)
        if !strip.is_empty() && now >= next_sound {
            next_sound = now + FEED_DOWN_REPEAT_MS;
            let s = settings.borrow();
            if !s.muted {
                if let Some(tx) = &audio {
                    let steps = vec![warroom_core::SoundPlay { sound_id: "warning".into(), repeat: 2, pause_s: 0 }];
                    let _ = tx.send(audio::AudioCmd::Preview { steps, volume: (s.baseline_volume.max(0.5) * s.master_volume).clamp(0.0, 1.0) });
                }
            }
        }
    });
    timer
}

/// The window's place on the monitors: restored at start, remembered while running, rescued when its monitor goes,
/// the Displays settings, wall mode, and the "show yourself" request of a second start. One 1 s timer.
fn wire_window(ui: &AppWindow, data: &Path, settings: Rc<RefCell<AppSettings>>, lang: Rc<RefCell<Lang>>) -> Timer {
    // what wall mode replaced, to go back to
    let before_wall: Rc<RefCell<Option<windowing::Saved>>> = Rc::new(RefCell::new(None));

    let (weak, st, dir) = (ui.as_weak(), settings.clone(), data.to_path_buf());
    ui.on_set_open_monitor(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        let mons = windowing::monitors(ui.window());
        let name = if i <= 0 { String::new() } else { mons.get(i as usize - 1).map(|m| m.name.clone()).unwrap_or_default() };
        st.borrow_mut().open_monitor = name.clone();
        save_settings(&dir, &st.borrow());
        // move there now, so the choice is seen at once
        if !name.is_empty() && !ui.get_wall_mode() {
            let now = windowing::capture(ui.window(), &mons);
            if let Some(p) = windowing::place(now.as_ref(), &name, &mons) {
                windowing::apply(ui.window(), &p);
            }
        }
    });
    let (weak, st, dir) = (ui.as_weak(), settings.clone(), data.to_path_buf());
    ui.on_set_wall_monitor(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        let mons = windowing::monitors(ui.window());
        let name = if i <= 0 { String::new() } else { mons.get(i as usize - 1).map(|m| m.name.clone()).unwrap_or_default() };
        st.borrow_mut().wall_monitor = name.clone();
        save_settings(&dir, &st.borrow());
        if ui.get_wall_mode() {
            windowing::fullscreen_on(ui.window(), &name, true, &mons);
        }
    });
    let (weak, st, before) = (ui.as_weak(), settings.clone(), before_wall.clone());
    ui.on_toggle_wall(move || {
        let Some(ui) = weak.upgrade() else { return };
        let mons = windowing::monitors(ui.window());
        if ui.get_wall_mode() {
            ui.set_wall_mode(false);
            windowing::fullscreen_on(ui.window(), "", false, &mons);
            if let Some(p) = windowing::place(before.borrow_mut().take().as_ref(), "", &mons) {
                windowing::apply(ui.window(), &p);
            }
        } else {
            *before.borrow_mut() = windowing::capture(ui.window(), &mons);
            ui.set_page(0);
            ui.set_wall_mode(true);
            windowing::fullscreen_on(ui.window(), &st.borrow().wall_monitor, true, &mons);
        }
    });

    let (weak, st, dir) = (ui.as_weak(), settings, data.to_path_buf());
    let mut shown_mons: Option<(Vec<windowing::Mon>, Lang)> = None;
    let mut last_saved = windowing::load(data);
    let mut placed = false;
    let mut tray_lang: Option<Lang> = None;
    let start_min = settings_start_min(&st);
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
        let Some(ui) = weak.upgrade() else { return };
        if !placed {
            // the first tick with a real window: put it where it was (or on the chosen monitor), minimized if asked
            let mons = windowing::monitors(ui.window());
            if mons.is_empty() {
                return;
            }
            placed = true;
            if let Some(p) = windowing::place(last_saved.as_ref(), &st.borrow().open_monitor, &mons) {
                windowing::apply(ui.window(), &p);
            }
            if start_min {
                ui.window().set_minimized(true);
            }
            return;
        }
        if INSTANCE.with(|c| c.get().and_then(|s| s.borrow().as_ref().map(|i| i.show_requested())).unwrap_or(false)) {
            ui.window().set_minimized(false);
            focus::raise(ui.window());
        }
        // the tray icon (Windows): its words follow the language, its menu the mute state, and what it asks is done
        let tl = *lang.borrow();
        if tray_lang != Some(tl) {
            tray_lang = Some(tl);
            tray::install(&tr(tl, "tray.show"), &tr(tl, "status.mute"), &tr(tl, "tray.unmute"), &tr(tl, "settings.quit"), &tr(tl, "tray.tip"));
        }
        tray::set_muted(st.borrow().muted);
        match tray::take() {
            Some(tray::Ask::Show) => {
                ui.window().set_minimized(false);
                focus::raise(ui.window());
            }
            Some(tray::Ask::ToggleMute) => {
                if ui.get_muted() {
                    ui.invoke_toggle_mute();
                } else {
                    ui.invoke_mute_for(0);
                }
            }
            Some(tray::Ask::Quit) => ui.invoke_quit(),
            None => {}
        }
        let mons = windowing::monitors(ui.window());
        let l = *lang.borrow();
        // the monitor lists in Settings follow what is plugged in
        if shown_mons.as_ref().is_none_or(|(m, sl)| *m != mons || *sl != l) {
            let names: Vec<SharedString> = mons.iter().enumerate().map(|(i, m)| windowing::label(i, m).into()).collect();
            let with = |first: &str| -> ModelRc<SharedString> {
                let mut v = vec![SharedString::from(tr(l, first))];
                v.extend(names.iter().cloned());
                ModelRc::new(VecModel::from(v))
            };
            ui.set_open_options(with("settings.open_last"));
            ui.set_wall_options(with("settings.wall_here"));
            ui.set_monitor_names(ModelRc::new(VecModel::from(names)));
            let idx = |name: &str| mons.iter().position(|m| !name.is_empty() && m.name == name).map(|i| i as i32 + 1).unwrap_or(0);
            ui.set_open_monitor_idx(idx(&st.borrow().open_monitor));
            ui.set_wall_monitor_idx(idx(&st.borrow().wall_monitor));
            shown_mons = Some((mons.clone(), l));
        }
        if ui.get_wall_mode() || ui.window().is_minimized() {
            return;
        }
        let Some(now) = windowing::capture(ui.window(), &mons) else { return };
        // its monitor is gone and it is on none now: back to one that exists
        if !mons.is_empty() && !now.fullscreen && !windowing::on_any(&mons, now.x, now.y, now.w) {
            let lost = windowing::Saved { monitor: String::new(), ..now.clone() };
            if let Some(p) = windowing::place(Some(&lost), "", &mons) {
                windowing::apply(ui.window(), &p);
            }
            return;
        }
        if last_saved.as_ref() != Some(&now) {
            windowing::save(&dir, &now);
            last_saved = Some(now);
        }
    });
    timer
}

/// The clusters of a marks layout (box, places) and the camera it was laid out for.
type ClusterHits = (Vec<(marks::Rect, Vec<i64>)>, Camera);

/// Whether this start opens minimized: the setting, or `--minimized` (what starting with the computer passes).
fn settings_start_min(settings: &Rc<RefCell<AppSettings>>) -> bool {
    settings.borrow().start_minimized || std::env::args().any(|a| a == "--minimized")
}

/// Area names for the language they were built in.
type AreaNamesFor = (Option<Lang>, std::collections::HashMap<i64, String>, Vec<baselabels::CatalogName>);

fn mark_row(m: &marks::Mark) -> MapMark {
    MapMark {
        kind: match m.kind {
            marks::Kind::Label => 0,
            marks::Kind::Badge => 1,
            marks::Kind::Pill => 2,
        },
        x: m.rect.x,
        y: m.rect.y,
        w: m.rect.w,
        h: m.rect.h,
        ax: m.anchor[0],
        ay: m.anchor[1],
        shown: true,
        text: m.text.as_str().into(),
        style: i32::from(m.style),
        glyph: m.glyph,
        state: i32::from(m.state),
    }
}

/// The board's places as the map marks need them: state by the clock, the name in the UI language.
fn mark_places(active: &[warroom_core::ActiveCity], now: i64, lang: Lang) -> Vec<marks::Place> {
    active
        .iter()
        .map(|c| marks::Place {
            id: c.city_id,
            area: c.area,
            state: c.state(now) as u8,
            drill: c.is_drill,
            glyph: sidebar::glyph_kind(c.threat),
            threat_name: tr(lang, c.threat.i18n_key()),
            matched: c.matched,
            name: if lang == Lang::He { c.he.clone() } else { c.en.clone() },
        })
        .collect()
}

fn map_scale(ui: &AppWindow) -> f32 {
    ui.window().scale_factor().clamp(1.0, 1.5)
}

thread_local! {
    /// The logical size of the raster on screen: the box plus the overscan margin it was painted with.
    static SHOWN_DIM: Cell<(f32, f32)> = const { Cell::new((0.0, 0.0)) };
}

/// The raster's size in bitmap px: the map box plus a 15 % margin on every side, within the worker's limit.
fn raster_dims(mw: f32, mh: f32, scale: f32) -> (u32, u32) {
    const LIMIT: f32 = map::RASTER_LIMIT as f32;
    let grow = |len: f32| {
        let m = (len * 0.15).min(((LIMIT / scale - len) / 2.0).max(0.0));
        ((len + 2.0 * m) * scale).round().clamp(32.0, LIMIT) as u32
    };
    (grow(mw), grow(mh))
}

/// The transform that takes a picture made for camera `base` to camera `live`, in logical px of a box `w` x `h`:
/// a point p goes to `p * mag + (ox, oy)`. The zoom is a power of two, so the Mercator move is exactly this.
fn cam_transform(live: &Camera, base: &Camera, scale: f32, w: f32, h: f32) -> (f32, f32, f32) {
    let mag = 2f64.powf(live.zoom - base.zoom);
    let (sx, sy) = map::project(base.lat, base.lng, base.zoom);
    let (lx, ly) = map::project(live.lat, live.lng, base.zoom);
    let s = f64::from(scale.max(1.0));
    let dx = (sx - lx) / s;
    let dy = (sy - ly) / s;
    let (w, h) = (f64::from(w), f64::from(h));
    (mag as f32, (w * 0.5 * (1.0 - mag) + dx * mag) as f32, (h * 0.5 * (1.0 - mag) + dy * mag) as f32)
}

/// Move the shown raster to the live camera.
fn follow_map(ui: &AppWindow, live: &Camera, shown: &Camera, scale: f32) {
    let (w, h) = (ui.get_map_w(), ui.get_map_h());
    let (mag, ox, oy) = cam_transform(live, shown, scale, w, h);
    let (iw, ih) = SHOWN_DIM.with(|d| d.get());
    let (iw, ih) = if iw > 0.0 { (iw, ih) } else { (w, h) };
    // the raster is `iw` x `ih` (larger than the box), centred on the camera it was painted for
    ui.set_map_iw(iw * mag);
    ui.set_map_ih(ih * mag);
    ui.set_map_ix(ox - (iw - w) * 0.5 * mag);
    ui.set_map_iy(oy - (ih - h) * 0.5 * mag);
}

/// Put a layout's marks into the model: each keeps its slot by name, names that left fade out in place.
fn sync_marks(model: &VecModel<MapMark>, rows: &mut Vec<MapMark>, slots: &mut markslots::Slots, marks: &[marks::Mark], now: i64, _calm: bool) {
    let wanted: Vec<String> = marks.iter().map(|m| m.key.clone()).collect();
    let plan = slots.assign(&wanted, now);
    while rows.len() < slots.len() {
        let hidden = MapMark { shown: false, ..Default::default() };
        rows.push(hidden.clone());
        model.push(hidden);
    }
    for (m, slot) in marks.iter().zip(&plan.slot_of) {
        let row = mark_row(m);
        if rows[*slot] != row {
            rows[*slot] = row.clone();
            slint::Model::set_row_data(model, *slot, row);
        }
    }
    for slot in plan.dropped {
        if rows[slot].shown {
            rows[slot].shown = false;
            slint::Model::set_row_data(model, slot, rows[slot].clone());
        }
    }
}

fn aim_map(
    ui: &AppWindow,
    view: Option<&std::sync::Arc<std::sync::Mutex<runtime::ViewState>>>,
    polys: &PolygonSet,
    camera: &RefCell<Camera>,
    fly: &RefCell<Option<Fly>>,
    shown: &Camera,
    scale: f32,
    kind: &str,
) {
    let now = unix_ms();
    let (spots, nationwide, card_due) = view
        .and_then(|view| view.lock().ok())
        .map(|state| {
            let spots = state
                .active
                .iter()
                .map(|city| (city.city_id, city.lat, city.lng))
                .collect::<Vec<_>>();
            (spots, state.nationwide.is_some(), !state.popups.is_empty())
        })
        .unwrap_or_else(|| (Vec::new(), false, false));
    let pixels = map_scale(ui) as f64;
    let width = f64::from(ui.get_map_w().max(32.0)) * pixels;
    let height = f64::from(ui.get_map_h().max(32.0)) * pixels;
    let to = target_for(kind, polys, &spots, nationwide, width, height, pixels, card_obstruction(ui, card_due));
    let from = camera.borrow().clone();
    if ui.global::<Tokens>().get_reduce_motion() {
        *camera.borrow_mut() = to;
        *fly.borrow_mut() = None;
    } else {
        begin_fly(fly, &from, to, now);
        if let Some(step) = fly.borrow().as_ref().map(|flight| flight.sample(now)) {
            *camera.borrow_mut() = step;
        }
    }
    follow_map(ui, &camera.borrow(), shown, scale);
}

/// Last time the operator panned or zoomed the map by hand (unix ms).
static USER_MAP_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
/// A new event frames the map unless the operator moved it by hand within this window.
const USER_HOLD_MS: i64 = 30_000;

fn touch_map() {
    USER_MAP_MS.store(unix_ms(), std::sync::atomic::Ordering::Relaxed);
}

fn clear_map_hold() {
    USER_MAP_MS.store(0, std::sync::atomic::Ordering::Relaxed);
}

fn user_moved_recently(now: i64) -> bool {
    now - USER_MAP_MS.load(std::sync::atomic::Ordering::Relaxed) < USER_HOLD_MS
}

/// The alert card's rectangle plus a 16 px margin, in logical map px (left, top, right, bottom).
/// `card_due` is true while a card is open or about to open for the current alerts; with no
/// card there is nothing in the way and the whole map is free.
fn card_obstruction(ui: &AppWindow, card_due: bool) -> Option<map::Region> {
    if !(card_due || ui.get_popup_open()) {
        return None;
    }
    let map_w = f64::from(ui.get_map_w());
    let card_w = f64::from(ui.get_card_w());
    let left = (map_w - card_w) / 2.0 - 16.0;
    Some((left, 0.0, left + card_w + 32.0, f64::from(ui.get_card_bottom()) + 16.0))
}

fn begin_fly(slot: &RefCell<Option<Fly>>, from: &Camera, to: Camera, now_ms: i64) {
    if (from.lat - to.lat).abs() < 1e-4
        && (from.lng - to.lng).abs() < 1e-4
        && (from.zoom - to.zoom).abs() < 0.05
    {
        *slot.borrow_mut() = None;
        return;
    }
    *slot.borrow_mut() = Some(Fly::start(from, to, now_ms));
}

/// One place as the map paints it: its state, and the animation steps that are due. All three
/// animations (upgrade cross-fade 400 ms, the ring 700 ms, the hover pulse 240 ms) are off when
/// `still` (flood guard or reduced motion) or `calm` (reduced motion) is set; the place then
/// shows its final state at once.
fn map_city(c: &warroom_core::ActiveCity, now: i64, still: bool, hover: i32, hover_t: f32) -> MapCity {
    let state = c.state(now) as u8;
    let (mut upgrade, mut ring) = (1.0f32, -1.0f32);
    if state == 0 && !still {
        if let Some(t) = c.upgraded_at_ms {
            let dt = (now - t).max(0) as f32;
            upgrade = (dt / 400.0).min(1.0);
            if dt < 700.0 {
                ring = dt / 700.0;
            }
        }
    }
    let pulse = if c.city_id == i64::from(hover) && (0.0..1.0).contains(&hover_t) { hover_t } else { -1.0 };
    MapCity { id: c.city_id, state, upgrade, ring, pulse, drill: c.is_drill }
}

/// Every place the board holds, as the map paints it. The map draws exactly these and nothing
/// else (no history markers): an empty board is an empty map.
fn map_cities(active: &[warroom_core::ActiveCity], now: i64, still: bool, hover: i32, hover_t: f32) -> Vec<MapCity> {
    active.iter().map(|c| map_city(c, now, still, hover, hover_t)).collect()
}

/// What the map timer last read from the board: the spots and ids only change with the board's
/// generation, the aged flags with the clock (tracked by `city_hash`).
#[derive(Default)]
struct MapCache {
    rev: u64,
    places: Vec<marks::Place>,
    spots: Vec<(i64, f64, f64)>,
    ids_hash: u64,
    cities: Vec<MapCity>,
    city_hash: u64,
}

/// Framing the live alerts (Flutter `_refit`): padding in logical px, and the zoom range. 13 caps a single small place.
const ALERT_PAD: f64 = 64.0;
const ALERT_MIN_ZOOM: f64 = 7.0;
const ALERT_MAX_ZOOM: f64 = 13.0;

fn target_for(
    kind: &str,
    polys: &PolygonSet,
    spots: &[(i64, f64, f64)],
    nationwide: bool,
    width: f64,
    height: f64,
    scale: f64,
    card: Option<map::Region>,
) -> Camera {
    let pad = |px: f64| px * scale;
    let free = card.map(|(l, t, r, b)| map::free_region(width, height, Some((l * scale, t * scale, r * scale, b * scale))));
    match kind {
        // the home view is tight on Israel's box, 48 px of padding, Eilat on the bottom edge of it.
        "home" | "country" => frame_points(country_corners(), width, height, pad(48.0), free, map::MIN_ZOOM, 13.0),
        "*" => {
            let mut pts = Vec::new();
            if nationwide {
                pts.extend_from_slice(country_corners());
            }
            for (id, lat, lng) in spots {
                if let Some(ring) = polys.ring(*id) {
                    pts.extend_from_slice(ring);
                } else {
                    pts.push((*lat, *lng));
                }
            }
            if pts.is_empty() || nationwide {
                // Nothing alerted: the home view, not wherever the camera happens to sit. Nationwide: the country is
                // the frame, the same view as home.
                return frame_points(country_corners(), width, height, pad(48.0), free, map::MIN_ZOOM, 13.0);
            }
            // Refit: the union of every live place (outline, or the point of a place
            // drawn as a dot) with 64 px of padding, zoom 7 to 13. Zoom 7 is never wider than the country view, so in a
            // small window a spread from Metula to Eilat still all fits rather than being cut at zoom 7.
            let home = frame_points(country_corners(), width, height, pad(48.0), free, map::MIN_ZOOM, 13.0);
            frame_points(&pts, width, height, pad(ALERT_PAD), free, ALERT_MIN_ZOOM.min(home.zoom), ALERT_MAX_ZOOM)
        }
        other => {
            // One city id, or several joined with commas (a whole feed alert).
            let ids: Vec<i64> = other.split(',').filter_map(|part| part.trim().parse().ok()).collect();
            if ids.is_empty() {
                return Camera::default();
            }
            let mut pts = Vec::new();
            for id in ids {
                if let Some(ring) = polys.ring(id) {
                    pts.extend_from_slice(ring);
                } else if let Some((_, lat, lng)) = spots.iter().find(|(cid, _, _)| *cid == id) {
                    pts.push((*lat, *lng));
                }
            }
            frame_points(&pts, width, height, pad(48.0), free, map::min_zoom(width, height, scale), 13.5)
        }
    }
}

fn wire(
    ui: &AppWindow,
    cmd: Option<std::sync::mpsc::Sender<Cmd>>,
    audio: Option<std::sync::mpsc::Sender<audio::AudioCmd>>,
    source_order: Option<Arc<std::sync::atomic::AtomicU8>>,
    settings: Rc<RefCell<AppSettings>>,
    lang: Rc<RefCell<Lang>>,
    rules_ctl: Rc<rules_ctl::RulesCtl>,
    cities: CityIndex,
    data: PathBuf,
) {
    let ui_ack = ui.as_weak();
    let cmd_ack = cmd.clone();
    ui.on_ack(move || {
        let Some(ui) = ui_ack.upgrade() else { return };
        let id = ui.get_popup_id().to_string();
        if let Some(tx) = &cmd_ack {
            let _ = tx.send(Cmd::Ack(id));
        }
    });
    let cmd_mute = cmd.clone();
    let settings_mute = settings.clone();
    let ui_mute = ui.as_weak();
    let audio_mute = audio.clone();
    ui.on_toggle_mute(move || {
        let mut s = settings_mute.borrow_mut();
        s.muted = !s.muted;
        s.mute_until_ms = 0; // a plain mute (or turning the sound back on) has no timer
        s.sanitize();
        if s.muted {
            // muting also stops what is sounding now (a repeating sound above all)
            if let Some(tx) = &audio_mute {
                let _ = tx.send(audio::AudioCmd::Stop);
            }
        }
        if let Some(ui) = ui_mute.upgrade() {
            ui.set_muted(s.muted);
            ui.set_set_muted(s.muted);
        }
        save_settings(&data_dir_of(&settings_mute), &s);
        if let Some(tx) = &cmd_mute {
            let _ = tx.send(Cmd::Settings(s.engine()));
        }
    });
    let audio_stop = audio.clone();
    ui.on_stop_sound(move || {
        if let Some(tx) = &audio_stop {
            let _ = tx.send(audio::AudioCmd::Stop);
        }
    });
    let cmd_export = cmd.clone();
    let data_export = data.clone();
    ui.on_export_csv(move || {
        if let Some(tx) = &cmd_export {
            let _ = tx.send(Cmd::Export(data_export.join("history.csv")));
        }
    });
    let ui_add = ui.as_weak();
    ui.on_add_city(move |id| {
        let Some(ui) = ui_add.upgrade() else { return };
        let mut places = current_places(&ui);
        if places.add_city(id.as_str()) {
            show_places(&ui, &places);
        } else {
            ui.set_rule_search(SharedString::default());
        }
    });
    let ui_remove = ui.as_weak();
    ui.on_remove_city(move |id| {
        let Some(ui) = ui_remove.upgrade() else { return };
        ui.set_rule_cities(places::remove_from_list(&ui.get_rule_cities(), id.as_str()).into());
    });
    let ui_add_area = ui.as_weak();
    ui.on_add_area(move |code| {
        let Some(ui) = ui_add_area.upgrade() else { return };
        let mut places = current_places(&ui);
        if places.add_area(code.as_str()) {
            show_places(&ui, &places);
        } else {
            ui.set_area_search(SharedString::default());
        }
    });
    let ui_remove_area = ui.as_weak();
    ui.on_remove_area(move |code| {
        let Some(ui) = ui_remove_area.upgrade() else { return };
        ui.set_rule_areas(places::remove_from_list(&ui.get_rule_areas(), code.as_str()).into());
    });
    let ui_places = ui.as_weak();
    ui.on_use_places(move |mode| {
        let Some(ui) = ui_places.upgrade() else { return };
        let mut places = current_places(&ui);
        if mode == 2 {
            // Everywhere: the other two lists are kept until Save, so switching back loses nothing.
            ui.set_place_mode(2);
            return;
        }
        places.switch_to(mode == 1);
        show_places(&ui, &places);
    });
    ui.on_search_changed(move |_| {});
    let settings_sound = settings.clone();
    let lang_sound = lang.clone();
    let cmd_sound = cmd.clone();
    let audio_preview = audio.clone();
    let data_sound = data.clone();
    let ui_sound = ui.as_weak();
    ui.on_set_sound(move |role, idx| {
        let Some(ui) = ui_sound.upgrade() else { return };
        let entry = if role == 2 { pickers::clear_entry(idx) } else { pickers::settings_entry(idx) };
        if entry == Some(pickers::Entry::Add) {
            if let Some(sound) = add_sound_flow(&ui, &data_sound, AddTarget::Settings(role), *lang_sound.borrow(), &settings_sound) {
                let mut s = settings_sound.borrow_mut();
                match role {
                    0 => s.alert_sound = sound.id.clone(),
                    1 => s.baseline_sound = sound.id.clone(),
                    _ => s.all_clear_sound = sound.id.clone(),
                }
                save_settings(&data_sound, &s);
                if let Some(tx) = &cmd_sound {
                    let _ = tx.send(Cmd::Settings(s.engine()));
                }
            }
            show_sounds(&ui, &settings_sound.borrow(), *lang_sound.borrow());
            refresh_my_sounds(&ui, &data_sound, *lang_sound.borrow());
            return;
        }
        let id = match entry {
            Some(pickers::Entry::Sound(id)) => Some(id),
            _ => None,
        };
        let Some(id) = id else { return };
        let mut s = settings_sound.borrow_mut();
        pull_volumes(&ui, &mut s);
        match role {
            0 => s.alert_sound = id,
            1 => s.baseline_sound = id,
            _ => s.all_clear_sound = id,
        }
        s.sanitize();
        show_sounds(&ui, &s, *lang_sound.borrow());
        save_settings(&data_sound, &s);
        if let Some(tx) = &cmd_sound {
            let _ = tx.send(Cmd::Settings(s.engine()));
        }
    });
    let settings_hear = settings.clone();
    let audio_hear = audio_preview.clone();
    let ui_hear = ui.as_weak();
    ui.on_preview_sound(move |role| {
        let Some(ui) = ui_hear.upgrade() else { return };
        let s = settings_hear.borrow();
        let (id, vol) = match role {
            0 => (s.alert_sound.clone(), parse_pct(ui.get_set_alert_vol())),
            1 => (s.baseline_sound.clone(), parse_pct(ui.get_set_base_vol())),
            _ => (s.all_clear_sound.clone(), parse_pct(ui.get_set_clear_vol())),
        };
        let volume = vol * parse_pct(ui.get_set_master_vol());
        ui.set_sound_status(play_preview(audio_hear.as_ref(), vec![warroom_core::SoundPlay { sound_id: id, repeat: 1, pause_s: 0 }], volume).into());
    });
    let lang_rule_sound = lang.clone();
    let settings_rule_sound = settings.clone();
    let audio_rule = audio_preview;
    let ui_rule_sound = ui.as_weak();
    ui.on_set_rule_sound(move |idx| {
        let Some(ui) = ui_rule_sound.upgrade() else { return };
        // Index 0 is "use the alert sound"; the rest follow the catalog.
        let id = if idx <= 0 {
            String::new()
        } else {
            warroom_core::sounds::CATALOG
                .get(idx as usize - 1)
                .map(|c| c.id.to_string())
                .unwrap_or_default()
        };
        ui.set_rule_sound_id(id.into());
        let _ = (&lang_rule_sound, &settings_rule_sound);
    });
    let lang_rule_hear = lang.clone();
    let settings_rule_hear = settings.clone();
    let ui_rule_hear = ui.as_weak();
    ui.on_preview_rule_sound(move || {
        let Some(ui) = ui_rule_hear.upgrade() else { return };
        let s = settings_rule_hear.borrow();
        let (_, volume) = rules_ui::preview_request(&ui.get_rule_sound_id(), &s.alert_sound, parse_pct(ui.get_rule_volume()), s.master_volume);
        // the whole sequence the rule plays, "the alert sound" resolved to the Settings one
        let steps: Vec<warroom_core::SoundPlay> = steps_from_ui(&ui)
            .into_iter()
            .map(|st| warroom_core::SoundPlay { sound_id: st.sound.unwrap_or_else(|| s.alert_sound.clone()), repeat: st.repeat, pause_s: st.pause_s })
            .collect();
        ui.set_sound_status(play_preview(audio_rule.as_ref(), steps, volume).into());
        let _ = lang_rule_hear;
    });
    {
        let ui_pb = ui.as_weak();
        let audio_pb = audio.clone();
        let settings_pb = settings.clone();
        let cities_pb = cities.clone();
        let lang_pb = lang.clone();
        ui.on_preview_playback(move || {
            let Some(ui) = ui_pb.upgrade() else { return };
            let lang = *lang_pb.borrow();
            if ui.get_rule_preview_playing() {
                if let Some(tx) = &audio_pb {
                    let _ = tx.send(audio::AudioCmd::StopPreview);
                }
                PREVIEW_GEN.with(|g| g.set(g.get() + 1));
                ui.set_rule_preview_playing(false);
                ui.set_rule_preview_part(-1);
                return;
            }
            if ui.get_muted() {
                ui.set_rule_preview_status(warroom_core::tr(lang, "rules.playback.muted").into());
                return;
            }
            let parts = preview_parts(&ui, &settings_pb.borrow(), &cities_pb);
            if parts.is_empty() {
                return;
            }
            let Some(tx) = &audio_pb else {
                ui.set_rule_preview_status(warroom_core::tr(lang, "rules.playback.error").into());
                return;
            };
            let volume = rules_ui::preview_request(&ui.get_rule_sound_id(), &settings_pb.borrow().alert_sound, parse_pct(ui.get_rule_volume()), settings_pb.borrow().master_volume).1;
            let seq: Vec<audio::SeqPart> = parts.iter().map(|(_, p, _)| p.clone()).collect();
            if tx.send(audio::AudioCmd::PreviewSequence { parts: seq, volume }).is_err() {
                ui.set_rule_preview_status(warroom_core::tr(lang, "rules.playback.error").into());
                return;
            }
            ui.set_rule_preview_status(slint::SharedString::default());
            ui.set_rule_preview_playing(true);
            let gen = PREVIEW_GEN.with(|g| { g.set(g.get() + 1); g.get() });
            let mut at = std::time::Duration::ZERO;
            let schedule = |delay: std::time::Duration, part: i32, done: bool, text: String| {
                let weak = ui_pb.clone();
                slint::Timer::single_shot(delay, move || {
                    if PREVIEW_GEN.with(|g| g.get()) != gen {
                        return;
                    }
                    let Some(ui) = weak.upgrade() else { return };
                    if done {
                        ui.set_rule_preview_playing(false);
                        ui.set_rule_preview_part(-1);
                    } else {
                        ui.set_rule_preview_part(part);
                        ui.set_rule_preview_now(text.into());
                    }
                });
            };
            for (part, _, d) in &parts {
                let name = warroom_core::tr(lang, rules_ctl::part_key(*part));
                let text = warroom_core::tr(lang, "rules.playback.now").replace("{part}", &name);
                schedule(at, part_index(*part), false, text);
                at += *d;
            }
            schedule(at, -1, true, String::new());
        });
    }
    // the sound sequence editor: each edit goes through rules_ui::edit_steps and the list is written back
    let step_edit = |ui: &AppWindow, edit: rules_ui::StepEdit| {
        let mut steps = steps_from_ui(ui);
        if rules_ui::edit_steps(&mut steps, edit) {
            steps_to_ui(ui, &steps);
        }
    };
    let ui_step = ui.as_weak();
    let lang_step = lang.clone();
    let settings_step = settings.clone();
    ui.on_rule_step_sound(move |i, k| {
        if let Some(ui) = ui_step.upgrade() {
            if pickers::rule_entry(k) == Some(pickers::Entry::Add) {
                add_sound_flow(&ui, &data_dir(), AddTarget::RuleStep(i.max(0) as usize), *lang_step.borrow(), &settings_step);
                return;
            }
            if matches!(pickers::rule_entry(k), Some(pickers::Entry::Heading)) {
                return;
            }
            step_edit(&ui, rules_ui::StepEdit::Sound(i.max(0) as usize, sound_of_index(k)));
        }
    });
    let ui_step = ui.as_weak();
    ui.on_rule_step_repeat(move |i, d| {
        if let Some(ui) = ui_step.upgrade() {
            step_edit(&ui, rules_ui::StepEdit::Repeat(i.max(0) as usize, d));
        }
    });
    let ui_step = ui.as_weak();
    ui.on_rule_step_pause(move |i, d| {
        if let Some(ui) = ui_step.upgrade() {
            step_edit(&ui, rules_ui::StepEdit::Pause(i.max(0) as usize, d));
        }
    });
    let ui_step = ui.as_weak();
    ui.on_rule_step_move(move |i, d| {
        if let Some(ui) = ui_step.upgrade() {
            step_edit(&ui, rules_ui::StepEdit::Move(i.max(0) as usize, d));
        }
    });
    let ui_step = ui.as_weak();
    ui.on_rule_step_remove(move |i| {
        if let Some(ui) = ui_step.upgrade() {
            step_edit(&ui, rules_ui::StepEdit::Remove(i.max(0) as usize));
        }
    });
    let ui_step = ui.as_weak();
    ui.on_rule_step_add(move || {
        if let Some(ui) = ui_step.upgrade() {
            step_edit(&ui, rules_ui::StepEdit::Add);
        }
    });
    let ui_pick = ui.as_weak();
    ui.on_pick_sim_city(move |id| {
        let Some(ui) = ui_pick.upgrade() else { return };
        if let Some(next) = places::add_to_list(&ui.get_sim_cities(), id.as_str()) {
            ui.set_sim_cities(next.into());
        }
        ui.set_sim_search(SharedString::default());
    });
    let ui_unpick = ui.as_weak();
    ui.on_remove_sim_city(move |id| {
        let Some(ui) = ui_unpick.upgrade() else { return };
        ui.set_sim_cities(places::remove_from_list(&ui.get_sim_cities(), id.as_str()).into());
    });
    let settings_apply = settings.clone();
    let lang_apply = lang.clone();
    let cmd_apply = cmd.clone();
    let ui_apply = ui.as_weak();
    let data_apply = data.clone();
    let rules_apply = rules_ctl.clone();
    let source_order_apply = source_order.clone();
    ui.on_apply_settings(move || {
        let Some(ui) = ui_apply.upgrade() else { return };
        let mut s = settings_apply.borrow_mut();
        s.lang = if ui.get_set_lang() == 1 { Lang::He } else { Lang::En };
        s.muted = ui.get_set_muted();
        s.silent_exit = ui.get_set_silent_exit();
        s.mute_unmatched = ui.get_set_mute_unmatched();
        s.file_log = ui.get_set_log();
        s.log_cities = ui.get_set_log_cities();
        s.alert_volume = parse_pct(ui.get_set_alert_vol());
        s.baseline_volume = parse_pct(ui.get_set_base_vol());
        s.all_clear_volume = parse_pct(ui.get_set_clear_vol());
        s.master_volume = parse_pct(ui.get_set_master_vol());
        s.auto_ack_secs = ACK_STEPS.get(ui.get_set_ack_idx().max(0) as usize).copied().unwrap_or(0);
        s.appearance = ui.get_set_theme().clamp(0, 2) as u8;
        s.motion = ui.get_set_motion().clamp(0, 2) as u8;
        s.feed_source_order = FeedSourceOrder::from_index(ui.get_set_source_order());
        if let Some(so) = &source_order_apply {
            so.store(s.feed_source_order.as_u8(), Ordering::Relaxed);
        }
        s.auto_update = ui.get_set_auto_update();
        s.sanitize();
        // Let go of the settings before anything below reads them (the Rules list shows the default sound): holding
        // the borrow across `relabel` panicked on a language change.
        let s = {
            let snapshot = s.clone();
            drop(s);
            snapshot
        };
        let lang_changed = *lang_apply.borrow() != s.lang;
        *lang_apply.borrow_mut() = s.lang;
        ui.global::<Tokens>().set_appearance(i32::from(s.appearance));
        ui.global::<Tokens>().set_motion(i32::from(s.motion));
        if lang_changed {
            ui.set_rtl(s.lang.is_rtl());
            ui.set_lang_rev(ui.get_lang_rev().wrapping_add(1));
            labels::apply_labels(&ui, s.lang);
            rules_apply.relabel();
            show_about(&ui, s.lang, &data_apply, ui.get_db_memory());
        }
        show_sounds(&ui, &s, s.lang);
        ui.set_muted(s.muted);
        let _ = safety::write_atomic(&data_apply.join("settings.json"), &serde_json::to_vec_pretty(&s).unwrap_or_default());
        if let Some(tx) = &cmd_apply {
            let _ = tx.send(Cmd::Settings(s.engine()));
        }
    });
    sim_ui::wire(ui, cmd.clone(), cities, lang.clone(), data.clone());
    let cmd_key = cmd.clone();
    let audio_key = audio;
    let settings_key = settings;
    let ui_key = ui.as_weak();
    ui.on_shortcut(move |key| {
        let Some(ui) = ui_key.upgrade() else { return };
        match key.as_str() {
            "m" => {
                let mut s = settings_key.borrow_mut();
                s.muted = !s.muted;
                ui.set_muted(s.muted);
                ui.set_set_muted(s.muted);
                if let Some(tx) = &cmd_key {
                    let _ = tx.send(Cmd::Settings(s.engine()));
                }
            }
            "s" => {
                if let Some(tx) = &audio_key {
                    let _ = tx.send(audio::AudioCmd::Stop);
                }
            }
            // Esc order: an open place list closes itself first (it handles
            // Esc in its own field), then fullscreen is left, then the shown alert is acknowledged.
            "esc" => {
                if ui.get_wslog_open() {
                    ui.set_wslog_open(false);
                } else if ui.get_wall_mode() {
                    ui.invoke_toggle_wall();
                } else if ui.window().is_fullscreen() {
                    ui.window().set_fullscreen(false);
                } else if ui.get_popup_open() {
                    ui.set_popup_open(false);
                    if let Some(tx) = &cmd_key {
                        let _ = tx.send(Cmd::Ack(String::new()));
                    }
                }
            }
            _ => {}
        }
    });
    ui.on_quit(|| {
        awake::release();
        tray::remove();
        std::process::exit(0)
    });
    let data_open = data.clone();
    ui.on_open_data_folder(move || open_folder(&data_open));
    let ui_full = ui.as_weak();
    ui.on_toggle_fullscreen(move || {
        let Some(ui) = ui_full.upgrade() else { return };
        let window = ui.window();
        window.set_fullscreen(!window.is_fullscreen());
    });
    ui.on_clear_board(move || {});
}

/// The most suggestions any place search shows, like the Flutter rule editor.
const SEARCH_LIMIT: usize = 8;

fn current_places(ui: &AppWindow) -> places::Places {
    places::Places {
        cities: ui.get_rule_cities().to_string(),
        areas: ui.get_rule_areas().to_string(),
        by_area: ui.get_place_mode() == 1,
    }
}

/// Push a place selection to the form and empty both search boxes.
fn show_places(ui: &AppWindow, places: &places::Places) {
    ui.set_rule_cities(places.cities.clone().into());
    ui.set_rule_areas(places.areas.clone().into());
    ui.set_place_mode(if places.by_area { 1 } else { 0 });
    ui.set_rule_search(SharedString::default());
    ui.set_area_search(SharedString::default());
}

fn apply_form(ui: &AppWindow, rule: &mut PriorityRule) {
    rule.name = ui.get_rule_name().to_string();
    rule.priority = priority_from(ui.get_rule_priority());
    rule.threat_kinds = kinds_from([
        ui.get_rule_rockets(),
        ui.get_rule_infil(),
        ui.get_rule_air(),
        ui.get_rule_cbrn(),
        ui.get_rule_early(),
        ui.get_rule_unknown(),
    ]);
    // the locked nationwide rule stays a nationwide rule whatever the form says
    rule.nationwide_only = ui.get_rule_nationwide() || rule.locked;
    rule.match_drills = ui.get_rule_drills();
    rule.popup = ui.get_rule_popup();
    rule.focus_window = ui.get_rule_focus();
    rule.play_sound = ui.get_rule_sound();
    rule.announce_cities = ui.get_rule_announce();
    rule.announce_alert_type = ui.get_rule_alert_type();
    rule.playback_order = playback_order_from_ui(ui);
    rule.event_over_sound = ui.get_rule_event_over_sound();
    rule.repeat_until_ack = ui.get_rule_repeat_ack();
    // the sound sequence; its first step is the rule's sound
    let steps = steps_from_ui(ui);
    rule.set_sound_steps(steps);
    rule.volume = parse_pct(ui.get_rule_volume());
    rule.city_ids = parse_ids(&ui.get_rule_cities());
    rule.area_codes = parse_ids(&ui.get_rule_areas());
    // Where: Places keeps cities, Areas keeps areas, Everywhere keeps neither (the lists stay in the form until Save).
    match ui.get_place_mode() {
        0 => rule.enforce_exclusive_places(false),
        1 => rule.enforce_exclusive_places(true),
        _ => {
            rule.city_ids.clear();
            rule.area_codes.clear();
        }
    }
}

fn load_rule_into(ui: &AppWindow, rules: &[PriorityRule], id: &str, _lang: Lang) {
    let Some(rule) = rules.iter().find(|r| r.id == id) else {
        return;
    };
    ui.set_rule_id(rule.id.clone().into());
    ui.set_rule_name(if rules_ui::is_unnamed(&rule.name) { SharedString::default() } else { rule.name.clone().into() });
    ui.set_rule_enabled(rule.enabled);
    ui.set_rule_locked(rule.locked);
    ui.set_rule_priority(rule.priority.rank() as i32);
    let has = |k: ThreatKind| rule.threat_kinds.contains(&k);
    ui.set_rule_rockets(has(ThreatKind::RedAlert));
    ui.set_rule_infil(has(ThreatKind::TerrorInfiltration));
    ui.set_rule_air(has(ThreatKind::HostileAircraft));
    ui.set_rule_cbrn(has(ThreatKind::NonConventional));
    ui.set_rule_early(has(ThreatKind::EarlyWarning));
    ui.set_rule_unknown(has(ThreatKind::Unknown));
    ui.set_rule_nationwide(rule.nationwide_only);
    ui.set_rule_drills(rule.match_drills);
    ui.set_rule_popup(rule.popup);
    ui.set_rule_focus(rule.focus_window);
    ui.set_rule_sound(rule.play_sound);
    ui.set_rule_announce(rule.announce_cities);
    ui.set_rule_alert_type(rule.announce_alert_type);
    ui.set_rule_playback_order(slint::ModelRc::new(slint::VecModel::from(
        warroom_core::normalize_playback_order(&rule.playback_order).iter().map(|p| part_index(*p)).collect::<Vec<i32>>(),
    )));
    ui.set_rule_event_over_sound(rule.event_over_sound);
    ui.set_rule_repeat_ack(rule.repeat_until_ack);
    let sound = rule.sound_asset.clone().unwrap_or_default();
    ui.set_rule_sound_id(sound.clone().into());
    ui.set_rule_sound_idx(
        warroom_core::sounds::CATALOG
            .iter()
            .position(|c| c.id == sound)
            .map(|i| i as i32 + 1)
            .unwrap_or(0),
    );
    steps_to_ui(ui, &rule.sound_steps());
    ui.set_rule_volume(pct(rule.volume));
    let by_area = rule.city_ids.is_empty() && !rule.area_codes.is_empty();
    ui.set_place_mode(rules_ui::where_of(rule).index());
    ui.set_rule_cities(if by_area { SharedString::default() } else { join_ids(&rule.city_ids).into() });
    ui.set_rule_areas(if by_area { join_ids(&rule.area_codes).into() } else { SharedString::default() });
    ui.set_rule_search(SharedString::default());
    ui.set_area_search(SharedString::default());
}

/// How many Earlier rows the sidebar shows.
const EARLIER_ROWS: usize = 50;

/// "Earlier" lists events that are over. An event that still has a city on the board
/// (or the active nationwide alert) is on the Active list, not here, until it ends.
fn earlier_groups<'a>(
    feed: &'a [warroom_core::FeedGroup],
    active: &[warroom_core::ActiveCity],
    nationwide_active: bool,
    now_ms: i64,
) -> Vec<&'a warroom_core::FeedGroup> {
    // One pass over the board instead of one per name: with thousands of active cities and
    // hundreds of groups the nested search was the most expensive line of the tick.
    type Names<'n> = std::collections::HashSet<&'n str, std::hash::BuildHasherDefault<sidebar::FxHasher>>;
    let mut on_board: Names<'_> = Names::with_capacity_and_hasher(active.len(), Default::default());
    on_board.extend(active.iter().map(|a| a.he.as_str()));
    // An event that just ended stays on the Active list for its "event over" hold (`CLEAR_HOLD_MS`),
    // so it is not listed twice. Built only when something is held (most ticks nothing is).
    let mut held: Names<'_> = Names::default();
    held.extend(active.iter().filter(|a| a.cleared_at_ms.is_some()).map(|a| a.he.as_str()));
    feed.iter()
        .filter(|g| {
            let live = !g.ended
                && ((g.is_nationwide && nationwide_active) || g.names_he.iter().any(|n| on_board.contains(n.as_str())));
            let holding = g.ended
                && g.ended_ms.is_some_and(|t| now_ms - t < warroom_core::model::CLEAR_HOLD_MS)
                && g.names_he.iter().any(|n| held.contains(n.as_str()));
            !(live || holding)
        })
        .take(EARLIER_ROWS)
        .collect()
}

fn threat_for_filter(index: i32) -> Option<ThreatKind> {
    match index {
        1 => Some(ThreatKind::RedAlert),
        2 => Some(ThreatKind::TerrorInfiltration),
        3 => Some(ThreatKind::HostileAircraft),
        4 => Some(ThreatKind::NonConventional),
        5 => Some(ThreatKind::EarlyWarning),
        _ => None,
    }
}

fn local_name(cities: &CityIndex, he: &str, lang: Lang) -> String {
    if lang == Lang::He {
        return he.to_string();
    }
    cities.by_hebrew(he).map(|c| c.display(lang).to_string()).unwrap_or_else(|| he.to_string())
}

fn rows_history(rows: &[warroom_core::HistoryRow], lang: Lang, query: &str, filter: i32, cities: &CityIndex) -> Vec<Row> {
    let wanted = threat_for_filter(filter);
    let needle = query.trim().to_lowercase();
    let out: Vec<Row> = rows
        .iter()
        .filter(|r| wanted.is_none_or(|k| ThreatKind::parse(&r.threat_kind) == k))
        .filter(|r| {
            needle.is_empty()
                || r.cities_he.to_lowercase().contains(&needle)
                || r.cities_he.split('|').any(|n| local_name(cities, n, lang).to_lowercase().contains(&needle))
        })
        .map(|r| {
            let names = r.cities_he.split('|').map(|n| local_name(cities, n, lang)).collect::<Vec<_>>().join(", ");
            let priority = warroom_core::AlertPriority::parse(&r.priority);
            Row {
                title: if r.is_nationwide { tr(lang, "popup.nationwide") } else { names }.into(),
                detail: {
                    let threat = tr(lang, ThreatKind::parse(&r.threat_kind).i18n_key());
                    if r.is_test { format!("{threat} \u{b7} {}", tr(lang, "history.test")) } else { threat }
                }
                .into(),
                meta: clock(r.time_ms).into(),
                id: tr(lang, priority_key(priority)).into(),
                tone: priority.rank() as i32,
            }
        })
        .collect();
    out
}

fn priority_key(p: warroom_core::AlertPriority) -> &'static str {
    match p {
        warroom_core::AlertPriority::Low => "pri.low",
        warroom_core::AlertPriority::Medium => "pri.medium",
        warroom_core::AlertPriority::High => "pri.high",
        warroom_core::AlertPriority::Critical => "pri.critical",
    }
}

fn diag_line(state: &runtime::ViewState, lang: Lang) -> String {
    format!(
        "{} {}  {} {}  {} {}  {} {}",
        tr(lang, "diag.rx"),
        state.diag.frames_ok,
        tr(lang, "diag.bad"),
        state.diag.frames_bad,
        tr(lang, "diag.dup"),
        state.diag.duplicates,
        tr(lang, "diag.db"),
        state.diag.db_failures
    )
}

fn top_line(stats: &warroom_core::HistoryStats, lang: Lang, cities: &CityIndex) -> String {
    if stats.top_cities.is_empty() {
        return String::new();
    }
    let list = stats
        .top_cities
        .iter()
        .take(3)
        .map(|(n, c)| format!("{} ({c})", local_name(cities, n, lang)))
        .collect::<Vec<_>>()
        .join(", ");
    tr(lang, "history.top").replace("{list}", &list)
}

/// HH:MM for the header clock, the Earlier rows' end time and area ranges.
fn clock_hm(ms: i64) -> String {
    // One conversion per distinct minute: the local-time lookup is the dearest part of building a row,
    // and a flood asks for the same few minutes thousands of times.
    thread_local! { static HM: std::cell::RefCell<std::collections::HashMap<i64, String>> = std::cell::RefCell::new(std::collections::HashMap::new()); }
    HM.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() > 256 {
            cache.clear();
        }
        cache
            .entry(ms.div_euclid(60_000))
            .or_insert_with(|| {
                chrono::DateTime::from_timestamp_millis(ms)
                    .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
                    .unwrap_or_else(|| "--:--".into())
            })
            .clone()
    })
}

fn clock(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "--:--:--".into())
}

/// 0..1 setting to the 0..100 slider value.
fn pct(v: f32) -> f32 {
    (v * 100.0).round()
}

/// 0..100 slider value to the 0..1 setting.
fn parse_pct(v: f32) -> f32 {
    (v / 100.0).clamp(0.0, 1.0)
}

/// The auto-close choices in Settings, in seconds. Index 0 is off.
const ACK_STEPS: [u32; 6] = [0, 15, 30, 60, 120, 300];

fn ack_index(secs: u32) -> i32 {
    ACK_STEPS
        .iter()
        .enumerate()
        .min_by_key(|(_, step)| (i64::from(**step) - i64::from(secs)).abs())
        .map(|(i, _)| i as i32)
        .unwrap_or(0)
}

fn show_about(ui: &AppWindow, lang: Lang, data: &Path, db_memory: bool) {
    ui.set_about_version(tr(lang, "settings.version").replace("{v}", env!("CARGO_PKG_VERSION")).into());
    ui.set_about_data(data.display().to_string().into());
    ui.set_about_db(tr(lang, if db_memory { "status.db_mem" } else { "status.db_disk" }).into());
}

fn other_name(city: &warroom_core::City, lang: Lang) -> String {
    if lang == Lang::He {
        city.en.clone()
    } else {
        city.he.clone()
    }
}

fn city_hit(city: &warroom_core::City, lang: Lang, cities: &CityIndex) -> Hit {
    let area = cities
        .areas()
        .iter()
        .find(|a| a.code == city.area)
        .map(|a| a.display(lang).to_string())
        .unwrap_or_default();
    let other = other_name(city, lang);
    let sub = if area.is_empty() { other } else if other.is_empty() { area } else { format!("{other} · {area}") };
    Hit { id: city.id as i32, label: city.display(lang).into(), sub: sub.into() }
}

fn area_hit(area: &warroom_core::cities::Area, lang: Lang) -> Hit {
    let other = if lang == Lang::He { area.en.clone() } else { area.he.clone() };
    Hit { id: area.code as i32, label: area.display(lang).into(), sub: other.into() }
}

fn city_chip(city: &warroom_core::City, lang: Lang) -> Chip {
    Chip { id: city.id as i32, label: city.display(lang).into() }
}

fn parse_ids(text: &str) -> Vec<i64> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .filter_map(|s| s.trim().parse().ok())
        .collect()
}

fn join_ids(ids: &[i64]) -> String {
    ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")
}

fn play_preview(tx: Option<&std::sync::mpsc::Sender<audio::AudioCmd>>, steps: Vec<warroom_core::SoundPlay>, volume: f32) -> String {
    let Some(tx) = tx else {
        return "Audio is not running.".into();
    };
    if let Some(missing) = steps.iter().find(|st| sound_file(&st.sound_id).is_none()) {
        return format!("Could not find the \"{}\" sound file.", missing.sound_id);
    }
    let what = match steps.as_slice() {
        [one] if one.repeat <= 1 => one.sound_id.clone(),
        _ => steps.iter().map(|st| if st.repeat > 1 { format!("{} \u{d7}{}", st.sound_id, st.repeat) } else { st.sound_id.clone() }).collect::<Vec<_>>().join(", "),
    };
    let _ = tx.send(audio::AudioCmd::Preview { steps, volume });
    format!("Playing {what}")
}

/// The sound list index (0 = the alert sound, then the catalog) of a sound id, and back.
fn index_of_sound(sound: Option<&str>) -> i32 {
    if let Some(id) = sound.filter(|id| custom_sounds::is_custom(id)) {
        return pickers::rule_index_of(id).unwrap_or(0);
    }
    sound
        .and_then(|id| warroom_core::sounds::CATALOG.iter().position(|c| c.id == id))
        .map(|i| i as i32 + 1)
        .unwrap_or(0)
}

fn sound_of_index(idx: i32) -> Option<String> {
    if idx <= 0 {
        return None;
    }
    match pickers::rule_entry(idx) {
        Some(pickers::Entry::Sound(id)) if custom_sounds::is_custom(&id) => Some(id),
        Some(pickers::Entry::Add) | Some(pickers::Entry::Heading) => None,
        _ => warroom_core::sounds::CATALOG.get(idx as usize - 1).map(|c| c.id.to_string()),
    }
}

/// The rule editor's sound sequence, as steps.
fn steps_from_ui(ui: &AppWindow) -> Vec<warroom_core::SoundStep> {
    ui.get_rule_steps()
        .iter()
        .map(|r| warroom_core::SoundStep { sound: sound_of_index(r.sound_idx), repeat: r.repeat.clamp(1, 255) as u8, pause_s: r.pause.clamp(0, 65_535) as u16 }.clamped())
        .collect()
}

/// Show steps in the rule editor. The first step is also the rule's sound (`rule-sound-id`, `rule-sound-idx`).
fn steps_to_ui(ui: &AppWindow, steps: &[warroom_core::SoundStep]) {
    let rows: Vec<RuleSoundStep> = steps
        .iter()
        .map(|st| RuleSoundStep { sound_idx: index_of_sound(st.sound.as_deref()), repeat: i32::from(st.repeat), pause: i32::from(st.pause_s) })
        .collect();
    let first = steps.first().and_then(|st| st.sound.clone()).unwrap_or_default();
    ui.set_rule_sound_idx(index_of_sound(Some(first.as_str()).filter(|s| !s.is_empty())));
    ui.set_rule_sound_id(first.into());
    ui.set_rule_steps(ModelRc::new(VecModel::from(rows)));
}

fn sound_file(id: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = find_dir(&sound_candidates(exe.parent()?))?;
    let preferred = match id {
        "redalert" => Some("redalert.wav"),
        "message" => Some("message.wav"),
        "warning" => Some("warning.wav"),
        _ => None,
    };
    if let Some(name) = preferred {
        let path = dir.join(name);
        if path.is_file() {
            return Some(path);
        }
    }
    for ext in ["mp3", "wav", "ogg"] {
        let path = dir.join(format!("{id}.{ext}"));
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn show_sounds(ui: &AppWindow, settings: &AppSettings, lang: Lang) {
    pickers::set_data_dir(data_dir());
    let strs = |v: Vec<String>| ModelRc::new(VecModel::from(v.into_iter().map(SharedString::from).collect::<Vec<_>>()));
    let bools = |v: Vec<bool>| ModelRc::new(VecModel::from(v));
    let (labels, heads) = pickers::settings_list(lang);
    ui.set_sound_options(strs(labels));
    ui.set_sound_headings(bools(heads));
    let (rule, rule_heads) = pickers::rule_list(lang);
    ui.set_rule_sound_options(strs(rule));
    ui.set_rule_sound_headings(bools(rule_heads));
    let (clear, clear_heads) = pickers::clear_list(lang);
    ui.set_clear_sound_options(strs(clear));
    ui.set_clear_sound_headings(bools(clear_heads));
    ui.set_set_alert_idx(pickers::settings_index_of(&settings.alert_sound).unwrap_or(0));
    ui.set_set_base_idx(pickers::settings_index_of(&settings.baseline_sound).unwrap_or(0));
    ui.set_set_clear_idx(pickers::clear_index_of(&settings.all_clear_sound).unwrap_or(0));
}

fn pull_volumes(ui: &AppWindow, settings: &mut AppSettings) {
    settings.alert_volume = parse_pct(ui.get_set_alert_vol());
    settings.baseline_volume = parse_pct(ui.get_set_base_vol());
    settings.all_clear_volume = parse_pct(ui.get_set_clear_vol());
    settings.master_volume = parse_pct(ui.get_set_master_vol());
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// One-time move of the old default sounds to the voice clips. Returns whether it was still pending, so the
/// caller moves the seed rules' own sounds too. The marker (defaultSoundsMigrated in settings.json) is written
/// even for a fresh install, so a user who later picks an old default sound on purpose keeps it.
fn migrate_default_sounds(data: &Path) -> bool {
    let path = data.join("settings.json");
    let bytes = safety::read_json(&path);
    if bytes.is_none() {
        if !path.exists() {
            save_settings(data, &AppSettings::default());
        }
        // No settings file, but saved rules from before: those seed rules still get the one-time move.
        return data.join("rules.json").exists();
    }
    if !AppSettings::default_sounds_pending(bytes.as_deref()) {
        return false;
    }
    // migrate also writes the marker (and does the older migrations).
    if let Some(clean) = bytes.as_deref().and_then(AppSettings::migrate) {
        let _ = safety::write_atomic(&path, &clean);
    }
    true
}

fn load_settings(data: &Path) -> AppSettings {
    let path = data.join("settings.json");
    // (a file cut by a crash mid-save reads back from the copy kept beside it)
    let bytes = safety::read_json(&path);
    // One-time migration for the retired tile basemap: drop its settings key and the tile cache it left on disk.
    if let Some(clean) = bytes.as_deref().and_then(AppSettings::migrate) {
        let _ = safety::write_atomic(&path, &clean);
    }
    retire_tile_cache(data);
    bytes.map(|b| AppSettings::load(&b)).unwrap_or_default()
}

/// The map is bundled vector data now; earlier versions cached downloaded tiles in `<data>/tile-cache`.
fn retire_tile_cache(data: &Path) {
    let _ = std::fs::remove_dir_all(data.join("tile-cache"));
}

fn load_rules(data: &Path) -> Vec<PriorityRule> {
    match safety::read_json(&data.join("rules.json")) {
        Some(b) => warroom_core::load_rules(&b),
        None => warroom_core::seed_rules(),
    }
}

/// The note under "Keep screen awake" when the system could not do all or any of it ("" when it did, or when off).
fn awake_note(outcome: awake::Outcome, lang: Lang) -> String {
    match outcome {
        awake::Outcome::Held => String::new(),
        awake::Outcome::Partial(_) => tr(lang, "settings.keep_awake_partial"),
        awake::Outcome::Failed(_) => tr(lang, "settings.keep_awake_failed"),
    }
}

fn save_settings(data: &Path, settings: &AppSettings) {
    let _ = std::fs::create_dir_all(data);
    let _ = safety::write_atomic(&data.join("settings.json"), &serde_json::to_vec_pretty(settings).unwrap_or_default());
}

fn data_dir_of(_settings: &Rc<RefCell<AppSettings>>) -> PathBuf {
    data_dir()
}

fn bundled_assets() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets")
}

fn sound_candidates(exe_dir: &Path) -> Vec<Option<PathBuf>> {
    let bundled = bundled_assets().join("sounds");
    vec![
        std::env::var("WARROOM_SOUNDS").ok().map(PathBuf::from),
        Some(exe_dir.join("sounds")),
        Some(bundled),
        Some(PathBuf::from("assets/sounds")),
        Some(PathBuf::from("../assets/sounds")),
    ]
}

fn find_dir(cands: &[Option<PathBuf>]) -> Option<PathBuf> {
    cands.iter().flatten().find(|p| p.is_dir()).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A framing run as the map timer does it: ask the framer, and when it says frame, move the camera to the target.
    struct FrameRun {
        framer: map::Framer,
        cam: Camera,
        polys: PolygonSet,
        now: i64,
        size: (f64, f64),
        card: bool,
        dragging: bool,
    }

    /// Place 3 has no outline: it is drawn as a dot, at its point.
    const DOT: (i64, f64, f64) = (3, 33.20, 35.57);

    impl FrameRun {
        fn new() -> Self {
            let polys = PolygonSet::from_json(
                br#"{"1":[[32.00,34.75],[32.00,34.80],[32.05,34.80],[32.05,34.75]],
                     "2":[[31.60,34.55],[31.60,34.60],[31.65,34.60],[31.65,34.55]]}"#,
            )
            .unwrap();
            Self { framer: map::Framer::default(), cam: Camera::default(), polys, now: 1_000, size: (900.0, 600.0), card: false, dragging: false }
        }

        fn spots(ids: &[i64]) -> Vec<(i64, f64, f64)> {
            ids.iter().map(|id| if *id == DOT.0 { DOT } else { (*id, 0.0, 0.0) }).collect()
        }

        /// One 16 ms map tick.
        fn tick(&mut self, ids: &[i64], user_moved: bool, visible: bool) -> bool {
            self.now += 16;
            let key = (false, self.card, ids.iter().map(|id| 1u64 << id).sum::<u64>());
            let framed = self.framer.tick(map::FrameInput {
                key,
                size: (self.size.0 as f32, self.size.1 as f32),
                now_ms: self.now,
                user_moved,
                dragging: self.dragging,
                visible,
                has_alerts: !ids.is_empty(),
            });
            if framed {
                self.cam = target_for("*", &self.polys, &Self::spots(ids), false, self.size.0, self.size.1, 1.0, None);
            }
            framed
        }

        /// Ticks for `ms`, counting the frames.
        fn run(&mut self, ids: &[i64], user_moved: bool, ms: i64) -> usize {
            (0..ms / 16).filter(|_| self.tick(ids, user_moved, true)).count()
        }

        fn screen(&self, lat: f64, lng: f64) -> (f64, f64) {
            screen_of(&self.cam, lat, lng, 1.0, self.size.0, self.size.1)
        }

        fn sees(&self, lat: f64, lng: f64) -> bool {
            let (x, y) = self.screen(lat, lng);
            (0.0..=self.size.0).contains(&x) && (0.0..=self.size.1).contains(&y)
        }
    }

    #[test]
    fn an_alert_that_arrives_while_the_map_is_hidden_moves_the_camera_and_the_map_shows_framed() {
        let mut r = FrameRun::new();
        r.tick(&[], false, true);
        let home = r.cam.zoom;
        assert!(!r.sees(32.025, 34.775) || home < 9.0, "the home view is wide");
        // another tab is open: the alert arrives
        assert!(r.tick(&[1], false, false), "the camera is framed on the alert although nobody sees the map");
        let hidden = (r.cam.lat, r.cam.lng, r.cam.zoom);
        assert!(r.cam.zoom > home + 1.0 && r.sees(32.025, 34.775) && r.sees(32.0, 34.75), "the alert is the frame: {hidden:?}");
        // the map comes back: it is already there, and it is framed once more when it has its size
        let mut again = 0;
        for _ in 0..4 {
            if r.tick(&[1], false, true) {
                again += 1;
            }
        }
        assert_eq!(again, 1, "one settle frame after the show");
        assert_eq!(hidden, (r.cam.lat, r.cam.lng, r.cam.zoom), "no stale view, no jump");
    }

    #[test]
    fn a_second_alert_while_hidden_reframes_on_both_and_a_manual_move_is_kept_until_the_alerts_change() {
        let mut r = FrameRun::new();
        r.tick(&[], false, true);
        r.tick(&[1], false, false);
        assert!(r.tick(&[1, 2], false, false));
        assert!(r.sees(32.025, 34.775) && r.sees(31.625, 34.575), "both places in the frame");
        // the operator pans by hand: the map hides and shows again, the card opens: their view stays
        for _ in 0..4 {
            r.tick(&[1, 2], true, true);
        }
        let kept = (r.cam.lat, r.cam.lng, r.cam.zoom);
        r.tick(&[1, 2], true, false);
        for _ in 0..5 {
            assert!(!r.tick(&[1, 2], true, true), "showing the map again keeps a hand-made view");
        }
        r.card = true;
        assert!(!r.tick(&[1, 2], true, true), "the card opening keeps a hand-made view");
        assert_eq!(kept, (r.cam.lat, r.cam.lng, r.cam.zoom));
        // a change in what is alerted overrides the hold (Flutter refits on every change of the active set)
        assert!(r.tick(&[2], true, true), "a place gone frames within the hold");
        assert!(r.sees(31.625, 34.575));
        assert!(r.tick(&[1, 2], true, true), "a new place frames within the hold");
        assert!(r.sees(32.025, 34.775) && r.sees(31.625, 34.575));
    }

    #[test]
    fn changing_the_language_in_settings_relabels_the_rules_without_a_borrow_panic() {
        // Regression: Apply held the settings borrowed mutably while the Rules list (which reads the default sound
        // from them) was relabelled, and the app panicked with "RefCell already mutably borrowed".
        i_slint_backend_testing::init_no_event_loop();
        let dir = std::env::temp_dir().join(format!("wr-apply-lang-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ui = AppWindow::new().unwrap();
        let cities = CityIndex::bundled(assets::CITIES_JSON).unwrap();
        let rules = Rc::new(RefCell::new(load_rules(&dir)));
        let settings = Rc::new(RefCell::new(AppSettings { lang: Lang::En, ..AppSettings::default() }));
        let lang = Rc::new(RefCell::new(Lang::En));
        let ctl = rules_ctl::RulesCtl::new(&ui, None, rules, settings.clone(), lang.clone(), cities.clone(), dir.clone());
        ctl.wire(&ui);
        ctl.initial();
        wire(&ui, None, None, None, settings.clone(), lang.clone(), ctl, cities, dir.clone());
        for (idx, want) in [(1, Lang::He), (0, Lang::En)] {
            ui.set_set_lang(idx);
            ui.invoke_apply_settings();
            assert_eq!((settings.borrow().lang, *lang.borrow()), (want, want));
        }
        let saved: AppSettings = serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(saved.lang, Lang::En);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_alert_while_the_map_is_held_by_hand_frames_when_the_hand_lets_go() {
        let mut r = FrameRun::new();
        r.tick(&[1], false, true);
        r.dragging = true;
        assert!(!r.tick(&[1, 2], true, true), "never pulled from under the hand");
        r.tick(&[1, 2], true, true);
        r.dragging = false;
        assert!(r.tick(&[1, 2], true, true), "framed on release, although the drag was a manual move");
        assert!(r.sees(32.025, 34.775) && r.sees(31.625, 34.575));
        assert!(!r.tick(&[1, 2], true, true), "once");
    }

    #[test]
    fn all_clear_goes_home_even_within_the_hold() {
        let mut r = FrameRun::new();
        r.tick(&[1], false, true);
        let alert_zoom = r.cam.zoom;
        r.run(&[1], true, 200);
        assert!(r.tick(&[], true, true), "the alerts ended: home");
        let home = target_for("home", &r.polys, &[], false, 900.0, 600.0, 1.0, None);
        assert_eq!((r.cam.lat, r.cam.lng, r.cam.zoom), (home.lat, home.lng, home.zoom));
        assert!(home.zoom < alert_zoom);
    }

    #[test]
    fn a_resize_frames_again_once_it_has_settled_unless_the_view_is_hand_made() {
        let mut r = FrameRun::new();
        r.tick(&[1, 2], false, true);
        assert_eq!(r.run(&[1, 2], false, 1_000), 1, "the settle frame after the map first shows");
        assert_eq!(r.run(&[1, 2], false, 1_000), 0, "a still window is not framed again");
        // fullscreen: the window grows over a few ticks, then stays
        for step in 1..=5 {
            r.size = (900.0 + 200.0 * f64::from(step), 600.0 + 100.0 * f64::from(step));
            assert!(!r.tick(&[1, 2], false, true), "no framing while the size still moves");
        }
        assert_eq!(r.run(&[1, 2], false, map::RESIZE_SETTLE_MS - 32), 0, "not before the size has settled");
        assert_eq!(r.run(&[1, 2], false, 1_000), 1, "framed once for the new size");
        let fitted = r.cam.zoom;
        let fresh = target_for("*", &r.polys, &FrameRun::spots(&[1, 2]), false, r.size.0, r.size.1, 1.0, None);
        assert_eq!(fitted, fresh.zoom, "the frame is the one for the new viewport");
        // a hand-made view is kept through a resize
        r.size = (900.0, 600.0);
        assert_eq!(r.run(&[1, 2], true, 1_000), 0);
        assert_eq!(r.cam.zoom, fitted);
        assert_eq!(r.run(&[1, 2], false, 1_000), 0, "and the hold running out does not bring that resize back");
    }

    #[test]
    fn the_alert_frame_holds_every_place_dots_included_with_64_px_of_padding() {
        let mut r = FrameRun::new();
        r.size = (1400.0, 900.0);
        r.tick(&[1, 2, DOT.0], false, true);
        for (lat, lng) in [(32.0, 34.75), (32.05, 34.8), (31.6, 34.55), (31.65, 34.6), (DOT.1, DOT.2)] {
            let (x, y) = r.screen(lat, lng);
            assert!(x >= 63.5 && x <= r.size.0 - 63.5 && y >= 63.5 && y <= r.size.1 - 63.5, "{lat},{lng} at ({x:.1},{y:.1}) outside the padding");
        }
        // the union is the frame: one side or the other touches the padding
        let xs: Vec<f64> = [(31.6, 34.55), (DOT.1, DOT.2)].iter().map(|p| r.screen(p.0, p.1).0).collect();
        let ys: Vec<f64> = [(31.6, 34.55), (DOT.1, DOT.2)].iter().map(|p| r.screen(p.0, p.1).1).collect();
        assert!((xs[0] - 64.0).abs() < 1.0 || (ys[1] - 64.0).abs() < 1.0, "tight on the union: {xs:?} {ys:?}");
    }

    #[test]
    fn a_single_small_place_is_capped_at_zoom_13_and_a_wide_spread_never_goes_below_7() {
        let mut r = FrameRun::new();
        r.tick(&[DOT.0], false, true);
        assert_eq!(r.cam.zoom, ALERT_MAX_ZOOM, "a dot alone: the cap, not infinity");
        assert!(r.sees(DOT.1, DOT.2));
        // Metula to Eilat in a big window: zoom 7 or closer, all of it in view
        let polys = PolygonSet::default();
        let far = [(1, 33.28, 35.57), (2, 29.56, 34.95)];
        let cam = target_for("*", &polys, &far, false, 1600.0, 1000.0, 1.0, None);
        assert!(cam.zoom >= ALERT_MIN_ZOOM, "zoom {}", cam.zoom);
        for (_, lat, lng) in far {
            let (x, y) = screen_of(&cam, lat, lng, 1.0, 1600.0, 1000.0);
            assert!((0.0..=1600.0).contains(&x) && (0.0..=1000.0).contains(&y));
        }
        // a small window: zoom 7 would cut Eilat off, so it goes as wide as the country view and no wider
        let cam = target_for("*", &polys, &far, false, 500.0, 420.0, 1.0, None);
        let home = target_for("home", &polys, &[], false, 500.0, 420.0, 1.0, None);
        assert!(cam.zoom < ALERT_MIN_ZOOM && cam.zoom >= home.zoom - 1e-9);
        for (_, lat, lng) in far {
            let (x, y) = screen_of(&cam, lat, lng, 1.0, 500.0, 420.0);
            assert!((0.0..=500.0).contains(&x) && (0.0..=420.0).contains(&y), "{lat},{lng} at ({x},{y})");
        }
    }

    /// Where a map point lands in the box, in logical px, for a camera.
    fn screen_of(cam: &Camera, lat: f64, lng: f64, scale: f64, w: f64, h: f64) -> (f64, f64) {
        let (cx, cy) = map::project(cam.lat, cam.lng, cam.zoom);
        let (px, py) = map::project(lat, lng, cam.zoom);
        ((px - cx) / scale + w / 2.0, (py - cy) / scale + h / 2.0)
    }

    #[test]
    fn a_mark_laid_out_at_one_camera_lands_exactly_where_the_land_does_at_any_other() {
        // The marks and the raster use the same transform, so a name never drifts off its place at any zoom, pan or scale.
        for scale in [1.0f64, 1.25, 1.5] {
            let (w, h) = (1100.0f64, 700.0f64);
            let base = Camera { lat: 31.9, lng: 34.9, zoom: 9.3 };
            for live in [
                Camera { lat: 31.9, lng: 34.9, zoom: 9.3 },
                Camera { lat: 32.05, lng: 35.1, zoom: 9.3 },
                Camera { lat: 31.7, lng: 34.8, zoom: 10.87 },
                Camera { lat: 31.95, lng: 35.0, zoom: 7.6 },
            ] {
                let (mag, ox, oy) = cam_transform(&live, &base, scale as f32, w as f32, h as f32);
                for (lat, lng) in [(32.0853, 34.7818), (31.7683, 35.2137), (31.253, 34.7915)] {
                    let (bx, by) = screen_of(&base, lat, lng, scale, w, h);
                    let (lx, ly) = screen_of(&live, lat, lng, scale, w, h);
                    let (tx, ty) = (bx * f64::from(mag) + f64::from(ox), by * f64::from(mag) + f64::from(oy));
                    assert!((tx - lx).abs() < 0.05 && (ty - ly).abs() < 0.05, "scale {scale} live {live:?}: ({tx},{ty}) vs ({lx},{ly})");
                }
            }
        }
    }

    #[test]
    fn the_raster_is_the_box_plus_a_margin_and_never_larger_than_the_worker_takes() {
        let (w, h) = raster_dims(1000.0, 700.0, 1.0);
        assert_eq!((w, h), (1300, 910), "15 % on each side");
        let (w, h) = raster_dims(1000.0, 700.0, 1.5);
        assert_eq!((w, h), (1950, 1365));
        // a 4K window at 150 %: the margin shrinks to fit the limit, the box itself is always covered
        let (w, h) = raster_dims(2560.0, 1300.0, 1.5);
        assert!(w <= map::RASTER_LIMIT && h <= map::RASTER_LIMIT);
        assert!(w as f32 >= 2560.0 * 1.5 - 1.0, "{w}");
        let (w, _) = raster_dims(3400.0, 700.0, 1.5);
        assert_eq!(w, map::RASTER_LIMIT, "beyond the limit it is clamped, not refused");
    }
    /// Worst distance, in px, between where the production f32 path puts a mark's anchor (`anchor * mag + offset`, the
    /// expression the UI evaluates) and the exact f64 projection of the same lon/lat at the live camera.
    fn anchor_error(layout: &Camera, live: &Camera, pole: (f64, f64), scale: f64, w: f64, h: f64) -> f64 {
        let view = vmap::View::new(layout, (w * scale) as u32, (h * scale) as u32);
        let (ax, ay) = view.ll(pole.0, pole.1);
        let (ax, ay) = (ax / scale as f32, ay / scale as f32);
        let (mag, ox, oy) = cam_transform(live, layout, scale as f32, w as f32, h as f32);
        let (sx, sy) = (ax * mag + ox, ay * mag + oy);
        let (tx, ty) = screen_of(live, pole.0, pole.1, scale, w, h);
        (f64::from(sx) - tx).hypot(f64::from(sy) - ty)
    }

    #[test]
    fn label_and_badge_anchors_stay_within_a_quarter_pixel_of_their_projection_across_a_zoom_sweep() {
        // Base labels used to drift as you zoom. Every mark carries a map-space anchor and the UI places it with the same
        // affine as the raster blit; this sweeps the whole clamped range continuously (labels laid out once, then zooming
        // and panning with no re-layout), then the projection maths alone up to 64x.
        let polys = crate::map::tests::catalog();
        let mut anchors = marks::Anchors::default();
        let places: Vec<marks::Place> = crate::map::tests::SHARON.iter().map(|&id| marks::Place { id, area: 9, state: 0, drill: false, glyph: 0, threat_name: "t".into(), matched: false, name: format!("P{id}") }).collect();
        let names = std::collections::HashMap::new();
        let mut worst = 0.0f64;
        let mut n = 0;
        for scale in [1.0f64, 1.5] {
            let (w, h) = (1560.0f64, 1056.0f64);
            for lz in [7.6, 9.0, 10.4, 12.0] {
                let layout_cam = Camera { lat: 32.18, lng: 34.99, zoom: lz };
                let cfg = marks::Cfg { w: w as f32, h: h as f32, scale: scale as f32, cam: &layout_cam, he: false, obstacles: vec![], area_names: &names, catalog: &[] };
                let out = marks::layout(&cfg, &places, &polys, &mut anchors);
                let poles: Vec<(f64, f64)> = crate::map::tests::SHARON.iter().map(|&id| { let a = anchors.place(&polys, id).unwrap(); (crate::map::unproject_lat(a.at[1]), a.at[0] * 360.0 - 180.0) }).collect();
                for (&id, &pole) in crate::map::tests::SHARON.iter().zip(&poles) {
                    // the mark's own anchor is the pole, in the layout's logical px
                    if let Some(m) = out.marks.iter().find(|m| m.key == format!("b:p{id}")) {
                        let view = vmap::View::new(&layout_cam, (w * scale) as u32, (h * scale) as u32);
                        let (x, y) = view.ll(pole.0, pole.1);
                        assert!((f64::from(m.anchor[0]) - f64::from(x) / scale).abs() < 0.01 && (f64::from(m.anchor[1]) - f64::from(y) / scale).abs() < 0.01, "anchor of {id} is not its pole");
                    }
                }
                let top = map::max_zoom(scale, 32.18);
                let mut z = 6.0;
                while z <= top {
                    for (dlat, dlng) in [(0.0, 0.0), (0.04, 0.05), (-0.09, -0.12), (0.2, 0.3)] {
                        let live = Camera { lat: 32.18 + dlat * 2f64.powf(-(z - lz).max(0.0)), lng: 34.99 + dlng * 2f64.powf(-(z - lz).max(0.0)), zoom: z };
                        for &pole in &poles {
                            let e = anchor_error(&layout_cam, &live, pole, scale, w, h);
                            worst = worst.max(e);
                            n += 1;
                            assert!(e <= 0.25, "anchor off by {e:.3}px at live zoom {z:.2} (layout {lz}, scale {scale})");
                        }
                    }
                    z += 0.13;
                }
                // unclamped, projection level: up to 64x past the layout zoom (and well past the 40 px/km ceiling)
                let mut mag_log = -3.0;
                while mag_log <= 6.0 {
                    let z = lz + mag_log;
                    let live = Camera { lat: 32.18, lng: 34.99, zoom: z };
                    for &pole in &poles {
                        let e = anchor_error(&layout_cam, &live, pole, scale, w, h);
                        // the further a point is from the centre at 64x, the more px an f32 spans; bound by 1 px
                        worst = worst.max(e.min(1.0));
                        n += 1;
                        assert!(e <= 1.0, "unclamped anchor off by {e:.3}px at live zoom {z:.2} (layout {lz}, scale {scale})");
                    }
                    mag_log += 0.25;
                }
            }
        }
        println!("label anchor sweep: {n} samples, worst error {worst:.4} px");
        assert!(n > 2000);
    }

    #[test]
    fn every_mark_including_the_base_labels_rides_the_land_within_a_quarter_pixel_across_a_zoom_sweep() {
        // The same sweep as above, for the whole layout: alert badges, pills and names AND the base labels (cities, area names,
        // place names, water, countries). Each mark's anchor is un-projected at the layout camera to a lon/lat, then carried
        // to a sweep of live cameras with the production f32 transform and compared with the exact projection of that lon/lat.
        let (polys, cat, areas, _) = crate::baselabels::tests::world();
        let mut anchors = marks::Anchors::default();
        let places: Vec<marks::Place> = crate::map::tests::SHARON.iter().map(|&id| marks::Place { id, area: 9, state: 0, drill: false, glyph: 0, threat_name: "t".into(), matched: id % 2 == 0, name: format!("P{id}") }).collect();
        let (w, h, scale) = (1400.0f64, 900.0f64, 1.0f64);
        let (mut worst, mut n, mut base) = (0.0f64, 0, 0);
        for (lat, lng) in [(32.18, 35.0), (32.08, 34.78), (29.56, 34.95), (31.5, 35.4)] {
            for pk in [0.9, 3.0, 6.0, 12.0, 25.0, 38.0] {
                let layout_cam = crate::baselabels::tests::cam(lat, lng, pk);
                let cfg = marks::Cfg { w: w as f32, h: h as f32, scale: scale as f32, cam: &layout_cam, he: false, obstacles: vec![], area_names: &areas, catalog: &cat };
                let out = marks::layout(&cfg, &places, &polys, &mut anchors);
                let view = vmap::View::new(&layout_cam, w as u32, h as u32);
                for m in &out.marks {
                    let u = view.un((m.anchor[0] * scale as f32, m.anchor[1] * scale as f32));
                    let pole = (map::unproject_lat(u[1]), u[0] * 360.0 - 180.0);
                    if m.key.starts_with("c:") {
                        base += 1;
                    }
                    if let Some(c) = baselabels::TIER1.iter().find(|c| m.key == format!("c:city:{}", c.en)) {
                        // a city's anchor is its own lon/lat
                        let (x, y) = view.ll(c.lat, c.lng);
                        assert!((m.anchor[0] - x).abs() < 0.01 && (m.anchor[1] - y).abs() < 0.01, "{} is not anchored at its lon/lat", c.en);
                    }
                    let mut z = layout_cam.zoom - 1.6;
                    while z <= layout_cam.zoom + 1.6 {
                        for (dlat, dlng) in [(0.0, 0.0), (0.05, 0.07), (-0.2, -0.3)] {
                            let live = Camera { lat: layout_cam.lat + dlat, lng: layout_cam.lng + dlng, zoom: z };
                            let e = anchor_error(&layout_cam, &live, pole, scale, w, h);
                            worst = worst.max(e);
                            n += 1;
                            assert!(e <= 0.25, "{} anchor off by {e:.3}px at live zoom {z:.2} (layout {pk} px/km)", m.key);
                        }
                        z += 0.21;
                    }
                }
            }
        }
        println!("whole-layout anchor sweep: {n} samples ({base} base labels), worst error {worst:.4} px");
        assert!(n > 3000 && base > 20, "{n} samples, {base} base-label marks");
    }

    use warroom_core::{ActiveBoard, Alert, AlertPriority, City, ThreatKind};

    fn board_city(id: i64) -> City {
        City { id, he: format!("ע{id}"), en: format!("C{id}"), ar: String::new(), ru: String::new(), es: String::new(), area: 1, countdown: 30, lat: 31.0, lng: 35.0 }
    }

    fn board_alert(threat: ThreatKind, cities: Vec<City>, at: i64) -> Alert {
        Alert {
            id: format!("id-{at}"),
            notification_id: None,
            time_ms: at,
            receipt_ms: at,
            threat,
            feed_id: threat.feed_id(),
            city_names_he: cities.iter().map(|c| c.he.clone()).collect(),
            cities,
            is_drill: false,
            is_nationwide: false,
            system_text: None,
            priority: AlertPriority::High,
            matched_rule_id: None,
        }
    }

    /// both pager arrows are exactly 32x32 (a flex row once squeezed one to 28 wide in Hebrew). The size is
    /// pinned on the one component both arrows use, in every dimension, and the card uses nothing else for them.
    #[test]
    fn both_pager_arrows_are_one_component_pinned_to_32_by_32() {
        let src = include_str!("../ui/components.slint").replace("\r\n", "\n");
        let start = src.find("export component PagerButton").expect("PagerButton");
        let body = &src[start..src[start..].find("\n}\n").map(|e| start + e).unwrap()];
        for prop in ["min-width: 32px;", "max-width: 32px;", "preferred-width: 32px;", "min-height: 32px;", "max-height: 32px;", "preferred-height: 32px;"] {
            assert!(body.contains(prop), "PagerButton must pin {prop}");
        }
        assert_eq!(src.matches("PagerButton {").count(), 2, "previous and next are both PagerButton");
        assert!(src.contains("PagerButton { points-right: Dir.rtl;"), "previous: points right (›) in Hebrew");
        assert!(src.contains("PagerButton { points-right: !Dir.rtl;"), "next: points left (‹) in Hebrew");
    }

    /// The Details disclosure is one hit target: the label, the chevron and their padding sit under ONE TouchArea that
    /// fills the box and is at least 32 px tall (clicking the word or the chevron in Hebrew once only hovered it, because
    /// the target was a smaller Button inside a 32 px row). The card uses it, not a Button; the ring is keyboard-only.
    /// the one primary button of an Event-over card (state 3) reads "Close" / "סגירה", not Acknowledge;
    /// every other state keeps "Acknowledge" / "אישור". The label is also the button's accessible name, and Esc runs the
    /// same close (`Cmd::Ack("")`) for a shown card in any state.
    #[test]
    fn an_event_over_card_says_close_not_acknowledge() {
        let app = include_str!("../ui/app.slint").replace("\r\n", "\n");
        assert!(app.contains("ack-label: root.popup-state == 3 ? L.card-close : L.popup-ack;"), "state 3 uses card.close");
        let comps = include_str!("../ui/components.slint").replace("\r\n", "\n");
        let button = &comps[comps.find("export component Button").unwrap()..];
        assert!(button[..button.find("\n}\n").unwrap()].contains("accessible-label: label;"), "the button's accessible name is its label");
        assert!(comps.contains("Button { label: ack-label; kind: 2; clicked => { root.ack(); } }"), "the card's primary button shows ack-label");
        use warroom_core::{i18n::tr, Lang};
        assert_eq!((tr(Lang::En, "card.close"), tr(Lang::He, "card.close")), ("Close".to_string(), "סגירה".to_string()));
        assert_eq!((tr(Lang::En, "popup.ack"), tr(Lang::He, "popup.ack")), ("Acknowledge".to_string(), "אישור".to_string()));
        // Esc on a shown card sends the same close as the button
        let src = include_str!("main.rs");
        let esc = &src[src.find("\"esc\" => {").unwrap()..];
        assert!(esc[..esc.find("_ => {}").unwrap()].contains("Cmd::Ack(String::new())"), "Esc acknowledges / closes the shown card");
    }

    #[test]
    fn startup_migrates_the_old_settings_file_and_removes_the_tile_cache() {
        let dir = std::env::temp_dir().join(format!("warroom-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tile-cache/7/80")).unwrap();
        std::fs::write(dir.join("tile-cache/7/80/52.png"), b"x").unwrap();
        std::fs::write(dir.join("settings.json"), br#"{"lang":"he","offlineTiles":true}"#).unwrap();
        assert_eq!(load_settings(&dir).lang, Lang::He);
        let text = std::fs::read_to_string(dir.join("settings.json")).unwrap();
        assert!(!text.contains("offlineTiles"), "the retired key is gone from the file: {text}");
        assert!(!dir.join("tile-cache").exists(), "the tile cache is gone");
        // The second start has nothing to do and reads the same settings.
        assert_eq!(load_settings(&dir).lang, Lang::He);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_map_makes_no_network_requests_and_no_tile_code_or_setting_is_left() {
        let root = env!("CARGO_MANIFEST_DIR");
        let read = |p: &str| std::fs::read_to_string(format!("{root}/{p}")).unwrap_or_else(|e| panic!("{p}: {e}"));
        // The map's own files reach for no network and no disk.
        for file in ["src/map.rs", "src/vmap.rs", "src/mapdata.rs", "src/marks.rs"] {
            let full = read(file);
            let text = full.split("#[cfg(test)]").next().unwrap_or("");
            for bad in ["http://", "https://", "ureq", "TcpStream", "std::net", "std::fs", "tile_"] {
                assert!(!text.contains(bad), "{file} mentions {bad}");
            }
        }
        // The one HTTP client (ureq) is for the optional news reader and is used in news.rs alone; the alert path, the
        // map and the rest of the program reach for none. No other HTTP client is a dependency.
        let cargo = read("Cargo.toml");
        for dep in ["reqwest", "hyper", "isahc", "attohttpc", "curl"] {
            assert!(!cargo.contains(&format!("\n{dep} ")) && !cargo.contains(&format!("\n{dep}=")), "Cargo.toml depends on {dep}");
        }
        for entry in std::fs::read_dir(format!("{root}/src")).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".rs") && name != "news.rs" {
                let text = std::fs::read_to_string(entry.path()).unwrap();
                let code = if name == "main.rs" { text.split("fn the_map_makes_no_network_requests").next().unwrap_or("").to_string() } else { text };
                assert!(!code.contains("ureq::"), "{name} uses the HTTP client: only news.rs may");
            }
        }
        // and news is off unless the operator switches it on
        assert!(!news::Config::default().enabled);
        // The tile setting, its strings, its toggle and its env var are gone from the UI and the catalog.
        let sources = [read("ui/app.slint"), read("src/labels.rs"), read("src/main.rs").split("fn retire_tile_cache").next().unwrap_or("").to_string()];
        for text in &sources {
            for bad in ["settings-tiles", "set-tiles", "tiles_note", "settings.tiles", "offline_tiles", "WARROOM_TILES_DIR", "settings.map\"", "map-caption"] {
                assert!(!text.contains(bad), "a source still mentions {bad}");
            }
        }
        let i18n = std::fs::read_to_string(format!("{root}/../warroom-core/src/i18n.rs")).unwrap();
        assert!(!i18n.contains("settings.tiles") && !i18n.contains("\"settings.map\""));
    }

    #[test]
    fn the_details_label_chevron_and_padding_are_one_touch_area_at_least_32_tall() {
        let src = include_str!("../ui/components.slint").replace("\r\n", "\n");
        let start = src.find("export component DetailsToggle").expect("DetailsToggle");
        let body = &src[start..src[start..].find("\n}\n").map(|e| start + e).unwrap()];
        assert_eq!(body.matches("TouchArea").count(), 1, "one TouchArea for the whole control");
        assert!(body.contains("min-height: 32px;"), "at least 32 px tall");
        assert!(!body.contains("Button"), "no inner Button with its own smaller hit area");
        assert!(body.contains("Path {"), "the chevron is drawn, not a bidi-mirrored glyph");
        assert!(body.contains("show: fs.has-focus && fs.kb;"), "focus ring on keyboard focus only");
        let ta = body.find("ta := TouchArea").unwrap();
        assert!(ta > body.find("row := FlexboxLayout").unwrap(), "the TouchArea is above the label and chevron");
        assert!(src.contains("DetailsToggle { label: details-label; open: details-open;"), "the card uses it");
        assert!(!src.contains("details-label + (details-open"), "no Button with a glyph chevron for Details");
    }

    /// The tab order lives in app.slint (items, page ids, Ctrl+N positions); this pins it so a
    /// reorder cannot leave a shortcut or a page pointing at the wrong tab.
    #[test]
    fn the_tabs_are_live_rules_history_simulator_settings_in_every_place_that_names_them() {
        let src = include_str!("../ui/app.slint").replace("\r\n", "\n");
        assert!(
            src.contains("items: [L.nav-live, L.nav-rules, L.nav-history, L.nav-sim, L.nav-settings];"),
            "tab labels, the simulator always among them"
        );
        // page ids: 3 simulator, 4 settings
        assert!(src.contains("if root.page == 4: settings-sv := ScrollView {"));
        assert!(src.contains("if root.page == 3: sim-page := Rectangle {"));
        // Ctrl+1..5 are tab positions; Ctrl+, is Settings
        for line in [
            "if (e.text == \"3\") { root.go(2); return accept; }",
            "if (e.text == \"4\") { root.go(3); return accept; }",
            "if (e.text == \"5\") { root.go(4); return accept; }",
            "if (e.text == \",\") { root.go(4); return accept; }",
        ] {
            assert!(src.contains(line), "{line}");
        }
        assert!(src.contains("picked(i) => { root.go(i); }"));
        assert!(src.contains("selected: root.page;"));
        assert!(!src.contains("sim-enabled"), "no tab is gated");
    }

    #[test]
    fn the_map_has_no_shapes_when_the_board_is_empty() {
        assert!(map_cities(&[], 1_000, false, -1, -1.0).is_empty());
        let mut board = ActiveBoard::default();
        board.apply_alert(&board_alert(ThreatKind::RedAlert, vec![board_city(1), board_city(2)], 1_000));
        let live: Vec<_> = board.cities().cloned().collect();
        let painted = map_cities(&live, 1_500, false, -1, -1.0);
        assert_eq!(painted.len(), 2);
        assert!(painted.iter().all(|c| c.state == 0));
        // all clear: the places stay as "event over" for the hold, then the board and the map are empty
        board.apply_alert(&board_alert(ThreatKind::AllClear, vec![board_city(1), board_city(2)], 2_000));
        let held: Vec<_> = board.cities().cloned().collect();
        assert!(map_cities(&held, 2_500, false, -1, -1.0).iter().all(|c| c.state == 3), "only event over is left");
        assert!(board.expire(2_000 + warroom_core::CLEAR_HOLD_MS));
        let gone: Vec<_> = board.cities().cloned().collect();
        assert!(map_cities(&gone, 2_000 + warroom_core::CLEAR_HOLD_MS, false, -1, -1.0).is_empty());
        // the stale timeout empties the map too
        let mut board = ActiveBoard::default();
        board.apply_alert(&board_alert(ThreatKind::RedAlert, vec![board_city(7)], 1_000));
        assert!(board.expire(1_000 + warroom_core::STALE_MS));
        assert_eq!(board.cities().count(), 0);
    }

    #[test]
    fn a_feed_row_with_several_cities_frames_all_of_them() {
        let polys = PolygonSet::default();
        let spots = vec![(1, 31.0, 34.5), (2, 33.0, 35.5)];
        let one = target_for("1", &polys, &spots, false, 800.0, 600.0, 1.0, None);
        let both = target_for("1,2", &polys, &spots, false, 800.0, 600.0, 1.0, None);
        assert!(both.zoom < one.zoom, "two far apart cities need a wider frame");
        assert!((both.lat - 32.0).abs() < 0.2, "centred between them: {}", both.lat);
        // junk is not a place: fall back to home
        let junk = target_for("x,y", &polys, &spots, false, 800.0, 600.0, 1.0, None);
        assert!((junk.zoom - map::HOME_ZOOM).abs() < 1e-9);
    }
}

/// Runtime connection state (3 up, 2 reconnecting, 1 connecting, 0 down) to the
/// design's order: 0 connected, 1 connecting, 2 reconnecting, 3 offline.
fn ui_conn_state(runtime_state: u8) -> i32 {
    match runtime_state {
        3 => 0,
        1 => 1,
        2 => 2,
        _ => 3,
    }
}

fn connected_label(lang: Lang, source: Option<FeedSource>) -> String {
    match source {
        Some(FeedSource::Direct) => tr(lang, "status.connected_direct"),
        Some(FeedSource::Relay) => tr(lang, "status.connected_relay"),
        None => tr(lang, "status.connected"),
    }
}

fn conn_label(
    lang: Lang,
    conn: i32,
    backoff_ms: u64,
    source: Option<FeedSource>,
    relay_source_down: bool,
) -> String {
    if conn == 0 {
        return connected_label(lang, source);
    }
    if relay_source_down {
        return tr(lang, "status.relay_source_down");
    }
    match conn {
        1 => tr(lang, "status.connecting"),
        2 => tr(lang, "status.reconnecting").replace("{s}", &backoff_ms.div_ceil(1000).to_string()),
        _ => tr(lang, "status.disconnected"),
    }
}

/// What the card shows beyond the alert's own text.
struct CardView {
    state: i32,
    /// The threat-only headline; the places are the list below it.
    headline: String,
    todo: String,
    /// the names that fit (matched first), the "+N more" tail, the text lines they take, their spoken form, and the control text.
    names: Vec<sidebar::CardName>,
    tail: String,
    lines: usize,
    names_a11y: String,
    where_text: String,
    top: Option<sidebar::TopPlace>,
    /// The sidebar row this card's event is: what the affected button opens.
    key: String,
    rockets: bool,
    /// The threat the card speaks about (see `sidebar::card_threat`).
    threat: ThreatKind,
    badge: String,
}

/// First and last alert time (anchor) over the card's places that the rule which triggered the pop-up matches.
/// None when the rule is unknown or no place of the card matches it: the card then keeps the event's own span.
/// A rule switched off after the alert still counts: it is the rule that opened the card.
fn matched_when_span(
    alert: &warroom_core::Alert,
    live: &[&warroom_core::ActiveCity],
    places: &[sidebar::PlaceIn<'_>],
    rules: &[warroom_core::PriorityRule],
) -> Option<(i64, i64)> {
    let rule = rules.iter().find(|r| Some(r.id.as_str()) == alert.matched_rule_id.as_deref())?;
    let limited = !rule.city_ids.is_empty() || !rule.area_codes.is_empty();
    let place_ok = |id: i64, area: i64| !limited || alert.is_nationwide || rule.city_ids.contains(&id) || rule.area_codes.contains(&area);
    let threat_ok = |threat: warroom_core::ThreatKind, drill: bool| {
        !(drill && !rule.match_drills) && (rule.threat_kinds.is_empty() || rule.threat_kinds.contains(&threat))
    };
    let mut span: Option<(i64, i64)> = None;
    let mut add = |ms: i64| {
        span = Some(match span {
            Some((lo, hi)) => (lo.min(ms), hi.max(ms)),
            None => (ms, ms),
        });
    };
    if !live.is_empty() && !alert.is_nationwide {
        for c in live {
            if place_ok(c.city_id, c.area) && threat_ok(c.threat, c.is_drill) {
                add(c.anchor_ms);
            }
        }
    } else if threat_ok(alert.threat, alert.is_drill) {
        for p in places {
            if place_ok(p.id, p.area) {
                add(p.stamp_ms);
            }
        }
    }
    span
}

fn card_view(
    alert: &warroom_core::Alert,
    state: &runtime::ViewState,
    lang: Lang,
    now_ms: i64,
    cities: &warroom_core::CityIndex,
    all_events: &[sidebar::Event<'_>],
    rules: &[warroom_core::PriorityRule],
) -> CardView {
    use std::borrow::Cow;
    use warroom_core::AlertClass;
    let names = sidebar::AreaNames::new(cities, lang);
    let ids: std::collections::HashSet<i64> = alert.cities.iter().map(|c| c.id).collect();
    let early_alert = alert.threat.alert_class() == AlertClass::Preemptive;
    // The places of the event this alert belongs to (the sidebar row: every alert of its threat
    // within the grouping window), by the same order as the sidebar; an alert that has left the
    // board shows its catalog places in its last state.
    let events: &[sidebar::Event<'_>] = if alert.is_nationwide { &[] } else { all_events };
    let event = events
        .iter()
        .find(|e| e.cities.iter().any(|c| c.alert_id == alert.id))
        .or_else(|| events.iter().find(|e| e.cities.iter().any(|c| ids.contains(&c.city_id))));
    let live: Vec<&warroom_core::ActiveCity> = event.map(|e| e.cities.clone()).unwrap_or_default();
    let places: Vec<sidebar::PlaceIn<'_>> = match (alert.is_nationwide, state.nationwide.as_ref()) {
        (true, Some(nat)) => sidebar::places_of_nationwide(nat, cities, &names, now_ms, lang),
        (true, None) => Vec::new(),
        _ if !live.is_empty() => sidebar::places_of_cities(live.iter().copied(), now_ms, lang, &names),
        _ => {
            let anchor = warroom_core::board::window_anchor(alert.receipt_ms, alert.time_ms);
            alert
                .cities
                .iter()
                .map(|c| sidebar::PlaceIn {
                    id: c.id,
                    name: Cow::Borrowed(c.display(lang)),
                    area: names.norm(c.area, c.id),
                    state: if early_alert { 1 } else { 3 },
                    priority: alert.priority,
                    stamp_ms: anchor,
                    countdown_s: c.countdown,
                    drill: alert.is_drill,
                    matched: false,
                    by_area: false,
                })
                .collect()
        }
    };
    let mut others = sidebar::card_others(&places, &names, lang, alert.is_nationwide);
    // The "when" line: the first and last alert time over the places the rule that opened this card matched, not
    // over every place of the event (an unrelated city of the same batch may have alerted later).
    let when_span = matched_when_span(alert, &live, &places, rules);
    if let (Some((lo, hi)), Some(top)) = (when_span, others.top.as_mut()) {
        top.first_ms = lo;
        top.last_ms = hi;
    }
    let st = match others.top {
        Some(t) => t.state,
        None if early_alert => 1,
        None => 3,
    };
    let key = if alert.is_nationwide {
        "country".to_string()
    } else {
        event.map(|e| e.key.to_string()).unwrap_or_else(|| alert.id.clone())
    };
    let upgraded = state
        .active
        .iter()
        .any(|c| ids.contains(&c.city_id) && c.upgraded_at_ms.is_some_and(|u| now_ms < u + warroom_core::UPGRADE_BADGE_MS));
    let board_threat = others.top.and_then(|t| live.iter().find(|c| c.city_id == t.id).map(|c| c.threat));
    let threat = sidebar::card_threat(alert.threat, st, board_threat);
    CardView {
        state: st,
        headline: sidebar::card_headline(lang, st, threat),
        todo: sidebar::card_todo(lang, st, threat),
        names_a11y: {
            let list = others.names.iter().map(|n| n.text.as_str()).collect::<Vec<_>>().join(", ");
            if others.tail.is_empty() { list } else if list.is_empty() { others.tail.clone() } else { format!("{list}, {}", others.tail) }
        },
        names: std::mem::take(&mut others.names),
        tail: std::mem::take(&mut others.tail),
        lines: others.lines,
        where_text: std::mem::take(&mut others.where_text),
        top: others.top,
        key,
        rockets: threat == warroom_core::ThreatKind::RedAlert,
        threat,
        badge: if upgraded { tr(lang, "state.upgraded") } else { String::new() },
    }
}

#[cfg(test)]
mod health_tests {
    use super::*;

    #[test]
    fn the_feed_strip_shows_after_a_minute_down_and_the_header_says_when_a_connected_feed_is_quiet() {
        assert_eq!(feed_words(Lang::En, 0, 3_000), (String::new(), String::new()), "connected and heard: nothing to say");
        assert_eq!(feed_words(Lang::En, 59_000, 59_000).0, "", "a short drop is the header's business (Reconnecting)");
        assert_eq!(feed_words(Lang::En, 75_000, 75_000).0, "No connection to the alert feed for 75 s. Alerts are NOT arriving.");
        assert_eq!(feed_words(Lang::En, 7 * 60_000 + 5_000, 0).0, "No connection to the alert feed for 7 min. Alerts are NOT arriving.");
        assert_eq!(feed_words(Lang::En, 0, 31_000).1, "Connected \u{b7} no reply for 31 s");
        assert!(feed_words(Lang::He, 75_000, 0).0.contains("75"));
    }
}

#[cfg(test)]
mod rules_kbd_tests;

#[cfg(test)]
mod earlier_list_tests {
    use super::*;

    #[test]
    fn earlier_keeps_only_fifty_rows_and_a_nationwide_alert_on_the_board_is_not_earlier() {
        let feed: Vec<_> = (0..80).map(|n| earlier_tests::group(&[&format!("עיר{n}")], true)).collect();
        assert_eq!(earlier_groups(&feed, &[], false, 0).len(), EARLIER_ROWS);
        let mut nationwide = earlier_tests::group(&["ברחבי הארץ"], false);
        nationwide.is_nationwide = true;
        let only = [nationwide];
        assert_eq!(earlier_groups(&only, &[], true, 0).len(), 0);
        assert_eq!(earlier_groups(&only, &[], false, 0).len(), 1);
    }
}

#[cfg(test)]
mod earlier_tests {
    use super::*;

    pub(super) fn group(he: &[&str], ended: bool) -> warroom_core::FeedGroup {
        warroom_core::FeedGroup {
            id: he.join("|"),
            names_he: he.iter().map(|s| s.to_string()).collect(),
            names_en: Vec::new(),
            is_nationwide: false,
            threat: ThreatKind::RedAlert,
            priority: warroom_core::AlertPriority::High,
            first_ms: 1,
            last_ms: 1,
            count: 1,
            ended,
            ended_ms: ended.then_some(2),
            stale: false,
        }
    }

    fn active(he: &str) -> warroom_core::ActiveCity {
        warroom_core::ActiveCity {
            city_id: 1,
            he: he.into(),
            en: String::new(),
            area: 1,
            lat: 0.0,
            lng: 0.0,
            countdown_s: 30,
            threat: ThreatKind::RedAlert,
            priority: warroom_core::AlertPriority::High,
            class: warroom_core::AlertClass::Active,
            alert_id: "a".into(),
            receipt_ms: 1,
            remove_ms: 10,
            is_drill: false,
            anchor_ms: 1,
            vivid_end_ms: 30_001,
            upgraded_at_ms: None,
            cleared_at_ms: None,
            matched: false,
            matched_by_area: false,
            matched_rule: String::new(),
        }
    }

    #[test]
    fn an_event_with_a_city_still_on_the_board_is_not_earlier() {
        let feed = vec![group(&["חיפה", "אילת"], false), group(&["לוד"], false), group(&["עכו"], true)];
        let kept = earlier_groups(&feed, &[active("אילת")], false, 0);
        let names: Vec<&str> = kept.iter().map(|g| g.names_he[0].as_str()).collect();
        assert_eq!(names, ["לוד", "עכו"]);
        // once the board is empty every event is Earlier
        assert_eq!(earlier_groups(&feed, &[], false, 0).len(), 3);
    }

    #[test]
    fn an_event_over_is_listed_once_during_its_hold_and_moves_to_earlier_after_it() {
        // `group(.., true)` ended at ms 2
        let feed = vec![group(&["עכו"], true)];
        let mut held = active("עכו");
        held.cleared_at_ms = Some(2);
        assert!(earlier_groups(&feed, &[held.clone()], false, 10_000).is_empty());
        assert_eq!(earlier_groups(&feed, &[held], false, 2 + warroom_core::model::CLEAR_HOLD_MS).len(), 1);
    }
}

/// Show a folder in the OS file manager.
fn open_folder(path: &Path) {
    #[cfg(windows)]
    let program = "explorer";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let program = "xdg-open";
    let _ = std::process::Command::new(program).arg(path).spawn();
}

#[cfg(test)]
mod popup_when_tests {
    use super::*;
    use warroom_core::{ActiveCity, AlertClass, AlertPriority, ThreatKind};

    fn city(id: i64, area: i64, anchor_ms: i64) -> ActiveCity {
        ActiveCity {
            city_id: id,
            he: format!("עיר {id}"),
            en: format!("City {id}"),
            area,
            lat: 0.0,
            lng: 0.0,
            countdown_s: 90,
            threat: ThreatKind::RedAlert,
            priority: AlertPriority::High,
            class: AlertClass::Active,
            alert_id: format!("a{id}"),
            receipt_ms: anchor_ms,
            remove_ms: anchor_ms + 10_000_000,
            is_drill: false,
            anchor_ms,
            vivid_end_ms: anchor_ms + 90_000,
            upgraded_at_ms: None,
            cleared_at_ms: None,
            matched: false,
            matched_by_area: false,
            matched_rule: String::new(),
        }
    }

    fn alert(rule: &str) -> warroom_core::Alert {
        warroom_core::Alert {
            id: "a1".into(),
            notification_id: None,
            time_ms: 0,
            receipt_ms: 0,
            threat: ThreatKind::RedAlert,
            feed_id: Some(0),
            city_names_he: Vec::new(),
            cities: Vec::new(),
            is_drill: false,
            is_nationwide: false,
            system_text: None,
            priority: AlertPriority::High,
            matched_rule_id: Some(rule.into()),
        }
    }

    #[test]
    fn popup_time_uses_the_latest_matched_city_and_follows_newer_matched_alerts() {
        let mut rule = warroom_core::seed_rules().remove(0);
        rule.id = "home".into();
        rule.city_ids = vec![1, 2];
        rule.area_codes = Vec::new();
        rule.threat_kinds = Vec::new();
        rule.match_drills = false;
        rule.enabled = true;
        let rules = vec![rule];
        let a = alert("home");
        let m = 60_000;
        let b = 1_700_000_000_000;
        // City 1 (matched) alerted at 0; city 9 (not matched, same event group) alerted 4 min later.
        let mut live = vec![city(1, 10, b), city(9, 20, b + 4 * m)];
        let refs: Vec<&ActiveCity> = live.iter().collect();
        assert_eq!(matched_when_span(&a, &refs, &[], &rules), Some((b, b)));
        // A second matched city alerts at 2 min: the latest matched time is 2 min, still not the unmatched 4 min.
        live.push(city(2, 10, b + 2 * m));
        let refs: Vec<&ActiveCity> = live.iter().collect();
        assert_eq!(matched_when_span(&a, &refs, &[], &rules), Some((b, b + 2 * m)));
        // A newer matching alert for city 1 at 6 min moves the time forward.
        live[0].anchor_ms = b + 6 * m;
        let refs: Vec<&ActiveCity> = live.iter().collect();
        assert_eq!(matched_when_span(&a, &refs, &[], &rules), Some((b + 2 * m, b + 6 * m)));
        // The relative age counts from that latest matched time.
        let now = b + 6 * m + 30_000;
        let (text, _) = sidebar::card_when(Lang::En, b + 2 * m, b + 6 * m, now);
        assert!(text.contains("just now"), "{text}");
        let (old, _) = sidebar::card_when(Lang::En, b, b, b + 5 * m);
        assert!(old.contains("5 min ago"), "{old}");
        // Unknown rule: no span, the card keeps the event's own.
        assert_eq!(matched_when_span(&alert("gone"), &refs, &[], &rules), None);
    }
}

/// Playback part ids used by the editor: 0 sound, 1 alert type, 2 place names.
pub fn part_index(p: warroom_core::Part) -> i32 {
    match p {
        warroom_core::Part::Sound => 0,
        warroom_core::Part::AlertType => 1,
        warroom_core::Part::Places => 2,
    }
}

pub fn part_from_index(i: i32) -> warroom_core::Part {
    match i {
        1 => warroom_core::Part::AlertType,
        2 => warroom_core::Part::Places,
        _ => warroom_core::Part::Sound,
    }
}

pub fn playback_order_from_ui(ui: &AppWindow) -> Vec<warroom_core::Part> {
    use slint::Model;
    let raw: Vec<warroom_core::Part> = ui.get_rule_playback_order().iter().map(part_from_index).collect();
    warroom_core::normalize_playback_order(&raw)
}

pub fn custom_sound_name(_id: &str) -> Option<String> { None }

/// Duration of an audio file, or None when it cannot be decoded.
fn clip_duration(path: &std::path::Path) -> Option<std::time::Duration> {
    use rodio::Source;
    let f = std::fs::File::open(path).ok()?;
    rodio::Decoder::try_from(f).ok()?.total_duration()
}

fn sounds_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    find_dir(&sound_candidates(exe.parent()?))
}

/// The playback parts of the rule draft in the editor, with how long each part lasts (spec 27.4).
/// Same order and the same 350 ms pause between the alert type and the place names as a live alert.
fn preview_parts(ui: &AppWindow, settings: &warroom_core::AppSettings, cities: &warroom_core::CityIndex) -> Vec<(warroom_core::Part, audio::SeqPart, std::time::Duration)> {
    use audio::{SeqPart, Spoken};
    let mut rule = rules_ui::new_rule(String::new());
    apply_form(ui, &mut rule);
    let dir = sounds_dir();
    let alert_sound = settings.alert_sound.clone();
    let mut out = Vec::new();
    let order = playback_order_from_ui(ui);
    let mut prev_type = false;
    for part in order {
        match part {
            warroom_core::Part::Sound if rule.play_sound => {
                let steps: Vec<warroom_core::SoundPlay> = steps_from_ui(ui)
                    .into_iter()
                    .map(|st| warroom_core::SoundPlay { sound_id: st.sound.unwrap_or_else(|| alert_sound.clone()), repeat: st.repeat, pause_s: st.pause_s })
                    .collect();
                let mut d = std::time::Duration::ZERO;
                for st in &steps {
                    let len = sound_file(&st.sound_id).and_then(|p| clip_duration(&p)).unwrap_or(std::time::Duration::from_secs(2));
                    d += len * u32::from(st.repeat.max(1)) + std::time::Duration::from_secs(u64::from(st.pause_s));
                }
                out.push((part, SeqPart::Sound(steps), d));
                prev_type = false;
            }
            warroom_core::Part::AlertType if rule.announce_alert_type => {
                let kind = rule.threat_kinds.first().copied().unwrap_or(warroom_core::ThreatKind::RedAlert);
                if let Some(clip) = warroom_core::sounds::alert_type_clip(kind, false) {
                    let d = dir.as_ref().and_then(|d| audio::builtin_clip_path(d, clip)).and_then(|p| clip_duration(&p)).unwrap_or(std::time::Duration::from_secs(1));
                    out.push((part, SeqPart::Clips(vec![Spoken::Builtin(clip.to_string())]), d));
                    prev_type = true;
                }
            }
            warroom_core::Part::Places if rule.announce_cities => {
                if let Some(dir) = dir.as_ref() {
                    if let Some(id) = preview_place(&rule, cities, dir) {
                        let files = audio::city_clips(dir, &[id]);
                        let d: std::time::Duration = files.iter().filter_map(|p| clip_duration(p)).sum();
                        if prev_type {
                            out.push((part, SeqPart::Gap(audio::TYPE_TO_PLACES_GAP), audio::TYPE_TO_PLACES_GAP));
                        }
                        out.push((part, SeqPart::Clips(files.into_iter().map(Spoken::File).collect()), d));
                    }
                }
                prev_type = false;
            }
            _ => {}
        }
    }
    out
}

/// The sample place for Preview: the displayed sample place when it has a recording, else the first recorded place
/// of the rule, else Haifa, else any recorded place.
fn preview_place(rule: &warroom_core::PriorityRule, cities: &warroom_core::CityIndex, dir: &std::path::Path) -> Option<i64> {
    let has = |id: i64| dir.join("cities").join(format!("{id}.mp3")).is_file();
    let mut candidates: Vec<i64> = rule.city_ids.clone();
    for area in &rule.area_codes {
        if let Some(c) = cities.cities().iter().find(|c| c.area == *area) {
            candidates.push(c.id);
        }
    }
    if let Some(id) = candidates.iter().copied().find(|id| has(*id)) {
        return Some(id);
    }
    let haifa = cities.by_hebrew("חיפה").or_else(|| cities.cities().iter().find(|c| c.he.starts_with("חיפה"))).map(|c| c.id);
    if let Some(id) = haifa.filter(|id| has(*id)) {
        return Some(id);
    }
    cities.cities().iter().map(|c| c.id).find(|id| has(*id))
}

/// Stop a running playback preview (an edit, a rule switch, leaving the editor). A live alert is not touched.
pub fn stop_rule_preview(ui: &AppWindow) {
    if !ui.get_rule_preview_playing() {
        return;
    }
    PREVIEW_AUDIO.with(|a| {
        if let Some(tx) = a.borrow().as_ref() {
            let _ = tx.send(audio::AudioCmd::StopPreview);
        }
    });
    PREVIEW_GEN.with(|g| g.set(g.get() + 1));
    ui.set_rule_preview_playing(false);
    ui.set_rule_preview_part(-1);
}

#[derive(Clone, Copy, Debug)]
pub enum AddTarget {
    RuleStep(usize),
    Settings(i32),
}

/// Native single-file dialog filtered to MP3 and WAV. None when cancelled or no dialog is available.
fn choose_audio_file(lang: Lang) -> Option<PathBuf> {
    let title = tr(lang, "mysounds.add");
    let filter = tr(lang, "mysounds.filter");
    #[cfg(target_os = "windows")]
    {
        let script = format!(
            "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.OpenFileDialog; $d.Filter = '{filter}|*.mp3;*.wav'; $d.Title = '{title}'; if ($d.ShowDialog() -eq 'OK') {{ [Console]::OutputEncoding = [Text.Encoding]::UTF8; Write-Output $d.FileName }}"
        );
        let out = std::process::Command::new("powershell").args(["-NoProfile", "-STA", "-Command", &script]).output().ok()?;
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return (!p.is_empty()).then(|| PathBuf::from(p));
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!("POSIX path of (choose file with prompt \"{title}\" of type {{\"mp3\", \"wav\"}})");
        let out = std::process::Command::new("osascript").args(["-e", &script]).output().ok()?;
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return (!p.is_empty()).then(|| PathBuf::from(p));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let out = std::process::Command::new("zenity")
            .args(["--file-selection", &format!("--title={title}"), &format!("--file-filter={filter} | *.mp3 *.wav *.MP3 *.WAV")])
            .output()
            .ok()?;
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return (!p.is_empty()).then(|| PathBuf::from(p));
    }
    #[allow(unreachable_code)]
    None
}

/// "Add a sound…": pick a file, import it, and select it in the picker that asked.
fn add_sound_flow(ui: &AppWindow, data: &std::path::Path, target: AddTarget, lang: Lang, settings_for_sounds: &Rc<RefCell<AppSettings>>) -> Option<custom_sounds::CustomSound> {
    let path = choose_audio_file(lang)?;
    match custom_sounds::import(data, &path) {
        Ok((sound, _)) => {
            show_sounds(ui, &settings_for_sounds.borrow(), lang);
            match target {
                AddTarget::RuleStep(i) => {
                    let mut steps = steps_from_ui(ui);
                    if rules_ui::edit_steps(&mut steps, rules_ui::StepEdit::Sound(i, Some(sound.id.clone()))) {
                        steps_to_ui(ui, &steps);
                    }
                }
                AddTarget::Settings(_) => {}
            }
            refresh_my_sounds(ui, data, lang);
            Some(sound)
        }
        Err(e) => {
            ui.set_sound_status(tr(lang, e.key()).into());
            None
        }
    }
}

/// Push the My sounds list to Settings.
fn refresh_my_sounds(ui: &AppWindow, data: &std::path::Path, lang: Lang) {
    let rows: Vec<MySoundRow> = custom_sounds::load(data)
        .into_iter()
        .map(|s| MySoundRow {
            id: s.id.into(),
            name: s.name.into(),
            duration: custom_sounds::duration_text(s.duration_ms).into(),
        })
        .collect();
    let _ = lang;
    ui.set_my_sounds(ModelRc::new(VecModel::from(rows)));
}

/// Rules (saved, including disabled) that use a custom sound in any step, counted once each.
fn rules_using(rules: &[PriorityRule], id: &str) -> usize {
    rules.iter().filter(|r| r.sound_steps().iter().any(|s| s.sound.as_deref() == Some(id))).count()
}

fn settings_using(s: &AppSettings, id: &str) -> bool {
    s.alert_sound == id || s.baseline_sound == id || s.all_clear_sound == id
}

fn delete_confirm_text(lang: Lang, name: &str, rules: usize, settings: bool) -> String {
    let q = |k: &str| tr(lang, k).replace("{name}", name).replace("{n}", &rules.to_string());
    let he = lang == Lang::He;
    let mut t = match (rules, settings) {
        (0, true) => q(if he { "mysounds.del.settings" } else { "mysounds.del.settings" }),
        (1, _) => q("mysounds.del.one"),
        _ => q("mysounds.del.many"),
    };
    if rules > 0 && settings {
        t.push(' ');
        t.push_str(&tr(lang, "mysounds.del.also_settings"));
    }
    t
}

/// Replace a deleted custom sound everywhere: rule steps become the default sound, Settings return to their defaults.
fn forget_custom_sound(rules: &mut [PriorityRule], s: &mut AppSettings, id: &str) {
    for r in rules.iter_mut() {
        let mut steps = r.sound_steps();
        let mut changed = false;
        for st in steps.iter_mut() {
            if st.sound.as_deref() == Some(id) {
                st.sound = None;
                changed = true;
            }
        }
        if changed {
            r.set_sound_steps(steps);
        }
    }
    if s.alert_sound == id {
        s.alert_sound = "threat0".into();
    }
    if s.baseline_sound == id {
        s.baseline_sound = "early_warning".into();
    }
    if s.all_clear_sound == id {
        s.all_clear_sound = "event_ended".into();
    }
}

/// "New early warning · 05:16" on the card of a live (not cleared) alert when an early warning arrived later
/// for one of its places. Empty otherwise.
fn early_warning_note(alert: &warroom_core::Alert, state: &runtime::ViewState, lang: Lang) -> String {
    use warroom_core::ThreatKind;
    if alert.threat == ThreatKind::EarlyWarning || alert.threat == ThreatKind::AllClear {
        return String::new();
    }
    let ids: std::collections::HashSet<i64> = alert.cities.iter().map(|c| c.id).collect();
    let live_here = state.active.iter().any(|c| ids.contains(&c.city_id) && c.threat != ThreatKind::EarlyWarning && c.cleared_at_ms.is_none());
    if !live_here && !alert.is_nationwide {
        return String::new();
    }
    let latest = state
        .active
        .iter()
        .filter(|c| c.threat == ThreatKind::EarlyWarning && (alert.is_nationwide || ids.contains(&c.city_id)) && c.receipt_ms >= alert.receipt_ms)
        .map(|c| c.receipt_ms)
        .max();
    match latest {
        Some(ms) => tr(lang, "card.new_early").replace("{t}", &clock_hm(ms)),
        None => String::new(),
    }
}
