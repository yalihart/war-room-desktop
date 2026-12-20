//! Keyboard access to the Rules list: the ⋯ menu and the position numbers.
//! These drive the real `RulesList` component with key events on Slint's testing backend.

use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

slint::slint! {
    #[edition = "1.19"]
    import { RulesList, RuleRowData } from "ui/rules.slint";
    export { RuleRowData }
    export component Harness inherits Window {
        width: 420px; height: 640px;
        in property <[RuleRowData]> rows;
        out property <int> menu-row <=> l.menu-row;
        out property <int> menu-item <=> l.menu-item;
        out property <bool> menu-confirm <=> l.menu-confirm;
        in-out property <string> log;
        public function focus-list() { l.focus-list(); }
        l := RulesList {
            width: parent.width; height: parent.height;
            rows: root.rows;
            t-up: "Up"; t-down: "Down"; t-top: "Top"; t-dup: "Dup"; t-del: "Del"; t-del-q: "Sure?"; t-yes: "Yes"; t-no: "No";
            open(id) => { root.log += "open:" + id + ";"; }
            move-by(id, d) => { root.log += "move:" + id + ":" + d + ";"; }
            move-top(id) => { root.log += "top:" + id + ";"; }
            duplicate(id) => { root.log += "dup:" + id + ";"; }
            remove(id) => { root.log += "del:" + id + ";"; }
        }
    }
}

fn rows(n: usize) -> ModelRc<RuleRowData> {
    let v: Vec<RuleRowData> = (0..n)
        .map(|i| RuleRowData {
            id: format!("r{i}").into(),
            n: i as i32 + 1,
            title: format!("Rule {i}").into(),
            sub: "sub".into(),
            glyph1: -1,
            glyph2: -1,
            enabled: true,
            draft: false,
            can_up: i > 0,
            can_down: i + 1 < n,
            can_top: i > 0,
            locked: false,
            off: 0.0,
            settle: false,
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(v)))
}

fn setup(n: usize) -> Harness {
    i_slint_backend_testing::init_no_event_loop();
    let h = Harness::new().unwrap();
    h.set_rows(rows(n));
    h.show().unwrap();
    h.invoke_focus_list();
    h
}

fn press(h: &Harness, k: Key) {
    let t: SharedString = k.into();
    h.window().dispatch_event(WindowEvent::KeyPressed { text: t.clone() });
    h.window().dispatch_event(WindowEvent::KeyReleased { text: t });
}
fn press_ch(h: &Harness, c: &str) {
    let t: SharedString = c.into();
    h.window().dispatch_event(WindowEvent::KeyPressed { text: t.clone() });
    h.window().dispatch_event(WindowEvent::KeyReleased { text: t });
}
fn shift(h: &Harness, down: bool) {
    let t: SharedString = Key::Shift.into();
    if down {
        h.window().dispatch_event(WindowEvent::KeyPressed { text: t });
    } else {
        h.window().dispatch_event(WindowEvent::KeyReleased { text: t });
    }
}
/// Tab from the list to the ⋯ of the first row (list → switch → ⋯).
fn to_more(h: &Harness) {
    press_ch(h, "\t");
    press_ch(h, "\t");
}

#[test]
fn menu_opens_with_enter_on_the_more_button() {
    let h = setup(4);
    to_more(&h);
    press_ch(&h, "\n");
    assert_eq!(h.get_menu_row(), 0, "Enter on ⋯ opens that row's menu");
    assert!(h.get_log().is_empty(), "it must not have opened the rule instead");
}

#[test]
fn menu_opens_with_space_on_the_more_button() {
    let h = setup(4);
    to_more(&h);
    press_ch(&h, " ");
    assert_eq!(h.get_menu_row(), 0);
}

#[test]
fn menu_opens_from_the_focused_row_with_shift_f10_and_the_menu_key() {
    let h = setup(4);
    press(&h, Key::DownArrow); // the ring goes to row 0
    press(&h, Key::DownArrow); // row 1
    shift(&h, true);
    press(&h, Key::F10);
    shift(&h, false);
    assert_eq!(h.get_menu_row(), 1, "Shift+F10 opens the menu of the row with the ring");
    press(&h, Key::Escape);
    assert_eq!(h.get_menu_row(), -1);
    h.invoke_focus_list();
    press(&h, Key::Menu);
    assert_eq!(h.get_menu_row(), 1, "the Menu key does the same");
}

#[test]
fn arrows_move_through_enabled_items_and_enter_or_space_activates() {
    let h = setup(4);
    press(&h, Key::DownArrow); // row 0 has the ring: it cannot move up or to the top
    press(&h, Key::Menu);
    assert_eq!(h.get_menu_row(), 0);
    assert_eq!(h.get_menu_item(), 1, "the first enabled item (Move up is disabled on row 0)");
    press(&h, Key::DownArrow);
    assert_eq!(h.get_menu_item(), 3, "Move to top is disabled too: the next one is Duplicate");
    press(&h, Key::DownArrow);
    assert_eq!(h.get_menu_item(), 4);
    press(&h, Key::DownArrow);
    assert_eq!(h.get_menu_item(), 4, "no wrap");
    press(&h, Key::UpArrow);
    press(&h, Key::UpArrow);
    assert_eq!(h.get_menu_item(), 1);
    press(&h, Key::UpArrow);
    assert_eq!(h.get_menu_item(), 1, "stays on the first enabled item");
    press_ch(&h, "\n"); // Move down
    assert_eq!(h.get_log().as_str(), "move:r0:1;");
    assert_eq!(h.get_menu_row(), -1, "an action closes the menu");

    h.set_log("".into());
    h.invoke_focus_list();
    press(&h, Key::Menu);
    press(&h, Key::DownArrow);
    assert_eq!(h.get_menu_item(), 3);
    press_ch(&h, " "); // Duplicate
    assert_eq!(h.get_log().as_str(), "dup:r0;");
}

#[test]
fn delete_asks_first_and_defaults_to_no() {
    let h = setup(3);
    press(&h, Key::DownArrow);
    press(&h, Key::Menu);
    press(&h, Key::End);
    assert_eq!(h.get_menu_item(), 4);
    press_ch(&h, "\n");
    assert!(h.get_menu_confirm());
    assert_eq!(h.get_menu_item(), 1, "the safe answer is focused");
    press_ch(&h, "\n");
    assert!(h.get_log().is_empty(), "No deletes nothing");
    assert!(!h.get_menu_confirm());
    assert_eq!(h.get_menu_row(), 0, "and the menu is still open on Delete");
    press_ch(&h, "\n");
    press(&h, Key::LeftArrow);
    assert_eq!(h.get_menu_item(), 0);
    press_ch(&h, " ");
    assert_eq!(h.get_log().as_str(), "del:r0;");
}

#[test]
fn escape_closes_and_focus_returns_to_the_more_button() {
    let h = setup(4);
    to_more(&h);
    press_ch(&h, "\n");
    assert_eq!(h.get_menu_row(), 0);
    press(&h, Key::Escape);
    assert_eq!(h.get_menu_row(), -1);
    // focus is back on ⋯: Enter opens the menu again, and the rule was never opened
    press_ch(&h, "\n");
    assert_eq!(h.get_menu_row(), 0, "Esc returned focus to ⋯");
    assert!(h.get_log().is_empty());
    press(&h, Key::Escape);
    press(&h, Key::Menu);
    assert_eq!(h.get_menu_row(), 0, "the Menu key works on ⋯ as well");
}

#[test]
fn the_list_ignores_menu_keys_when_it_has_no_rows() {
    let h = setup(0);
    press(&h, Key::Menu);
    assert_eq!(h.get_menu_row(), -1);
}

#[test]
fn the_position_follows_the_rows_place() {
    // The number is read from the row's own (animated) y, so while a row slides it shows the places in between
    // and with no animation (reduced motion: duration 0) it is the final number at once.
    let src = include_str!("../ui/rules.slint");
    assert!(src.contains("num: Math.max(1, Math.round(self.y / root.h) + 1);"));
    assert!(src.contains("text: \"\\{root.num}\""));
}
