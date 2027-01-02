//! Sound picker contents (spec 27.6): built-in sounds, then "My sounds", then "Add a sound…".
//! Choices are mapped by stable sound id, because importing a sound changes indexes.

use std::cell::RefCell;
use std::path::PathBuf;

use warroom_core::{tr, Lang};

use crate::custom_sounds;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// The rule picker's "alert sound" default (index 0).
    Default,
    Sound(String),
    Heading,
    Add,
}

thread_local! {
    static DATA: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static RULE: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
    static SETTINGS: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
    static CLEAR: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
}

pub fn set_data_dir(dir: PathBuf) {
    DATA.with(|d| *d.borrow_mut() = Some(dir));
}

pub fn data_dir() -> Option<PathBuf> {
    DATA.with(|d| d.borrow().clone())
}

fn tail(entries: &mut Vec<Entry>, lang: Lang) -> (Vec<String>, Vec<bool>) {
    let custom = data_dir().map(|d| custom_sounds::load(&d)).unwrap_or_default();
    if !custom.is_empty() {
        entries.push(Entry::Heading);
        for c in custom {
            entries.push(Entry::Sound(c.id));
        }
    }
    entries.push(Entry::Add);
    let labels = entries
        .iter()
        .map(|e| match e {
            Entry::Default => tr(lang, "rules.use_default_sound"),
            Entry::Sound(id) => label_of(id, lang),
            Entry::Heading => tr(lang, "mysounds.group"),
            Entry::Add => tr(lang, "mysounds.add"),
        })
        .collect();
    let headings = entries.iter().map(|e| *e == Entry::Heading).collect();
    (labels, headings)
}

pub fn label_of(id: &str, lang: Lang) -> String {
    if custom_sounds::is_custom(id) {
        return data_dir().and_then(|d| custom_sounds::name_of(&d, id)).unwrap_or_else(|| id.to_string());
    }
    if id == warroom_core::sounds::EVENT_ENDED_CHOICE.id {
        let c = &warroom_core::sounds::EVENT_ENDED_CHOICE;
        return if lang == Lang::He { c.he } else { c.en }.to_string();
    }
    let l = warroom_core::sounds::label(id, lang);
    if l.is_empty() { id.to_string() } else { l.to_string() }
}

/// Rule step picker: default, catalog, My sounds, Add.
pub fn rule_list(lang: Lang) -> (Vec<String>, Vec<bool>) {
    let mut e = vec![Entry::Default];
    e.extend(warroom_core::sounds::CATALOG.iter().map(|c| Entry::Sound(c.id.to_string())));
    let out = tail(&mut e, lang);
    RULE.with(|r| *r.borrow_mut() = e);
    out
}

/// Settings alert / other alerts picker.
pub fn settings_list(lang: Lang) -> (Vec<String>, Vec<bool>) {
    let mut e: Vec<Entry> = warroom_core::sounds::CATALOG.iter().map(|c| Entry::Sound(c.id.to_string())).collect();
    let out = tail(&mut e, lang);
    SETTINGS.with(|r| *r.borrow_mut() = e);
    out
}

/// Settings end-of-alert picker.
pub fn clear_list(lang: Lang) -> (Vec<String>, Vec<bool>) {
    let mut e: Vec<Entry> = warroom_core::sounds::clear_sound_choices().iter().map(|c| Entry::Sound(c.id.to_string())).collect();
    let out = tail(&mut e, lang);
    CLEAR.with(|r| *r.borrow_mut() = e);
    out
}

fn entry(list: &'static std::thread::LocalKey<RefCell<Vec<Entry>>>, i: i32) -> Option<Entry> {
    if i < 0 {
        return None;
    }
    list.with(|l| l.borrow().get(i as usize).cloned())
}

fn index_of(list: &'static std::thread::LocalKey<RefCell<Vec<Entry>>>, id: &str) -> Option<i32> {
    list.with(|l| l.borrow().iter().position(|e| matches!(e, Entry::Sound(s) if s == id)).map(|i| i as i32))
}

pub fn rule_entry(i: i32) -> Option<Entry> {
    entry(&RULE, i)
}
pub fn settings_entry(i: i32) -> Option<Entry> {
    entry(&SETTINGS, i)
}
pub fn clear_entry(i: i32) -> Option<Entry> {
    entry(&CLEAR, i)
}
pub fn rule_index_of(id: &str) -> Option<i32> {
    index_of(&RULE, id)
}
pub fn settings_index_of(id: &str) -> Option<i32> {
    index_of(&SETTINGS, id)
}
pub fn clear_index_of(id: &str) -> Option<i32> {
    index_of(&CLEAR, id)
}
