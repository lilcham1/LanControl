//! Keeps a key or click that was meant for one picture from acting on the
//! next: a key that is still held, and the second half of a double-click.

use crate::ui::editor::EditorStep;
use crate::ui::notices::NoticeId;
use eframe::egui::{Event, Key, PointerButton, Pos2, RawInput};
use std::path::PathBuf;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetDoubleClickTime, VK_DELETE, VK_ESCAPE, VK_N, VK_RETURN, VK_SPACE,
};

/// What decides which controls there are, and where.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Scene {
    /// The open panel: the rule it edits and its step.
    pub panel: Option<(Option<usize>, EditorStep)>,
    /// Counts the changes of its list of programs.
    pub list: u32,
    /// The rule whose "Remove?" question is open.
    pub question: Option<usize>,
    /// The card for Anti-cheat mode: whether it is on, and asks.
    pub mode: (bool, bool),
    /// The settings for phone data are open.
    pub phone: bool,
    /// The list of programs that used phone data is open.
    pub phone_apps: bool,
    pub rules: usize,
    /// The apps that run.
    pub running: Vec<PathBuf>,
    pub notices: Vec<NoticeId>,
}

/// Holding one of these must not press again. (A held Space still writes in a
/// text field: that is another event.)
const PRESS_ONCE: [Key; 3] = [Key::Enter, Key::Space, Key::Escape];
/// The keys that do something, as Windows knows them.
const ACTING: [(Key, u16); 5] = [
    (Key::Enter, VK_RETURN.0),
    (Key::Space, VK_SPACE.0),
    (Key::Escape, VK_ESCAPE.0),
    (Key::Delete, VK_DELETE.0),
    (Key::N, VK_N.0),
];
/// Two presses this close, in points, can be a double-click.
const SAME_PLACE: f32 = 12.0;

/// Takes out of the input what must not act. It has to see all input before
/// egui does, in `App::raw_input_hook`.
#[derive(Debug)]
pub struct InputGuard {
    /// Keys that do nothing until they are released.
    held: Vec<Key>,
    /// What the window showed when it was last drawn.
    drawn: Option<Scene>,
    /// The last press that counted: when, where and on what.
    press: Option<(f64, Pos2, Scene)>,
    /// The button is down from a press that did not count.
    ignoring: bool,
    /// Whether a key is down now; for tests to replace, as the next one.
    pub(super) is_down: fn(Key) -> bool,
    /// The user's own setting, in seconds.
    pub(super) double_click_time: fn() -> f64,
}

impl Default for InputGuard {
    fn default() -> InputGuard {
        InputGuard { held: Vec::new(), drawn: None, press: None, ignoring: false, is_down, double_click_time }
    }
}

impl InputGuard {
    /// Call it with what is about to be drawn.
    pub(super) fn drawing(&mut self, scene: Scene) {
        self.drawn = Some(scene);
    }

    /// `scene` is what there is now; it can have changed since it was drawn.
    pub(super) fn filter(&mut self, scene: &Scene, input: &mut RawInput) {
        let now = input.time.unwrap_or_default();
        input.events.retain(|event| match event {
            Event::Key { key, pressed, .. } => self.key(*key, *pressed),
            Event::PointerButton { pos, button: PointerButton::Primary, pressed, .. } => {
                self.click(now, *pos, *pressed, scene)
            }
            Event::WindowFocused(focused) => {
                // A key can be held since before, e.g. Enter that closed the
                // Browse dialog. Its release is not seen without the focus.
                let keys = ACTING.iter().map(|(key, _)| *key);
                self.held = if *focused { keys.filter(|key| (self.is_down)(*key)).collect() } else { Vec::new() };
                true
            }
            _ => true,
        });
    }

    /// Whether this event of a key counts.
    fn key(&mut self, key: Key, pressed: bool) -> bool {
        if !pressed {
            self.held.retain(|k| *k != key);
            return true;
        }
        if self.held.contains(&key) {
            return false;
        }
        if PRESS_ONCE.contains(&key) {
            self.held.push(key);
        }
        true
    }

    /// Whether this press or release of the mouse button counts. A press does
    /// not if it was made on what is no longer there: before the change was
    /// drawn, or as a double-click whose first half made the change.
    fn click(&mut self, now: f64, pos: Pos2, pressed: bool, scene: &Scene) -> bool {
        if !pressed {
            return !std::mem::take(&mut self.ignoring);
        }
        let undrawn = self.drawn.as_ref().is_some_and(|drawn| drawn != scene);
        // Counted from the press that counted, so that this ends even if the
        // user goes on clicking.
        let second_half = self.press.as_ref().is_some_and(|(at, place, on)| {
            on != scene && now - at < (self.double_click_time)() && place.distance(pos) < SAME_PLACE
        });
        self.ignoring = undrawn || second_half;
        if !self.ignoring {
            self.press = Some((now, pos, scene.clone()));
        }
        !self.ignoring
    }
}

fn is_down(key: Key) -> bool {
    let code = ACTING.iter().find(|(k, _)| *k == key).map(|(_, code)| *code);
    // SAFETY: plain Win32 call; the top bit says that the key is down.
    code.is_some_and(|code| unsafe { GetAsyncKeyState(code.into()) } < 0)
}

fn double_click_time() -> f64 {
    // SAFETY: plain Win32 call.
    f64::from(unsafe { GetDoubleClickTime() }) / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Rule, Target};
    use crate::links::LinkId;
    use crate::ui::harness::programs;
    use crate::ui::address::Addresses;
    use crate::ui::harness::{Harness, link, rule, two_rules};
    use crate::ui::model::Severity;
    use crate::ui::views::{UiAction, WINDOW_SIZE};
    use eframe::egui::{Modifiers, Rect};

    const ADD: &str = "+  Add rule";
    const EDIT_ONE: &str = "Edit the rule for one.exe";
    const BIN_ONE: &str = "Remove the rule for one.exe";
    const PROGRAMS: [&str; 6] = ["a.exe", "b.exe", "c.exe", "d.exe", "e.exe", "f.exe"];

    fn window(rules: Vec<Rule>) -> Harness {
        let links = vec![link(1, "Ethernet", true), link(2, "Wi-Fi", true), link(3, "iPhone", true)];
        let mut h = Harness::new(WINDOW_SIZE, links, rules);
        h.apps = programs(PROGRAMS);
        h
    }

    fn event(key: Key, modifiers: Modifiers, pressed: bool) -> Event {
        Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }
    }

    /// Everything that happens while `key` is held, as Windows repeats it.
    fn hold(h: &mut Harness, modifiers: Modifiers, key: Key) -> Vec<UiAction> {
        let mut out = Vec::new();
        for _ in 0..40 {
            let actions = h.frame(vec![event(key, modifiers, true)]).0;
            out.extend(h.react(actions));
        }
        h.frame(vec![event(key, modifiers, false)]);
        out
    }

    fn focus(h: &mut Harness, label: &str) {
        for _ in 0..60 {
            if h.focused().as_deref() == Some(label) {
                return;
            }
            h.press(Key::Tab);
        }
        panic!("no Tab reaches {label}");
    }

    fn click(h: &mut Harness, at: Pos2) -> Vec<UiAction> {
        let actions = h.click_at(at);
        h.react(actions)
    }

    /// Clicks again, `gap` s after the last time; the window is drawn in
    /// between.
    fn again(h: &mut Harness, gap: f64, at: Pos2) -> Vec<UiAction> {
        h.frame(Vec::new());
        click_now(h, gap, at)
    }

    fn click_now(h: &mut Harness, gap: f64, at: Pos2) -> Vec<UiAction> {
        h.time += gap;
        let mut out = Vec::new();
        for pressed in [true, false] {
            let button = PointerButton::Primary;
            let events = vec![Event::PointerMoved(at), Event::PointerButton { pos: at, button, pressed, modifiers: Modifiers::NONE }];
            let actions = h.frame(events).0;
            out.extend(h.react(actions));
        }
        out
    }

    fn step(h: &Harness) -> Option<EditorStep> {
        h.window.editor.as_ref().map(|p| p.editor.step)
    }

    fn picked(h: &Harness) -> usize {
        h.window.editor.as_ref().map_or(0, |p| p.editor.selected.len())
    }

    // ---- held keys ----

    #[test]
    fn a_held_key_opens_once_and_does_nothing_in_what_it_opened() {
        for key in [Key::Enter, Key::Space] {
            let mut h = window(two_rules());
            focus(&mut h, EDIT_ONE);
            assert_eq!(hold(&mut h, Modifiers::NONE, key), [UiAction::EditRule(0)], "{key:?}");
            assert!(step(&h) == Some(EditorStep::Connection) && picked(&h) == 1, "{key:?}");

            let mut h = window(two_rules());
            focus(&mut h, BIN_ONE);
            assert_eq!(hold(&mut h, Modifiers::NONE, key), [], "{key:?}");
            assert_eq!(h.focused().as_deref(), Some("No"), "{key:?}");

            let mut h = window(two_rules());
            h.invoke("Settings");
            focus(&mut h, ADD);
            assert_eq!(hold(&mut h, Modifiers::NONE, key), [UiAction::AddRule], "{key:?}");
            assert_eq!(step(&h), Some(EditorStep::Program), "{key:?}");
            focus(&mut h, "a.exe");
            assert_eq!(hold(&mut h, Modifiers::NONE, key), [], "{key:?}");
            assert!(step(&h) == Some(EditorStep::Connection) && picked(&h) == 0, "{key:?}");
            // Released and pressed again it works.
            if key == Key::Space {
                h.press(key);
                assert_eq!(picked(&h), 1);
            }
        }
    }

    #[test]
    fn holding_a_key_does_the_rest_only_once_too() {
        let mut h = window(two_rules());
        assert_eq!(hold(&mut h, Modifiers::CTRL, Key::N), [UiAction::AddRule]);
        let mut h = window(two_rules());
        focus(&mut h, EDIT_ONE);
        assert_eq!(hold(&mut h, Modifiers::NONE, Key::Delete), []);
        assert_eq!(h.focused().as_deref(), Some("No"));

        let mut h = window(two_rules());
        focus(&mut h, "Show IP addresses");
        for (n, want) in [(1, Addresses::Shown), (2, Addresses::Hidden)] {
            hold(&mut h, Modifiers::NONE, Key::Enter);
            assert!(h.window.addresses == want, "{n}");
        }
        for n in 0..3 {
            h.notices.push(format!("{n}"), Severity::Error);
        }
        focus(&mut h, "Dismiss error: 2");
        assert_eq!(hold(&mut h, Modifiers::NONE, Key::Enter).len(), 1);
        assert_eq!(h.notices.items().len(), 2);
    }

    /// egui forgets which keys are down when the window loses the focus, as
    /// it does to the Browse dialog. Enter there comes back with the focus.
    #[test]
    fn a_key_held_since_another_window_does_nothing() {
        let mut h = window(two_rules());
        focus(&mut h, EDIT_ONE);
        h.frame(vec![Event::WindowFocused(false)]);
        h.window.input.is_down = |key| key == Key::Enter;
        h.frame(vec![Event::WindowFocused(true)]);
        assert_eq!(hold(&mut h, Modifiers::NONE, Key::Enter), []);
        assert_eq!(hold(&mut h, Modifiers::NONE, Key::Enter), [UiAction::EditRule(0)]);
    }

    #[test]
    fn a_release_that_never_came_does_not_block_the_key() {
        let mut h = window(two_rules());
        focus(&mut h, "Show IP addresses");
        h.frame(vec![event(Key::Enter, Modifiers::NONE, true)]);
        h.frame(vec![Event::WindowFocused(false)]);
        h.frame(vec![Event::WindowFocused(true)]);
        h.frame(vec![event(Key::Enter, Modifiers::NONE, true)]);
        assert!(h.window.addresses == Addresses::Hidden, "shown and hidden again");
    }

    // ---- double-clicks ----

    /// The panel's second step for a.exe, with the first connection ticked.
    fn ticked(h: &mut Harness) {
        h.react(vec![UiAction::AddRule]);
        for label in ["a.exe", "Ethernet, default"] {
            let at = h.node(label).center();
            click(h, at);
        }
        assert!(step(h) == Some(EditorStep::Connection) && picked(h) == 1);
    }

    /// Clicks `at`, then `more` times quickly; what the later clicks did.
    fn clicks(h: &mut Harness, at: Pos2, more: usize) -> Vec<UiAction> {
        click(h, at);
        (0..more).flat_map(|_| again(h, 0.1, at)).collect()
    }

    #[test]
    fn a_double_click_on_a_program_ticks_nothing() {
        for more in [1, 2] {
            for name in PROGRAMS {
                let mut h = window(Vec::new());
                h.react(vec![UiAction::AddRule]);
                let row = h.node(name);
                for x in [0.1, 0.3, 0.7] {
                    h.react(vec![UiAction::AddRule]);
                    let at = Pos2::new(row.left() + x * row.width(), row.center().y);
                    assert_eq!(clicks(&mut h, at, more), []);
                    assert!(step(&h) == Some(EditorStep::Connection) && picked(&h) == 0, "{name} at {x}, {more} more");
                }
            }
        }
    }

    #[test]
    fn a_double_click_on_a_button_of_the_panel_presses_only_that() {
        for more in [1, 2] {
            let mut h = window(two_rules());
            ticked(&mut h);
            let back = h.node("Back").center();
            assert_eq!(clicks(&mut h, back, more), [], "Back, then Browse…");
            assert_eq!(step(&h), Some(EditorStep::Program));
            let next = h.node("Next").center();
            assert_eq!(clicks(&mut h, next, more), [], "Next, then Save");
            assert_eq!(step(&h), Some(EditorStep::Connection));
        }
    }

    /// Where the rules are behind the panel depends on the window, so the
    /// page is moved to have a pencil or a bin under each button.
    #[test]
    fn a_double_click_that_closes_the_panel_presses_nothing_behind_it() {
        let many = || (0..12).map(|n| rule(&format!(r"C:\a\{n}.exe"), Target::Link(LinkId("{1}".into())))).collect();
        for label in ["Save", "Cancel"] {
            let mut pressed_behind = 0;
            for width in (560..=820).step_by(4) {
                let mut h = window(many());
                h.size = [width as f32, 700.0];
                // Cancel is furthest to the right in the first step.
                if label == "Save" { ticked(&mut h) } else { drop(h.react(vec![UiAction::AddRule])) }
                let at = h.node(label).center();
                assert_eq!(clicks(&mut h, at, 1), [], "{label} at {width}");
                assert!(step(&h).is_none() && h.window.confirm_delete.at().is_none(), "{label} at {width}");
                // A click later does press what is there.
                click(&mut h, at);
                pressed_behind += usize::from(step(&h).is_some() || h.window.confirm_delete.at().is_some());
            }
            assert!(pressed_behind > 0, "{label}: no width had a button behind it");
        }
    }

    #[test]
    fn a_double_click_on_a_rules_buttons_presses_only_that() {
        for more in [1, 2] {
            for x in [0.1, 0.5, 0.9] {
                let on = |r: Rect| Pos2::new(r.left() + x * r.width(), r.center().y);
                let mut h = window(two_rules());
                let bin = on(h.node(BIN_ONE));
                assert_eq!(clicks(&mut h, bin, more), [], "the bin, then Yes or No");
                assert_eq!(h.window.confirm_delete.at(), Some(0), "the bin, then No");
                for (label, left) in [("No", 2), ("Yes", 1)] {
                    let mut h = window(two_rules());
                    click(&mut h, bin);
                    let answer = on(h.node(label));
                    assert_eq!(clicks(&mut h, answer, more), [], "{label}, then what is under it");
                    assert!(h.window.confirm_delete.at().is_none() && step(&h).is_none(), "{label}");
                    assert_eq!(h.config.rules.len(), left);
                }
                let mut h = window(two_rules());
                let pencil = on(h.node(EDIT_ONE));
                assert_eq!(clicks(&mut h, pencil, more), []);
                assert!(step(&h) == Some(EditorStep::Connection) && picked(&h) == 1);
            }
        }
    }

    /// The section below moves up when the last notice goes.
    #[test]
    fn a_double_click_on_a_notices_cross_dismisses_one_and_shows_no_address() {
        for n in 1..=3 {
            let mut h = window(two_rules());
            for i in 0..n {
                h.notices.push(format!("{i}"), Severity::Error);
            }
            let cross = h.node("Dismiss error: 0").center();
            clicks(&mut h, cross, 1);
            assert_eq!(h.notices.items().len(), n - 1);
            assert!(h.window.addresses == Addresses::Hidden);
        }
    }

    #[test]
    fn a_quick_single_click_on_the_next_step_counts() {
        let mut h = window(Vec::new());
        h.react(vec![UiAction::AddRule]);
        let row = h.node("a.exe");
        click(&mut h, row.center());
        let card = h.node("iPhone, up").center();
        assert!(card.distance(row.center()) > SAME_PLACE);
        again(&mut h, 0.02, card);
        assert_eq!(picked(&h), 1, "somewhere else");

        let mut h = window(Vec::new());
        ticked(&mut h);
        let at = h.node("Back").center();
        click(&mut h, at);
        assert_eq!(again(&mut h, 0.5, at), [UiAction::BrowseProgram], "in the same place, later");
    }

    /// While a slow step blocks the window, clicks wait; they were made on
    /// the old picture, however late they arrive.
    #[test]
    fn a_click_made_before_the_new_step_was_drawn_does_not_count() {
        let mut h = window(Vec::new());
        ticked(&mut h);
        let at = h.node("Back").center();
        h.click_at(at);
        assert_eq!(click_now(&mut h, 3.0, at), []);
        assert_eq!(step(&h), Some(EditorStep::Program));
    }

    #[test]
    fn a_double_click_where_nothing_changes_is_two_clicks() {
        let mut h = window(Vec::new());
        ticked(&mut h);
        let at = h.node("Wi-Fi, up").center();
        click(&mut h, at);
        assert_eq!(picked(&h), 2);
        again(&mut h, 0.1, at);
        assert_eq!(picked(&h), 1);
    }
}
