//! First-run setup UI wiring (SPEC §25, D293).

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use warroom_core::{
    apply_first_run_setup, clear_setup_pending, tr, AppSettings, City, CityIndex, Lang,
    PriorityRule, SetupChoice,
};

use crate::rules_ctl::RulesCtl;
use crate::runtime::Cmd;
use crate::{assets, labels, safety, AppWindow, Hit};

const SEARCH_DEBOUNCE_MS: u64 = 80;
const MAX_HITS: usize = 8;

/// Isolate mixed-language place names with FSI/PDI (U+2068..U+2069) per SPEC §25.6.
fn isolate_name(s: &str) -> String {
    format!("\u{2068}{s}\u{2069}")
}

fn other_lang(lang: Lang) -> Lang {
    match lang {
        Lang::He => Lang::En,
        Lang::En => Lang::He,
    }
}

fn city_subtitle(city: &City, cities: &CityIndex, lang: Lang) -> String {
    let other = city.display(other_lang(lang));
    let area = cities
        .areas()
        .iter()
        .find(|a| a.code == city.area)
        .map(|a| a.display(lang))
        .unwrap_or("");
    match (other.is_empty(), area.is_empty()) {
        (false, false) => format!("{other} · {area}"),
        (false, true) => other.to_string(),
        (true, false) => area.to_string(),
        (true, true) => String::new(),
    }
}

fn to_hit(city: &City, cities: &CityIndex, lang: Lang) -> Hit {
    Hit {
        id: city.id as i32,
        label: SharedString::from(city.display(lang)),
        sub: SharedString::from(city_subtitle(city, cities, lang)),
    }
}

fn run_search(ui: &AppWindow, cities: &CityIndex, lang: Lang, raw_query: &str) {
    let trimmed = raw_query.trim();
    if trimmed.is_empty() {
        ui.set_setup_query_empty(true);
        ui.set_setup_hits(ModelRc::new(VecModel::from(Vec::<Hit>::new())));
        ui.set_setup_nomatch_text(SharedString::default());
        ui.set_setup_hi(0);
        return;
    }
    ui.set_setup_query_empty(false);
    let hits: Vec<Hit> = cities
        .search(trimmed, MAX_HITS)
        .into_iter()
        .map(|c| to_hit(c, cities, lang))
        .collect();
    if hits.is_empty() {
        let msg = tr(lang, "setup.city.nomatch").replace("{q}", &isolate_name(trimmed));
        ui.set_setup_nomatch_text(SharedString::from(msg));
    } else {
        ui.set_setup_nomatch_text(SharedString::default());
    }
    ui.set_setup_hits(ModelRc::new(VecModel::from(hits)));
    ui.set_setup_hi(0);
}

fn refresh_chosen(ui: &AppWindow, cities: &CityIndex, lang: Lang) {
    let id = ui.get_setup_chosen_id();
    if id < 0 {
        return;
    }
    if let Some(city) = cities.by_id(i64::from(id)) {
        let name = city.display(lang);
        let iso = isolate_name(name);
        ui.set_setup_chosen_name(SharedString::from(name));
        ui.set_setup_chosen_sub(SharedString::from(city_subtitle(city, cities, lang)));
        ui.set_setup_chosen_change_a11y(SharedString::from(
            tr(lang, "setup.city.changeA11y").replace("{city}", &iso),
        ));
        ui.set_setup_rules_preview(SharedString::from(
            tr(lang, "setup.city.rules").replace("{city}", &iso),
        ));
    }
}

/// Wire the first-run setup overlay. Returns the debounce timer (caller must keep it alive).
pub fn wire(
    ui: &AppWindow,
    first_run: bool,
    cities: CityIndex,
    rules: Rc<RefCell<Vec<PriorityRule>>>,
    settings: Rc<RefCell<AppSettings>>,
    lang: Rc<RefCell<Lang>>,
    cmd: Option<Sender<Cmd>>,
    rules_ctl: Rc<RulesCtl>,
    data: PathBuf,
) -> Timer {
    let cities_rc = Rc::new(RefCell::new(cities));
    let debounce = Timer::default();
    let search_gen = Rc::new(Cell::new(0u64));
    let pending_query = Rc::new(RefCell::new(String::new()));

    if first_run {
        let init_lang = *lang.borrow();
        ui.set_setup_open(true);
        ui.set_setup_step(0);
        ui.set_setup_lang(if init_lang == Lang::He { 1 } else { 0 });
        ui.set_setup_lang_picked(false);
        ui.set_setup_chosen_id(-1);
        ui.set_setup_mute_unmatched(false);
        ui.set_setup_catalog_error(cities_rc.borrow().is_empty());
        ui.set_setup_catalog_loading(false);
        ui.set_setup_save_error(SharedString::default());
        ui.set_setup_saving(false);

        // Optional headless screenshot preview hook (inert unless WARROOM_SETUP_PREVIEW is set).
        if let Ok(mode) = std::env::var("WARROOM_SETUP_PREVIEW") {
            apply_preview_mode(ui, &cities_rc.borrow(), &lang, &mode);
        }
    }

    // Screen 1: live language pick
    {
        let ui_w = ui.as_weak();
        let lang_c = lang.clone();
        let cities_c = cities_rc.clone();
        ui.on_setup_pick_lang(move |v| {
            let Some(ui) = ui_w.upgrade() else { return };
            let next = if v == 1 { Lang::He } else { Lang::En };
            *lang_c.borrow_mut() = next;
            ui.set_setup_lang(v);
            ui.set_setup_lang_picked(true);
            ui.set_rtl(next.is_rtl());
            ui.set_lang_rev(ui.get_lang_rev() + 1);
            labels::apply_labels(&ui, next);
            // Update Screen 2 strings if the user went Back from Screen 2.
            let q = ui.get_setup_query().to_string();
            run_search(&ui, &cities_c.borrow(), next, &q);
            refresh_chosen(&ui, &cities_c.borrow(), next);
        });
    }

    // Screen 1 -> Screen 2
    {
        let ui_w = ui.as_weak();
        ui.on_setup_next(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            ui.set_setup_lang_picked(true);
            ui.set_setup_step(1);
        });
    }

    // Screen 2 -> Screen 1 (keep chosen city, query, and mute toggle in memory)
    {
        let ui_w = ui.as_weak();
        ui.on_setup_back(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            ui.set_setup_save_error(SharedString::default());
            ui.set_setup_step(0);
        });
    }

    // Screen 2: 80ms debounced search with stale-result generation guard
    {
        let ui_w = ui.as_weak();
        let cities_c = cities_rc.clone();
        let lang_c = lang.clone();
        let gen_c = search_gen.clone();
        let pq_c = pending_query.clone();
        let ui_w2 = ui.as_weak();
        let cities_c2 = cities_rc.clone();
        let lang_c2 = lang.clone();
        let gen_c2 = search_gen.clone();
        let pq_c2 = pending_query.clone();
        let debounce_handle = Rc::new(debounce);
        let debounce_cb = debounce_handle.clone();

        ui.on_setup_search(move |q| {
            let Some(ui) = ui_w.upgrade() else { return };
            let next_gen = gen_c.get().wrapping_add(1);
            gen_c.set(next_gen);
            let s = q.to_string();
            *pq_c.borrow_mut() = s.clone();
            if s.trim().is_empty() {
                debounce_cb.stop();
                run_search(&ui, &cities_c.borrow(), *lang_c.borrow(), "");
                return;
            }
            let ui_t = ui_w2.clone();
            let cities_t = cities_c2.clone();
            let lang_t = lang_c2.clone();
            let gen_t = gen_c2.clone();
            let pq_t = pq_c2.clone();
            let expected = next_gen;
            debounce_cb.start(
                TimerMode::SingleShot,
                Duration::from_millis(SEARCH_DEBOUNCE_MS),
                move || {
                    if gen_t.get() != expected {
                        return; // stale query
                    }
                    let Some(ui) = ui_t.upgrade() else { return };
                    let query = pq_t.borrow().clone();
                    run_search(&ui, &cities_t.borrow(), *lang_t.borrow(), &query);
                },
            );
        });

        // Pick a city from the inline results
        {
            let ui_w = ui.as_weak();
            let cities_c = cities_rc.clone();
            let lang_c = lang.clone();
            ui.on_setup_pick_city(move |id| {
                let Some(ui) = ui_w.upgrade() else { return };
                ui.set_setup_chosen_id(id);
                ui.set_setup_save_error(SharedString::default());
                refresh_chosen(&ui, &cities_c.borrow(), *lang_c.borrow());
            });
        }

        // Change chosen city
        {
            let ui_w = ui.as_weak();
            let cities_c = cities_rc.clone();
            let lang_c = lang.clone();
            ui.on_setup_clear_city(move || {
                let Some(ui) = ui_w.upgrade() else { return };
                ui.set_setup_chosen_id(-1);
                ui.set_setup_query(SharedString::default());
                ui.set_setup_save_error(SharedString::default());
                run_search(&ui, &cities_c.borrow(), *lang_c.borrow(), "");
            });
        }

        // Retry catalog load
        {
            let ui_w = ui.as_weak();
            let cities_c = cities_rc.clone();
            let lang_c = lang.clone();
            ui.on_setup_retry_catalog(move || {
                let Some(ui) = ui_w.upgrade() else { return };
                match CityIndex::bundled(assets::CITIES_JSON) {
                    Ok(idx) if !idx.is_empty() => {
                        *cities_c.borrow_mut() = idx;
                        ui.set_setup_catalog_error(false);
                        let q = ui.get_setup_query().to_string();
                        run_search(&ui, &cities_c.borrow(), *lang_c.borrow(), &q);
                    }
                    _ => {
                        ui.set_setup_catalog_error(true);
                    }
                }
            });
        }

        // Finish: save rules + settings atomically, clear pending, push to runtime, open Live
        {
            let ui_w = ui.as_weak();
            let cities_c = cities_rc.clone();
            let rules_c = rules.clone();
            let settings_c = settings.clone();
            let lang_c = lang.clone();
            let cmd_c = cmd.clone();
            let rules_ctl_c = rules_ctl.clone();
            let data_c = data.clone();
            ui.on_setup_finish(move || {
                let Some(ui) = ui_w.upgrade() else { return };
                if ui.get_setup_saving() {
                    return;
                }
                let chosen = ui.get_setup_chosen_id();
                if chosen < 0 {
                    return;
                }
                ui.set_setup_saving(true);
                ui.set_setup_save_error(SharedString::default());

                let chosen_lang = *lang_c.borrow();
                let mute_unmatched = ui.get_setup_mute_unmatched();
                let choice = SetupChoice {
                    lang: chosen_lang,
                    home_city_id: Some(i64::from(chosen)),
                    mute_unmatched,
                };

                let mut next_settings = settings_c.borrow().clone();
                let mut next_rules = rules_c.borrow().clone();
                if apply_first_run_setup(
                    &mut next_settings,
                    &mut next_rules,
                    &choice,
                    &cities_c.borrow(),
                )
                .is_err()
                {
                    ui.set_setup_saving(false);
                    ui.set_setup_save_error(SharedString::from(tr(chosen_lang, "setup.saveError")));
                    return;
                }

                // Atomic save: rules first, then settings (with setupCompleted: true), then clear pending.
                let rules_payload = serde_json::json!({ "rules": &next_rules });
                let rules_bytes = match serde_json::to_vec_pretty(&rules_payload) {
                    Ok(b) => b,
                    Err(_) => {
                        ui.set_setup_saving(false);
                        ui.set_setup_save_error(SharedString::from(tr(chosen_lang, "setup.saveError")));
                        return;
                    }
                };
                let settings_bytes = match serde_json::to_vec_pretty(&next_settings) {
                    Ok(b) => b,
                    Err(_) => {
                        ui.set_setup_saving(false);
                        ui.set_setup_save_error(SharedString::from(tr(chosen_lang, "setup.saveError")));
                        return;
                    }
                };
                if safety::write_atomic(&data_c.join("rules.json"), &rules_bytes).is_err()
                    || safety::write_atomic(&data_c.join("settings.json"), &settings_bytes).is_err()
                {
                    ui.set_setup_saving(false);
                    ui.set_setup_save_error(SharedString::from(tr(chosen_lang, "setup.saveError")));
                    return;
                }
                clear_setup_pending(&data_c);

                *settings_c.borrow_mut() = next_settings.clone();
                *rules_c.borrow_mut() = next_rules.clone();

                // Push saved rules and settings to the running alert engine (un-holding notifications).
                if let Some(ref tx) = cmd_c {
                    let _ = tx.send(Cmd::Rules(next_rules));
                    let _ = tx.send(Cmd::Settings(next_settings.engine()));
                }

                // Sync Settings tab and Rules tab to the newly saved state, then land on Live.
                ui.set_set_lang(if chosen_lang == Lang::He { 1 } else { 0 });
                ui.set_set_muted(next_settings.muted);
                ui.set_muted(next_settings.muted);
                ui.set_set_mute_unmatched(next_settings.mute_unmatched);
                labels::apply_labels(&ui, chosen_lang);
                rules_ctl_c.initial();

                ui.set_setup_saving(false);
                ui.set_setup_open(false);
                ui.set_page(0);
            });
        }

        // debounce_handle is captured by the ui callback closure, so it lives as long as ui.
        let _ = debounce_handle;
    }

    Timer::default()
}

fn apply_preview_mode(ui: &AppWindow, cities: &CityIndex, lang_rc: &Rc<RefCell<Lang>>, mode: &str) {
    // Format: "<state>:<lang>" e.g. "s1_bilingual:en", "s1_picked:he", "s2_empty:en",
    // "s2_results:en", "s2_chosen:he", "s2_nomatch:en", "s2_error:he"
    let mut parts = mode.split(':');
    let state = parts.next().unwrap_or("");
    let lang = match parts.next() {
        Some("he") => Lang::He,
        _ => Lang::En,
    };
    *lang_rc.borrow_mut() = lang;
    ui.set_setup_lang(if lang == Lang::He { 1 } else { 0 });
    ui.set_rtl(lang.is_rtl());
    ui.set_lang_rev(ui.get_lang_rev() + 1);
    labels::apply_labels(ui, lang);

    match state {
        "s1_bilingual" => {
            ui.set_setup_step(0);
            ui.set_setup_lang_picked(false);
        }
        "s1_picked" => {
            ui.set_setup_step(0);
            ui.set_setup_lang_picked(true);
        }
        "s2_empty" => {
            ui.set_setup_step(1);
            ui.set_setup_lang_picked(true);
            run_search(ui, cities, lang, "");
        }
        "s2_results" => {
            ui.set_setup_step(1);
            ui.set_setup_lang_picked(true);
            let q = if lang == Lang::He { "תל אביב" } else { "Haifa" };
            ui.set_setup_query(SharedString::from(q));
            run_search(ui, cities, lang, q);
        }
        "s2_chosen" => {
            ui.set_setup_step(1);
            ui.set_setup_lang_picked(true);
            let pick = cities
                .search(if lang == Lang::He { "חיפה" } else { "Haifa" }, 1)
                .first()
                .map(|c| c.id as i32)
                .unwrap_or(-1);
            ui.set_setup_chosen_id(pick);
            ui.set_setup_mute_unmatched(true);
            refresh_chosen(ui, cities, lang);
        }
        "s2_nomatch" => {
            ui.set_setup_step(1);
            ui.set_setup_lang_picked(true);
            let q = "zzzznotaplace";
            ui.set_setup_query(SharedString::from(q));
            run_search(ui, cities, lang, q);
        }
        "s2_error" => {
            ui.set_setup_step(1);
            ui.set_setup_lang_picked(true);
            ui.set_setup_catalog_error(true);
        }
        _ => {}
    }
}
