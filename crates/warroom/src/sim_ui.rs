//! Wires the simulator page to `sim::Engine`. The engine only ever produces raw frames; they go to
//! the runtime as `Cmd::Frame`, the same entry the live socket uses, so the simulator shares no
//! state with the board or the rules and cannot reach them any other way.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use warroom_core::{tr, CityIndex, Lang};

use crate::runtime::Cmd;
use crate::sim::{self, Engine, Kind, Step};
use crate::{clock, join_ids, parse_ids, places, unix_ms, AppWindow, SimRow};

const WAVES_FILE: &str = "sim_waves.json";

struct State {
    engine: Engine,
    seq: Vec<Step>,
    /// The step being edited: the form was loaded from it and "Update step" puts it back here.
    edit_at: Option<usize>,
    waves: Vec<(String, Vec<Step>)>,
    // what the page shows now, so the 100 ms timer only touches a model when it changed
    shown_run: (String, Vec<(String, i32, String)>),
    shown_pending: Vec<(i32, String, String)>,
    shown_seq: Vec<(String, String)>,
    shown_names: Option<(Lang, Vec<String>)>,
    shown_waves: Vec<String>,
}

fn mmss(s: i64) -> String {
    format!("{}:{:02}", s / 60, s % 60)
}

fn rows(v: Vec<(i32, String, String, i32)>) -> ModelRc<SimRow> {
    let items: Vec<SimRow> = v
        .into_iter()
        .map(|(id, label, sub, state)| SimRow { id, label: label.into(), sub: sub.into(), state })
        .collect();
    ModelRc::new(VecModel::from(items))
}

fn strings(v: &[String]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(v.iter().map(|s| SharedString::from(s.as_str())).collect::<Vec<_>>()))
}

/// A built-in scenario by index, or (past them) a saved wave.
fn pick_scenario(waves: &[(String, Vec<Step>)], idx: i32, lang: Lang) -> Option<(String, Vec<Step>)> {
    let all = sim::scenarios();
    let i = idx.max(0) as usize;
    if let Some(sc) = all.get(i) {
        return Some((sc.name(lang).to_string(), sc.steps.clone()));
    }
    waves.get(i - all.len()).map(|w| (w.0.clone(), w.1.clone()))
}

/// The step the form describes right now.
fn form_step(ui: &AppWindow, cities: &CityIndex, gap_s: u32) -> Step {
    let mode = ui.get_sim_mode();
    let nationwide = ui.get_sim_nationwide() && mode < 2;
    let names: Vec<String> = if nationwide {
        Vec::new()
    } else {
        parse_ids(&ui.get_sim_cities()).into_iter().filter_map(|id| cities.by_id(id).map(|c| c.he.clone())).collect()
    };
    let kind = match mode {
        1 => Kind::Early,
        2 => Kind::Over,
        _ => Kind::Alert(ui.get_sim_threat().parse().unwrap_or(0)),
    };
    Step { gap_s, kind, cities_he: names, nationwide, drill: ui.get_sim_drill() && mode < 2 }
}

pub fn wire(ui: &AppWindow, cmd: Option<Sender<Cmd>>, cities: CityIndex, lang: Rc<RefCell<Lang>>, data: PathBuf) {
    let waves = std::fs::read_to_string(data.join(WAVES_FILE)).map(|t| sim::waves_from_json(&t)).unwrap_or_default();
    let st = Rc::new(RefCell::new(State {
        engine: Engine::default(),
        seq: Vec::new(),
        edit_at: None,
        waves,
        shown_run: (String::new(), Vec::new()),
        shown_pending: Vec::new(),
        shown_seq: Vec::new(),
        shown_names: None,
        shown_waves: Vec::new(),
    }));
    let cities = Rc::new(cities);

    let send = {
        let cmd = cmd.clone();
        move |text: String| {
            if let Some(tx) = &cmd {
                let _ = tx.send(Cmd::Frame(text));
            }
        }
    };

    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_fire(move || {
            let Some(ui) = weak.upgrade() else { return };
            let step = form_step(&ui, &cities, 0);
            let mut send = send.clone();
            if st.borrow_mut().engine.send_now(&step, &cities, unix_ms(), &mut send) {
                let l = *lang.borrow();
                ui.set_sim_sent(tr(l, "sim.sent").replace("{time}", &clock(unix_ms())).into());
            }
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_clear_map(move || {
            let Some(ui) = weak.upgrade() else { return };
            let _ = &ui;
            if let Some(tx) = &cmd {
                let _ = tx.send(Cmd::Clear);
            }
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_run_scenario(move || {
            let Some(ui) = weak.upgrade() else { return };
            let l = *lang.borrow();
            let mut s = st.borrow_mut();
            let Some((name, steps)) = pick_scenario(&s.waves, ui.get_sim_scenario(), l) else { return };
            s.engine.run_steps(unix_ms(), &name, &steps, l);
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_stop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let _ = &ui;
            st.borrow_mut().engine.stop_run();
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_add_area(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_sim_area_pick(-1);
            let Some(area) = cities.areas().get(i.max(0) as usize) else { return };
            let mut list = ui.get_sim_cities().to_string();
            for c in cities.cities().iter().filter(|c| c.area == area.code && c.has_coords()) {
                if let Some(next) = places::add_to_list(&list, &c.id.to_string()) {
                    list = next;
                }
            }
            ui.set_sim_cities(list.into());
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_random(move |n| {
            let Some(ui) = weak.upgrade() else { return };
            let ids = st.borrow_mut().engine.random_cities(&cities, n.max(0) as usize);
            let mut list = ui.get_sim_cities().to_string();
            for id in ids {
                if let Some(next) = places::add_to_list(&list, &id.to_string()) {
                    list = next;
                }
            }
            ui.set_sim_cities(list.into());
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_clear_picks(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_sim_cities(SharedString::default());
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_schedule(move || {
            let Some(ui) = weak.upgrade() else { return };
            let delay: u32 = ui.get_sim_delay().trim().parse().unwrap_or(10).min(3600);
            let step = form_step(&ui, &cities, 0);
            st.borrow_mut().engine.schedule(unix_ms(), delay, step);
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_seq_add(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            if let Some(i) = s.edit_at.take().filter(|i| *i < s.seq.len()) {
                let gap = s.seq[i].gap_s;
                s.seq[i] = form_step(&ui, &cities, gap);
            } else {
                let gap = if s.seq.is_empty() { 0 } else { 5 };
                let step = form_step(&ui, &cities, gap);
                s.seq.push(step);
            }
            ui.set_sim_editing(false);
        });
    }
    {
        let (weak, st, cities) = (ui.as_weak(), st.clone(), cities.clone());
        ui.on_sim_seq_edit(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let Some(step) = s.seq.get(i.max(0) as usize).cloned() else { return };
            s.edit_at = Some(i as usize);
            ui.set_sim_mode(match step.kind {
                Kind::Alert(_) => 0,
                Kind::Early => 1,
                Kind::Over => 2,
            });
            if let Kind::Alert(t) = step.kind {
                ui.set_sim_threat(t.to_string().into());
            }
            ui.set_sim_drill(step.drill);
            ui.set_sim_nationwide(step.nationwide);
            let ids: Vec<String> = step.cities_he.iter().filter_map(|n| cities.by_hebrew(n)).map(|c| c.id.to_string()).collect();
            ui.set_sim_cities(ids.join(",").into());
            ui.set_sim_editing(true);
        });
    }
    {
        let (weak, st, lang) = (ui.as_weak(), st.clone(), lang.clone());
        ui.on_sim_scenario_load(move || {
            let Some(ui) = weak.upgrade() else { return };
            let l = *lang.borrow();
            let mut s = st.borrow_mut();
            let Some((_, steps)) = pick_scenario(&s.waves, ui.get_sim_scenario(), l) else { return };
            s.seq = steps;
            s.edit_at = None;
            ui.set_sim_editing(false);
            ui.set_sim_mode(0);
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_seq_remove(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let _ = &ui;
            let mut s = st.borrow_mut();
            if (i as usize) < s.seq.len() {
                s.seq.remove(i as usize);
            }
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        let st_move = st.clone();
        ui.on_sim_seq_move(move |i, d| {
            let mut s = st_move.borrow_mut();
            let State { seq, edit_at, .. } = &mut *s;
            sim::move_step(seq, edit_at, i.max(0) as usize, d);
        });
        ui.on_sim_seq_gap(move |i, d| {
            let Some(ui) = weak.upgrade() else { return };
            let _ = &ui;
            let mut s = st.borrow_mut();
            if let Some(step) = s.seq.get_mut(i as usize) {
                let step_s = if step.gap_s >= 30 { 5 } else { 1 };
                step.gap_s = (i64::from(step.gap_s) + i64::from(d) * step_s).clamp(0, 3600) as u32;
            }
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_seq_run(move || {
            let Some(ui) = weak.upgrade() else { return };
            let _ = &ui;
            let l = *lang.borrow();
            let mut s = st.borrow_mut();
            let steps = s.seq.clone();
            s.engine.run_steps(unix_ms(), &tr(l, "sim.sequence"), &steps, l);
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_seq_clear(move || {
            let Some(ui) = weak.upgrade() else { return };
            let _ = &ui;
            st.borrow_mut().seq.clear();
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_seq_save(move || {
            let Some(ui) = weak.upgrade() else { return };
            let name = ui.get_sim_wave_name().trim().to_string();
            if name.is_empty() {
                return;
            }
            let mut s = st.borrow_mut();
            let steps = s.seq.clone();
            if let Some(w) = s.waves.iter_mut().find(|w| w.0 == name) {
                w.1 = steps;
            } else {
                s.waves.push((name, steps));
            }
            let _ = crate::safety::write_atomic(&data.join(WAVES_FILE), sim::waves_to_json(&s.waves).as_ref());
            ui.set_sim_wave_name(SharedString::default());
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_load_wave(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            if let Some(w) = s.waves.get(ui.get_sim_wave_pick().max(0) as usize) {
                s.seq = w.1.clone();
            }
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_pending_cancel(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let _ = &ui;
            st.borrow_mut().engine.cancel(id as u64);
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_cancel_all(move || {
            let Some(ui) = weak.upgrade() else { return };
            let _ = &ui;
            st.borrow_mut().engine.cancel_all();
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_storm(move || {
            let Some(ui) = weak.upgrade() else { return };
            let _ = &ui;
            st.borrow_mut().engine.start_storm(unix_ms());
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_flood_start(move || {
            let Some(ui) = weak.upgrade() else { return };
            let rate: u32 = ui.get_sim_flood_rate().trim().parse().unwrap_or(20).clamp(1, 2000);
            let secs: u32 = ui.get_sim_flood_secs().trim().parse().unwrap_or(10).clamp(1, 600);
            st.borrow_mut().engine.start_flood(unix_ms(), rate, secs);
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_flood_stop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let _ = &ui;
            st.borrow_mut().engine.stop_flood();
        });
    }
    {
        let (weak, st, cities, lang, send, data, cmd) = (ui.as_weak(), st.clone(), cities.clone(), lang.clone(), send.clone(), data.clone(), cmd.clone());
        let _ = (&st, &cities, &lang, &send, &data, &cmd);
        ui.on_sim_replay(move || {
            let Some(ui) = weak.upgrade() else { return };
            let l = *lang.borrow();
            let speed = [1.0, 5.0, 20.0][ui.get_sim_replay_speed().clamp(0, 2) as usize];
            let path = ui.get_sim_replay_path().to_string();
            match std::fs::read_to_string(path.trim()) {
                Ok(text) => {
                    let (frames, skipped) = sim::parse_replay(&text, speed);
                    let n = st.borrow_mut().engine.schedule_frames(unix_ms(), frames);
                    ui.set_sim_sent(tr(l, "sim.replay_done").replace("{n}", &n.to_string()).replace("{s}", &skipped.to_string()).into());
                }
                Err(_) => ui.set_sim_sent(tr(l, "sim.replay_fail").into()),
            }
        });
    }

    // 10 Hz: fire what is due, then refresh only the lists that changed.
    let timer = Timer::default();
    let weak = ui.as_weak();
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(ui) = weak.upgrade() else { return };
        let now = unix_ms();
        let l = *lang.borrow();
        let mut guard = st.borrow_mut();
        let s = &mut *guard;
        let mut send = send.clone();
        s.engine.tick(now, &cities, &mut send);

        // The scenario list is the built-in waves followed by the operator's saved waves.
        let mut names: Vec<String> = sim::scenarios().iter().map(|c| c.name(l).to_string()).collect();
        names.extend(s.waves.iter().map(|w| w.0.clone()));
        if s.shown_names.as_ref() != Some(&(l, names.clone())) {
            ui.set_sim_scenario_names(strings(&names));
            ui.set_sim_area_names(strings(&cities.areas().iter().map(|a| a.display(l).to_string()).collect::<Vec<_>>()));
            s.shown_names = Some((l, names));
            s.shown_seq.clear();
            s.shown_run = (String::new(), Vec::new());
            s.shown_pending.clear();
        }
        let wave_names: Vec<String> = s.waves.iter().map(|w| w.0.clone()).collect();
        if wave_names != s.shown_waves {
            ui.set_sim_wave_names(strings(&wave_names));
            s.shown_waves = wave_names;
        }
        if ui.get_sim_flooding() != s.engine.flooding() {
            ui.set_sim_flooding(s.engine.flooding());
        }
        if ui.get_sim_run_active() != s.engine.run_active() {
            ui.set_sim_run_active(s.engine.run_active());
        }

        let (name, run) = s.engine.run_rows(now);
        let run_v: Vec<(String, i32, String)> =
            run.iter().map(|r| (r.label.clone(), i32::from(r.state), if r.state == 2 { String::new() } else { mmss(r.at_s) })).collect();
        if (name.clone(), run_v.clone()) != s.shown_run {
            ui.set_sim_run_name(name.clone().into());
            ui.set_sim_run_rows(rows(run_v.iter().enumerate().map(|(i, (a, b, c))| (i as i32, a.clone(), c.clone(), *b)).collect()));
            s.shown_run = (name, run_v);
        }
        let pend: Vec<(i32, String, String)> = s
            .engine
            .pending(now, l)
            .into_iter()
            .filter(|p| !p.label.is_empty())
            .map(|p| (p.id as i32, p.label, mmss(p.left_s)))
            .collect();
        if pend != s.shown_pending {
            ui.set_sim_pending(rows(pend.iter().map(|(id, a, b)| (*id, a.clone(), b.clone(), 0)).collect()));
            s.shown_pending = pend;
        }
        let seq_v: Vec<(String, String)> = s
            .seq
            .iter()
            // every step shows its wait, the first one too (it counts from Run sequence)
            .map(|step| (step.label(l), format!("+{}s", step.gap_s)))
            .collect();
        if seq_v != s.shown_seq {
            ui.set_sim_seq(rows(seq_v.iter().enumerate().map(|(i, (a, b))| (i as i32, a.clone(), b.clone(), 0)).collect()));
            s.shown_seq = seq_v;
        }
        let _ = join_ids;
    });
    // The page lives as long as the window; the timer goes with it.
    std::mem::forget(timer);
}
