//! Keeps a Slint list model equal to a freshly computed list while touching only the rows
//! that changed. Replacing the whole model every tick makes Slint throw away and rebuild
//! every row item; with a persistent `VecModel` an unchanged list costs a comparison, and
//! an alert arriving at the top of the sidebar costs one inserted row.

use slint::{Model, ModelRc, SharedString, VecModel};
use std::rc::Rc;
use warroom_core::Lang;

/// What the UI timer last painted. A value that equals the live one means "nothing to do";
/// the starting values never equal a live one, so the first tick paints everything.
pub struct Seen {
    pub rev: u64,
    pub popup_rev: u64,
    pub history_rev: u64,
    /// The sidebar width (300 or 360) the rows were last built for. Rows measure their text against it, so a
    /// window resized across the 1240 px step rebuilds them.
    pub side_w: f32,
    pub lang: Option<Lang>,
    pub hist_query: SharedString,
    pub hist_filter: i32,
    pub popup_index: i32,
    pub now_s: i64,
    /// The card's last state (-1 when closed), for cross-fades.
    pub card_state: i32,
    /// The open card's top place for the shelter line (rockets?, place) and the text last shown.
    pub shelter: (bool, Option<crate::sidebar::TopPlace>),
    pub shelter_text: Option<String>,
    pub when_text: Option<String>,
    /// queued Event-over cards while nothing is live (each closes 10 s after it was first seen
    /// finished, shown or not), when each was first seen, and the ids already asked to leave the queue.
    pub finished: Vec<String>,
    pub over_since: std::collections::HashMap<String, i64>,
    pub drop_sent: std::collections::HashSet<String>,
    /// Alert ids already shown as a card, so only a new alert enters with motion.
    pub shown_cards: std::collections::HashSet<String>,
    pub flood: crate::motion::FloodGuard,
    pub flooding: bool,
    /// Whether the Earlier section was open when the rows were built (None before the first build).
    pub earlier_open: Option<bool>,
}

impl Seen {
    /// True when the sidebar width differs from the one the rows were built for (the first call always is).
    pub fn side_width_changed(&mut self, w: f32) -> bool {
        let changed = (self.side_w - w).abs() > 0.5;
        self.side_w = w;
        changed
    }
}

impl Default for Seen {
    fn default() -> Self {
        Self {
            rev: 0,
            popup_rev: 0,
            history_rev: 0,
            side_w: 0.0,
            earlier_open: None,
            lang: None,
            hist_query: SharedString::from("\u{0}"),
            hist_filter: i32::MIN,
            popup_index: -1,
            now_s: i64::MIN,
            card_state: -1,
            shelter: (false, None),
            shelter_text: None,
            when_text: None,
            finished: Vec::new(),
            over_since: std::collections::HashMap::new(),
            drop_sent: std::collections::HashSet::new(),
            shown_cards: std::collections::HashSet::new(),
            flood: crate::motion::FloodGuard::default(),
            flooding: false,
        }
    }
}

/// A persistent list model plus a copy of what it holds, so the next update is compared
/// against plain memory instead of reading rows back out of Slint.
pub struct RowSync<T: Clone + PartialEq + 'static> {
    model: Rc<VecModel<T>>,
    shown: Vec<T>,
    replaced: bool,
}

impl<T: Clone + PartialEq + 'static> Default for RowSync<T> {
    fn default() -> Self {
        Self { model: Rc::new(VecModel::default()), shown: Vec::new(), replaced: false }
    }
}

/// How far the keyed update looks ahead to line two lists up again after a difference.
const LOOK_AHEAD: usize = 32;

impl<T: Clone + PartialEq + 'static> RowSync<T> {
    /// The model to hand to the window, once.
    pub fn model(&self) -> ModelRc<T> {
        ModelRc::from(self.model.clone())
    }

    /// After an update that swapped in a fresh model (see [`RowSync::sync_keyed`]): the model
    /// the window has to be given again. `None` when the window's model is still the right one.
    pub fn take_replaced(&mut self) -> Option<ModelRc<T>> {
        if std::mem::take(&mut self.replaced) {
            Some(self.model())
        } else {
            None
        }
    }

    #[cfg(test)]
    fn rows(&self) -> Vec<T> {
        (0..self.model.row_count()).filter_map(|i| self.model.row_data(i)).collect()
    }

    /// Makes the model equal to `new` without keys: the common head and tail are left
    /// alone, rows in the differing middle are overwritten in place and the surplus is
    /// removed or inserted. Returns how many rows were set, inserted or removed.
    pub fn sync(&mut self, new: Vec<T>) -> usize {
        let old_n = self.shown.len();
        let new_n = new.len();
        let mut head = 0;
        while head < old_n && head < new_n && self.shown[head] == new[head] {
            head += 1;
        }
        let mut tail = 0;
        while tail < old_n - head && tail < new_n - head && self.shown[old_n - 1 - tail] == new[new_n - 1 - tail] {
            tail += 1;
        }
        let old_mid = old_n - head - tail;
        let new_mid = new_n - head - tail;
        let overlap = old_mid.min(new_mid);
        let mut ops = 0;
        for i in 0..overlap {
            if self.shown[head + i] != new[head + i] {
                self.model.set_row_data(head + i, new[head + i].clone());
                ops += 1;
            }
        }
        if old_mid > new_mid {
            for _ in 0..old_mid - new_mid {
                self.model.remove(head + overlap);
                ops += 1;
            }
        } else {
            for (at, row) in new.iter().enumerate().skip(head + overlap).take(new_mid - overlap) {
                self.model.insert(at, row.clone());
                ops += 1;
            }
        }
        self.shown = new;
        ops
    }

    /// Like [`RowSync::sync`] for lists whose rows have a key, where rows come and go all
    /// over the list (the sidebar is ordered by city id, so a new alert lands anywhere).
    /// Both lists are walked together; a row that is new is inserted where it belongs, a
    /// row that is gone is removed, a row with the same key is set only if it differs.
    /// When the two lists disagree about order the walk degrades to overwriting rows, so
    /// the result is always equal to `new`.
    ///
    /// Slint renumbers every row after an insert or a removal, so a burst of them on a long
    /// list costs more than a new model, which Slint rebuilds lazily at the next paint. Past
    /// [`SWAP_AFTER`] inserts and removals on a list longer than [`LONG_LIST`] the model is
    /// swapped for a new one and [`RowSync::take_replaced`] hands it out.
    pub fn sync_keyed<K: PartialEq>(&mut self, new: Vec<T>, key: impl Fn(&T) -> K) -> usize {
        let mut ops: Vec<Op> = Vec::new();
        let mut i = 0; // next unread row of the old list
        let mut j = 0; // next unread row of the new list
        let mut pos = 0; // where the model is up to; old rows before `i` are already settled
        while i < self.shown.len() && j < new.len() {
            if key(&self.shown[i]) == key(&new[j]) {
                if self.shown[i] != new[j] {
                    ops.push(Op::Set(pos, j));
                }
                i += 1;
                j += 1;
                pos += 1;
                continue;
            }
            // The old row reappears a little further down the new list: what lies between is new.
            let old_key = key(&self.shown[i]);
            let ahead_new = (j + 1..new.len().min(j + LOOK_AHEAD)).find(|n| key(&new[*n]) == old_key);
            if let Some(found) = ahead_new {
                for n in j..found {
                    ops.push(Op::Insert(pos, n));
                    pos += 1;
                }
                j = found;
                continue;
            }
            // The new row appears a little further down the old list: what lies between is gone.
            let new_key = key(&new[j]);
            let ahead_old = (i + 1..self.shown.len().min(i + LOOK_AHEAD)).find(|o| key(&self.shown[*o]) == new_key);
            if let Some(found) = ahead_old {
                for _ in i..found {
                    ops.push(Op::Remove(pos));
                }
                i = found;
                continue;
            }
            // Neither: the row was replaced.
            ops.push(Op::Set(pos, j));
            i += 1;
            j += 1;
            pos += 1;
        }
        for _ in i..self.shown.len() {
            ops.push(Op::Remove(pos));
        }
        for n in j..new.len() {
            ops.push(Op::Insert(pos, n));
            pos += 1;
        }
        let count = ops.len();
        let shifting = ops.iter().filter(|op| !matches!(op, Op::Set(..))).count();
        if shifting > SWAP_AFTER && self.shown.len().max(new.len()) > LONG_LIST {
            self.model = Rc::new(VecModel::from(new.clone()));
            self.replaced = true;
            ops = Vec::new();
        }
        for op in ops {
            match op {
                Op::Set(at, from) => self.model.set_row_data(at, new[from].clone()),
                Op::Insert(at, from) => self.model.insert(at, new[from].clone()),
                Op::Remove(at) => {
                    self.model.remove(at);
                }
            }
        }
        self.shown = new;
        count
    }
}

/// One edit to the model, with positions in the model as it is when the edit is applied.
enum Op {
    Set(usize, usize),
    Insert(usize, usize),
    Remove(usize),
}

/// Inserts plus removals in one keyed update beyond which the model is swapped instead.
const SWAP_AFTER: usize = 4;

/// Lists up to this long are always updated row by row: renumbering them is cheap.
const LONG_LIST: usize = 64;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resize_across_the_sidebar_step_rebuilds_the_rows_once() {
        let mut seen = Seen::default();
        assert!(seen.side_width_changed(360.0), "the first tick builds");
        assert!(!seen.side_width_changed(360.0));
        assert!(seen.side_width_changed(300.0), "a 1100 px window narrows the sidebar");
        assert!(!seen.side_width_changed(300.0));
    }

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn check(from: &[&str], to: &[&str]) -> usize {
        let mut sync = RowSync::default();
        sync.sync(list(from));
        let ops = sync.sync(list(to));
        assert_eq!(sync.rows(), list(to), "from {from:?} to {to:?}");
        ops
    }

    fn check_keyed(from: &[&str], to: &[&str]) -> usize {
        let mut sync = RowSync::default();
        sync.sync_keyed(list(from), |r| r.chars().next());
        let ops = sync.sync_keyed(list(to), |r| r.chars().next());
        assert_eq!(sync.rows(), list(to), "from {from:?} to {to:?}");
        ops
    }

    #[test]
    fn an_unchanged_list_touches_nothing() {
        assert_eq!(check(&["a", "b", "c"], &["a", "b", "c"]), 0);
        assert_eq!(check(&[], &[]), 0);
        assert_eq!(check_keyed(&["a", "b", "c"], &["a", "b", "c"]), 0);
        assert_eq!(check_keyed(&[], &[]), 0);
    }

    #[test]
    fn a_row_added_at_the_front_is_one_insert_not_a_rewrite() {
        assert_eq!(check(&["b", "c", "d"], &["a", "b", "c", "d"]), 1);
        assert_eq!(check(&["c", "d"], &["a", "b", "c", "d"]), 2);
        assert_eq!(check_keyed(&["b", "c", "d"], &["a", "b", "c", "d"]), 1);
    }

    #[test]
    fn rows_added_or_dropped_at_the_end_cost_one_op_each() {
        assert_eq!(check(&["a", "b"], &["a", "b", "c", "d"]), 2);
        assert_eq!(check(&["a", "b", "c", "d"], &["a", "b"]), 2);
        assert_eq!(check_keyed(&["a", "b"], &["a", "b", "c", "d"]), 2);
        assert_eq!(check_keyed(&["a", "b", "c", "d"], &["a", "b"]), 2);
    }

    #[test]
    fn one_edited_row_is_one_set() {
        assert_eq!(check(&["a", "b", "c"], &["a", "B", "c"]), 1);
        assert_eq!(check_keyed(&["a1", "b1", "c1"], &["a1", "b2", "c1"]), 1);
    }

    #[test]
    fn a_row_removed_from_the_middle_or_the_front() {
        assert_eq!(check(&["a", "b", "c"], &["a", "c"]), 1);
        assert_eq!(check(&["a", "b", "c"], &["b", "c"]), 1);
        assert_eq!(check_keyed(&["a", "b", "c"], &["a", "c"]), 1);
        assert_eq!(check_keyed(&["a", "b", "c"], &["b", "c"]), 1);
    }

    #[test]
    fn keyed_rows_arriving_in_the_middle_cost_one_insert_each() {
        // The sidebar case: new cities land between old ones, nothing after them is rewritten.
        assert_eq!(check_keyed(&["a", "d", "g", "j"], &["a", "b", "d", "e", "g", "h", "j"]), 3);
        // Expiry removes from several places at once.
        assert_eq!(check_keyed(&["a", "b", "c", "d", "e", "f"], &["a", "c", "f"]), 3);
        // A mix: one gone, one new, one changed.
        assert_eq!(check_keyed(&["a1", "b1", "c1", "d1"], &["a1", "c2", "d1", "e1"]), 3);
    }

    #[test]
    fn anything_else_still_ends_up_equal() {
        check(&["a", "b", "c"], &["x", "y"]);
        check(&[], &["x", "y", "z"]);
        check(&["a", "b"], &[]);
        check(&["a", "b", "c", "d", "e"], &["a", "x", "c", "y", "e", "f"]);
        check(&["a", "a", "a"], &["a", "a"]);
        check(&["a", "b", "a", "b"], &["b", "a", "b", "a"]);
        check_keyed(&["a", "b", "c"], &["x", "y"]);
        check_keyed(&["a", "b", "c", "d"], &["d", "c", "b", "a"]);
        check_keyed(&["a", "a", "a"], &["a", "a"]);
        check_keyed(&["a", "b"], &[]);
    }

    #[test]
    fn a_long_run_of_removals_is_not_lost() {
        let old: Vec<String> = (0..200).map(|n| format!("{n:03}")).collect();
        let new: Vec<String> = (150..200).map(|n| format!("{n:03}")).collect();
        let mut sync = RowSync::default();
        sync.sync_keyed(old, |r| r.clone());
        sync.sync_keyed(new.clone(), |r| r.clone());
        assert_eq!(sync.rows(), new);
    }

    #[test]
    fn a_burst_on_a_long_list_swaps_the_model_and_a_trickle_does_not() {
        let old: Vec<String> = (0..300).map(|n| format!("{:03}", n * 3)).collect();
        let mut sync = RowSync::default();
        sync.sync_keyed(old.clone(), |r| r.clone());
        sync.take_replaced();
        // Two arrivals: updated in place, the window's model stays.
        let mut few = old.clone();
        few.push("999".into());
        few.push("998".into());
        few.sort();
        sync.sync_keyed(few.clone(), |r| r.clone());
        assert!(sync.take_replaced().is_none());
        assert_eq!(sync.rows(), few);
        // A dozen: a new model, equal to the list, handed out once.
        let mut many = few.clone();
        for n in 0..12 {
            many.push(format!("{:03}", n * 70 + 1));
        }
        many.sort();
        sync.sync_keyed(many.clone(), |r| r.clone());
        let fresh = sync.take_replaced().expect("swapped");
        assert_eq!((0..fresh.row_count()).filter_map(|i| fresh.row_data(i)).collect::<Vec<_>>(), many);
        assert!(sync.take_replaced().is_none());
        // Short lists never swap.
        let mut short = RowSync::default();
        short.sync_keyed((0..20).map(|n| format!("{n:02}")).collect(), |r: &String| r.clone());
        short.sync_keyed((0..20).map(|n| format!("{:02}", n + 10)).collect(), |r: &String| r.clone());
        assert!(short.take_replaced().is_none());
    }

    #[test]
    fn a_burst_on_a_long_list_converges() {
        let old: Vec<String> = (0..300).map(|n| format!("{:03}", n * 3)).collect();
        // Twelve rows arriving between old ones, one expiring, one edited.
        let mut new: Vec<String> = old.iter().filter(|r| r.as_str() != "030").cloned().collect();
        for n in 0..12 {
            new.push(format!("{:03}", n * 70 + 1));
        }
        new.sort();
        let mut sync = RowSync::default();
        sync.sync_keyed(old, |r| r.clone());
        sync.sync_keyed(new.clone(), |r| r.clone());
        assert_eq!(sync.rows(), new);
        // Two arrivals stay row by row and still end equal.
        let mut few = new.clone();
        few.push("999".into());
        few.push("998".into());
        few.sort();
        sync.sync_keyed(few.clone(), |r| r.clone());
        assert_eq!(sync.rows(), few);
    }

    #[test]
    fn random_edits_always_converge() {
        // Deterministic pseudo-random walk, for both update styles, with keys that are
        // sometimes unique and sometimes repeated, in order and out of order.
        let mut seed = 12345u64;
        let mut next = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        for round in 0..1500 {
            let make = |next: &mut dyn FnMut() -> usize| -> Vec<String> {
                let mut rows: Vec<String> = (0..next() % if round % 5 == 0 { 150 } else { 40 }).map(|_| format!("{:02}{}", next() % 50, next() % 3)).collect();
                if round % 3 == 0 {
                    rows.sort();
                }
                rows
            };
            let a = make(&mut next);
            let b = make(&mut next);
            let mut keyed = RowSync::default();
            keyed.sync_keyed(a.clone(), |r| r[..2].to_string());
            keyed.sync_keyed(b.clone(), |r| r[..2].to_string());
            assert_eq!(keyed.rows(), b, "keyed from {a:?}");
            let mut plain = RowSync::default();
            plain.sync(a.clone());
            plain.sync(b.clone());
            assert_eq!(plain.rows(), b, "plain from {a:?}");
            // And a third step from where it is.
            let c = make(&mut next);
            keyed.sync_keyed(c.clone(), |r| r[..2].to_string());
            assert_eq!(keyed.rows(), c);
        }
    }
}
