//! The Rules tab's controller: list rows, selection, the unsaved new rule, dirty and valid,
//! Save, the switch, reorder (drag, keys, menu), duplicate, delete, and the unsaved-navigation question.
//! The pure parts (row text, move, duplicate, validate, what is persisted) are in `rules_ui` and tested there.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::Duration;

use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};
use warroom_core::{tr, AppSettings, CityIndex, Lang, PriorityRule};

use crate::runtime::Cmd;
use crate::{apply_form, load_rule_into, rules_ui, AppWindow, RuleRowData};

/// What the user asked for while the open rule had unsaved edits; it runs after Save or Discard.
#[derive(Clone, Debug, PartialEq)]
enum Pending {
    Select(String),
    New,
    Back,
}

pub struct RulesCtl {
    ui: slint::Weak<AppWindow>,
    rules: Rc<RefCell<Vec<PriorityRule>>>,
    settings: Rc<RefCell<AppSettings>>,
    lang: Rc<RefCell<Lang>>,
    cities: CityIndex,
    data: PathBuf,
    cmd: Option<Sender<Cmd>>,
    selected: RefCell<String>,
    /// The id of a rule that exists only in memory until Save.
    draft: RefCell<Option<String>>,
    pending: RefCell<Option<Pending>>,
    model: Rc<VecModel<RuleRowData>>,
    settle: Timer,
    tick: Timer,
    pushed: Cell<(bool, bool, bool)>,
    need: RefCell<String>,
}

impl RulesCtl {
    pub fn new(
        ui: &AppWindow,
        cmd: Option<Sender<Cmd>>,
        rules: Rc<RefCell<Vec<PriorityRule>>>,
        settings: Rc<RefCell<AppSettings>>,
        lang: Rc<RefCell<Lang>>,
        cities: CityIndex,
        data: PathBuf,
    ) -> Rc<Self> {
        let model = Rc::new(VecModel::<RuleRowData>::default());
        ui.set_rule_list(ModelRc::from(model.clone()));
        Rc::new(Self {
            ui: ui.as_weak(),
            rules,
            settings,
            lang,
            cities,
            data,
            cmd,
            selected: RefCell::new(String::new()),
            draft: RefCell::new(None),
            pending: RefCell::new(None),
            model,
            settle: Timer::default(),
            tick: Timer::default(),
            pushed: Cell::new((false, false, false)),
            need: RefCell::new(String::new()),
        })
    }

    fn lang(&self) -> Lang {
        *self.lang.borrow()
    }

    fn draft_id(&self) -> Option<String> {
        self.draft.borrow().clone()
    }

    // ---- the list ----

    fn row_data(&self, rules: &[PriorityRule], i: usize, dirty: bool) -> RuleRowData {
        let r = &rules[i];
        let lang = self.lang();
        let default_sound = self.settings.borrow().alert_sound.clone();
        let t = rules_ui::row_text(r, &self.cities, &default_sound, lang);
        let (up, down, top) = rules_ui::can_move(rules, &r.id);
        let selected_dirty = dirty && *self.selected.borrow() == r.id;
        RuleRowData {
            id: r.id.clone().into(),
            n: i as i32 + 1,
            title: if selected_dirty { format!("{} \u{2022}", t.title) } else { t.title }.into(),
            // the locked nationwide rule says so on its row: it is always first and stays
            sub: if r.locked { format!("{} \u{b7} {}", tr(lang, "rules.locked_row"), t.sub) } else { t.sub }.into(),
            glyph1: t.glyphs.first().copied().unwrap_or(-1),
            glyph2: t.glyphs.get(1).copied().unwrap_or(-1),
            enabled: r.enabled,
            draft: self.draft_id().as_deref() == Some(r.id.as_str()),
            can_up: up,
            can_down: down,
            can_top: top,
            locked: r.locked,
            off: 0.0,
            settle: false,
        }
    }

    /// Rebuild the rows. With `old_order` (the ids before a reorder), rows start where they were and slide to their
    /// new place over `d-reorder`; with reduced motion the animation is 0 ms, so they simply land.
    pub fn refresh(&self, old_order: Option<Vec<String>>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let rules = self.rules.borrow();
        let dirty = self.is_dirty(&ui);
        let mut rows: Vec<RuleRowData> = (0..rules.len()).map(|i| self.row_data(&rules, i, dirty)).collect();
        if let Some(old) = &old_order {
            for (j, row) in rows.iter_mut().enumerate() {
                if let Some(i) = old.iter().position(|id| id.as_str() == row.id.as_str()) {
                    row.off = i as f32 - j as f32;
                }
            }
        }
        let moving = rows.iter().any(|r| r.off != 0.0);
        self.model.set_vec(rows);
        if moving {
            // One frame later, release every row so it travels to its place.
            let model = self.model.clone();
            self.settle.start(TimerMode::SingleShot, Duration::from_millis(30), move || {
                for i in 0..model.row_count() {
                    if let Some(mut r) = model.row_data(i) {
                        r.off = 0.0;
                        r.settle = true;
                        model.set_row_data(i, r);
                    }
                }
            });
        }
        let sel = self.selected.borrow().clone();
        ui.set_rule_sel_index(rules.iter().position(|r| r.id == sel).map(|i| i as i32).unwrap_or(-1));
        ui.set_rules_count(rules_ui::count_text(rules.len(), self.lang()).into());
    }

    /// Redraw one row's text (a switch, an edit, a language change) without moving anything.
    fn refresh_in_place(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let rules = self.rules.borrow();
        let dirty = self.is_dirty(&ui);
        if self.model.row_count() != rules.len() {
            drop(rules);
            return self.refresh(None);
        }
        for i in 0..rules.len() {
            let mut d = self.row_data(&rules, i, dirty);
            if let Some(old) = self.model.row_data(i) {
                d.off = old.off;
                d.settle = old.settle;
            }
            self.model.set_row_data(i, d);
        }
    }

    // ---- playback order (spec 27.1) ----

    /// Rebuild the three playback rows from the draft in the form.
    pub fn sync_playback(&self, ui: &AppWindow) {
        let Some((_, r)) = self.form_rule(ui) else { return };
        let lang = self.lang();
        let order = warroom_core::normalize_playback_order(&r.playback_order);
        let on_count = order.iter().filter(|p| r.part_on(**p)).count();
        let rows: Vec<crate::PlaybackRow> = order
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let name = tr(lang, part_key(*p));
                let n = (i + 1).to_string();
                crate::PlaybackRow {
                    part: crate::part_index(*p),
                    name: name.clone().into(),
                    sample: self.sample(&r, *p, lang).into(),
                    on: r.part_on(*p),
                    locked: on_count == 1 && r.part_on(*p),
                    a11y: tr(lang, "rules.playback.row_a11y").replace("{part}", &name).replace("{n}", &n).into(),
                    up_a11y: tr(lang, "rules.playback.up_a11y").replace("{part}", &name).into(),
                    down_a11y: tr(lang, "rules.playback.down_a11y").replace("{part}", &name).into(),
                }
            })
            .collect();
        let same = ui.get_rule_playback().row_count() == rows.len()
            && rows.iter().enumerate().all(|(i, r)| ui.get_rule_playback().row_data(i).as_ref() == Some(r));
        if !same {
            ui.set_rule_playback(ModelRc::new(VecModel::from(rows)));
        }
        let note = if on_count == 0 {
            tr(lang, "rules.playback.none")
        } else if on_count == 1 {
            tr(lang, "rules.playback.last")
        } else {
            tr(lang, "rules.playback.note")
        };
        if ui.get_rule_playback_note() != note.as_str() {
            ui.set_rule_playback_note(note.into());
        }
    }

    fn sample(&self, r: &PriorityRule, part: warroom_core::Part, lang: Lang) -> String {
        match part {
            warroom_core::Part::Sound => rules_ui::sound_sequence_text(r, &self.settings.borrow().alert_sound, lang),
            warroom_core::Part::AlertType => {
                let kind = r.threat_kinds.first().copied().unwrap_or(warroom_core::ThreatKind::RedAlert);
                let clip = warroom_core::sounds::alert_type_clip(kind, false);
                let phrase = clip.map(alert_phrase).unwrap_or("התרעה");
                if lang == Lang::He { phrase.to_string() } else { format!("\u{2068}{phrase}\u{2069}") }
            }
            warroom_core::Part::Places => rules_ui::places_sample(r, &self.cities, lang),
        }
    }

    /// Switch a part on or off in the draft. The last part that is on cannot be switched off.
    pub fn playback_toggle(&self, part: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        crate::stop_rule_preview(&ui);
        let Some((_, r)) = self.form_rule(&ui) else { return };
        let p = crate::part_from_index(part);
        let on = r.part_on(p);
        let on_count = warroom_core::Part::ALL.iter().filter(|q| r.part_on(**q)).count();
        if on && on_count <= 1 {
            return;
        }
        match p {
            warroom_core::Part::Sound => ui.set_rule_sound(!on),
            warroom_core::Part::AlertType => ui.set_rule_alert_type(!on),
            warroom_core::Part::Places => ui.set_rule_announce(!on),
        }
        self.sync_playback(&ui);
    }

    /// Move a part one place up (-1) or down (+1) in the draft. No wrap.
    pub fn playback_move(&self, part: i32, delta: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        crate::stop_rule_preview(&ui);
        let mut order = crate::playback_order_from_ui(&ui);
        let Some(i) = order.iter().position(|p| crate::part_index(*p) == part) else { return };
        let j = i as i32 + delta;
        if j < 0 || j as usize >= order.len() {
            return;
        }
        order.swap(i, j as usize);
        ui.set_rule_playback_order(ModelRc::new(VecModel::from(order.iter().map(|p| crate::part_index(*p)).collect::<Vec<i32>>())));
        self.sync_playback(&ui);
    }

    // ---- the form: dirty and valid ----

    /// The selected rule as the form currently describes it.
    fn form_rule(&self, ui: &AppWindow) -> Option<(usize, PriorityRule)> {
        let id = self.selected.borrow().clone();
        let rules = self.rules.borrow();
        let i = rules_ui::index_of(&rules, &id)?;
        let mut r = rules[i].clone();
        apply_form(ui, &mut r);
        Some((i, r))
    }

    fn is_dirty(&self, ui: &AppWindow) -> bool {
        match self.form_rule(ui) {
            Some((i, r)) => !rules_ui::same(&r, &self.rules.borrow()[i]),
            None => false,
        }
    }

    /// Dirty, can-save and the validation line, pushed to the UI. Called on a timer and after every action.
    pub fn sync_state(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.sync_playback(&ui);
        let (dirty, valid, need) = match self.form_rule(&ui) {
            Some((i, r)) => {
                let dirty = !rules_ui::same(&r, &self.rules.borrow()[i]);
                let w = rules_ui::Where::from_index(ui.get_place_mode());
                let n_c = crate::parse_ids(&ui.get_rule_cities()).len();
                let n_a = crate::parse_ids(&ui.get_rule_areas()).len();
                let v = rules_ui::validate(w, n_c, n_a);
                (dirty, v.is_none(), v.map(|k| tr(self.lang(), k)).unwrap_or_default())
            }
            None => (false, false, String::new()),
        };
        let is_draft = self.draft_id().as_deref() == Some(self.selected.borrow().as_str()) && !self.selected.borrow().is_empty();
        let can_save = valid && (dirty || is_draft);
        let prev = self.pushed.get();
        if prev != (dirty, can_save, is_draft) {
            self.pushed.set((dirty, can_save, is_draft));
            ui.set_rule_dirty(dirty);
            ui.set_rule_can_save(can_save);
            ui.set_rule_draft(is_draft);
            if prev.0 != dirty {
                drop(ui);
                self.refresh_in_place();
                return;
            }
        }
        if *self.need.borrow() != need {
            ui.set_rule_need(need.clone().into());
            *self.need.borrow_mut() = need;
        }
    }

    pub fn start(self: &Rc<Self>) {
        let me = self.clone();
        self.tick.start(TimerMode::Repeated, Duration::from_millis(150), move || me.sync_state());
    }

    // ---- file and engine ----

    fn commit(&self) {
        let rules = self.rules.borrow();
        let p = rules_ui::persisted(&rules, self.draft_id().as_deref());
        let _ = crate::safety::write_atomic(&self.data.join("rules.json"), &rules_ui::file_bytes(&p));
        if let Some(tx) = &self.cmd {
            let _ = tx.send(Cmd::Rules(p));
        }
    }

    // ---- selection ----

    fn show(&self, id: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        *self.selected.borrow_mut() = id.to_string();
        if id.is_empty() {
            ui.set_rule_id("".into());
        } else {
            load_rule_into(&ui, &self.rules.borrow(), id, self.lang());
        }
        ui.set_confirm_delete(false);
        ui.set_rules_detail_open(!id.is_empty());
        self.pushed.set((true, true, true)); // force the next sync to push
        self.sync_state();
    }

    /// Drop the unsaved new rule when the user leaves it untouched.
    fn drop_clean_draft(&self) {
        let Some(d) = self.draft_id() else { return };
        if *self.selected.borrow() == d {
            let ui = self.ui.upgrade();
            let untouched = ui.map(|ui| !self.is_dirty(&ui)).unwrap_or(true);
            if untouched {
                rules_ui::remove(&mut self.rules.borrow_mut(), &d);
                *self.draft.borrow_mut() = None;
            }
        }
    }

    pub fn initial(&self) {
        let first = self.rules.borrow().first().map(|r| r.id.clone());
        self.refresh(None);
        if let Some(id) = first {
            self.show(&id);
            if let Some(ui) = self.ui.upgrade() {
                ui.set_rules_detail_open(false); // narrow windows start on the list
            }
        }
        self.refresh(None);
    }

    fn ask(&self, what: Pending) {
        *self.pending.borrow_mut() = Some(what);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_pending_open(true);
        }
    }

    fn dirty_now(&self) -> bool {
        self.ui.upgrade().map(|ui| self.is_dirty(&ui)).unwrap_or(false)
    }

    pub fn select(&self, id: &str) {
        if id == *self.selected.borrow() {
            if let Some(ui) = self.ui.upgrade() {
                ui.set_rules_detail_open(true);
            }
            return;
        }
        if self.dirty_now() {
            return self.ask(Pending::Select(id.to_string()));
        }
        self.do_select(id);
    }

    fn do_select(&self, id: &str) {
        self.drop_clean_draft();
        self.clear_pending();
        self.show(id);
        self.refresh(None);
    }

    pub fn new_rule(&self) {
        if self.dirty_now() {
            return self.ask(Pending::New);
        }
        self.do_new();
    }

    fn do_new(&self) {
        self.drop_clean_draft();
        self.clear_pending();
        let id = uuid::Uuid::new_v4().to_string();
        // a new rule goes to the top, below the locked nationwide rule
        {
            let mut rules = self.rules.borrow_mut();
            let at = rules_ui::pinned(&rules);
            rules.insert(at, rules_ui::new_rule(id.clone()));
        }
        *self.draft.borrow_mut() = Some(id.clone());
        self.show(&id);
        self.refresh(None);
    }

    pub fn back(&self) {
        if self.dirty_now() {
            return self.ask(Pending::Back);
        }
        self.do_back();
    }

    fn do_back(&self) {
        self.clear_pending();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_rules_detail_open(false);
        }
    }

    fn clear_pending(&self) {
        *self.pending.borrow_mut() = None;
        if let Some(ui) = self.ui.upgrade() {
            ui.set_pending_open(false);
        }
    }

    // ---- Save, Discard ----

    /// Save the open rule. False when it is invalid (Where names nothing) or nothing is open.
    pub fn save(&self) -> bool {
        let Some(ui) = self.ui.upgrade() else { return false };
        let Some((i, r)) = self.form_rule(&ui) else { return false };
        let w = rules_ui::Where::from_index(ui.get_place_mode());
        // Spec 27.2: at least one playback part stays on, except an unchanged legacy rule that plays nothing.
        if r.enabled_parts().is_empty() {
            let saved = &self.rules.borrow()[i];
            let unchanged_legacy = saved.enabled_parts().is_empty() && self.draft_id().as_deref() != Some(r.id.as_str());
            if !unchanged_legacy {
                return false;
            }
        }
        if rules_ui::validate(w, crate::parse_ids(&ui.get_rule_cities()).len(), crate::parse_ids(&ui.get_rule_areas()).len()).is_some() {
            return false;
        }
        self.rules.borrow_mut()[i] = r;
        if self.draft_id().as_deref() == Some(self.selected.borrow().as_str()) {
            *self.draft.borrow_mut() = None;
        }
        self.commit();
        let id = self.selected.borrow().clone();
        load_rule_into(&ui, &self.rules.borrow(), &id, self.lang());
        self.pushed.set((true, true, true));
        self.sync_state();
        self.refresh(None);
        true
    }

    /// Put the form back to what is stored. A new rule that was never saved goes away.
    pub fn discard(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let id = self.selected.borrow().clone();
        if self.draft_id().as_deref() == Some(id.as_str()) {
            let next = {
                let mut rules = self.rules.borrow_mut();
                let first_other = rules.iter().find(|r| r.id != id).map(|r| r.id.clone());
                rules_ui::remove(&mut rules, &id);
                first_other
            };
            *self.draft.borrow_mut() = None;
            self.show(&next.unwrap_or_default());
        } else {
            load_rule_into(&ui, &self.rules.borrow(), &id, self.lang());
            self.pushed.set((true, true, true));
            self.sync_state();
        }
        self.refresh(None);
    }

    /// Save or Discard from the unsaved-navigation bar, then do what the user asked for.
    pub fn resolve_pending(&self, save: bool) {
        if save {
            if !self.save() {
                return;
            }
        } else {
            self.discard();
        }
        let what = self.pending.borrow().clone();
        self.clear_pending();
        match what {
            Some(Pending::Select(id)) => self.do_select(&id),
            Some(Pending::New) => self.do_new(),
            Some(Pending::Back) => self.do_back(),
            None => {}
        }
    }

    // ---- the row's switch and menu ----

    pub fn toggle(&self, id: &str, on: bool) {
        if rules_ui::set_enabled(&mut self.rules.borrow_mut(), id, on) {
            self.commit();
            self.refresh_in_place();
        }
    }

    fn reordered(&self, old: Vec<String>) {
        self.commit();
        self.refresh(Some(old));
    }

    fn ids(&self) -> Vec<String> {
        self.rules.borrow().iter().map(|r| r.id.clone()).collect()
    }

    pub fn move_by(&self, id: &str, delta: i32) {
        let old = self.ids();
        if rules_ui::move_by(&mut self.rules.borrow_mut(), id, delta) {
            self.reordered(old);
        }
    }

    pub fn move_top(&self, id: &str) {
        let old = self.ids();
        if rules_ui::move_top(&mut self.rules.borrow_mut(), id) {
            self.reordered(old);
        }
    }

    pub fn reorder(&self, from: usize, to: usize) {
        let old = self.ids();
        if rules_ui::move_to(&mut self.rules.borrow_mut(), from, to) {
            self.reordered(old);
        }
    }

    pub fn duplicate(&self, id: &str) {
        let suffix = tr(self.lang(), "rules.copy_suffix");
        let new_id = uuid::Uuid::new_v4().to_string();
        let made = rules_ui::duplicate(&mut self.rules.borrow_mut(), id, &suffix, new_id);
        if let Some(n) = made {
            self.commit();
            self.refresh(None);
            self.select(&n);
        }
    }

    /// Delete a rule (the menu's, after its inline confirm; or the editor's Delete for the open one).
    pub fn remove(&self, id: &str) {
        if !rules_ui::can_delete(&self.rules.borrow(), id) {
            return; // the locked nationwide rule stays
        }
        let was_selected = *self.selected.borrow() == id;
        let was_draft = self.draft_id().as_deref() == Some(id);
        let next = rules_ui::remove(&mut self.rules.borrow_mut(), id);
        if was_draft {
            *self.draft.borrow_mut() = None;
        }
        self.commit();
        if was_selected {
            self.clear_pending();
            self.show(&next.unwrap_or_default());
            if let Some(ui) = self.ui.upgrade() {
                ui.set_rules_detail_open(false);
            }
        }
        self.refresh(None);
    }

    /// The rules as they are saved (without an unsaved new one): what Export writes.
    /// All rules, including an unsaved draft.
    pub fn all_rules(&self) -> Vec<PriorityRule> {
        self.rules.borrow().clone()
    }

    /// A deleted My sound: every step that used it goes back to the default sound, in saved rules and the open draft.
    pub fn forget_sound(&self, id: &str) {
        {
            let mut rules = self.rules.borrow_mut();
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
        }
        self.commit();
        if let Some(ui) = self.ui.upgrade() {
            let sel = self.selected.borrow().clone();
            if !sel.is_empty() {
                load_rule_into(&ui, &self.rules.borrow(), &sel, self.lang());
            }
        }
        self.refresh(None);
    }

    pub fn saved_rules(&self) -> Vec<PriorityRule> {
        rules_ui::persisted(&self.rules.borrow(), self.draft_id().as_deref())
    }

    /// Replace every rule (Import). The file kept as rules.json.bak is the list before.
    pub fn replace_all(&self, rules: Vec<PriorityRule>) {
        *self.draft.borrow_mut() = None;
        *self.rules.borrow_mut() = rules;
        self.commit();
        self.clear_pending();
        let first = self.rules.borrow().first().map(|r| r.id.clone()).unwrap_or_default();
        self.show(&first);
        self.refresh(None);
    }

    pub fn remove_selected(&self) {
        let id = self.selected.borrow().clone();
        if !id.is_empty() {
            self.remove(&id);
        }
    }

    /// Language change: row text, the count and the validation line are rebuilt.
    pub fn relabel(&self) {
        *self.need.borrow_mut() = "\u{0}".into();
        self.refresh(None);
        self.sync_state();
    }

    pub fn wire(self: &Rc<Self>, ui: &AppWindow) {
        let c = self.clone();
        ui.on_select_rule(move |id| c.select(id.as_str()));
        let c = self.clone();
        ui.on_playback_toggle(move |p| c.playback_toggle(p));
        let c = self.clone();
        ui.on_playback_move(move |p, d| c.playback_move(p, d));
        let c = self.clone();
        ui.on_new_rule(move || c.new_rule());
        let c = self.clone();
        ui.on_save_rule(move || {
            c.save();
        });
        let c = self.clone();
        ui.on_discard_rule(move || c.discard());
        let c = self.clone();
        ui.on_delete_rule(move || c.remove_selected());
        let c = self.clone();
        ui.on_rules_back(move || c.back());
        let c = self.clone();
        ui.on_pending_resolve(move |save| c.resolve_pending(save));
        let c = self.clone();
        ui.on_rule_toggle(move |id, on| c.toggle(id.as_str(), on));
        let c = self.clone();
        ui.on_rule_move(move |id, d| c.move_by(id.as_str(), d));
        let c = self.clone();
        ui.on_rule_move_top(move |id| c.move_top(id.as_str()));
        let c = self.clone();
        ui.on_rule_duplicate(move |id| c.duplicate(id.as_str()));
        let c = self.clone();
        ui.on_rule_remove(move |id| c.remove(id.as_str()));
        let c = self.clone();
        ui.on_rule_reorder(move |from, to| c.reorder(from.max(0) as usize, to.max(0) as usize));
        self.start();
    }
}

pub fn part_key(p: warroom_core::Part) -> &'static str {
    match p {
        warroom_core::Part::Sound => "rules.playback.sound",
        warroom_core::Part::AlertType => "rules.playback.type",
        warroom_core::Part::Places => "rules.playback.places",
    }
}

/// The Hebrew phrase a clip speaks, for the row sample.
pub fn alert_phrase(clip: &str) -> &'static str {
    match clip {
        "threat0" => "אזעקה",
        "threat1" => "אירוע חומרים מסוכנים",
        "threat2" => "חדירת מחבלים",
        "threat3" => "רעידת אדמה",
        "threat4" => "צונאמי",
        "threat5" => "חדירת כלי טיס עוין",
        "threat7" => "אירוע כימי",
        "threat9" => "תרגיל פיקוד העורף",
        "early_warning" => "התרעה מקדימה",
        _ => "התרעה",
    }
}
