//! The card for Anti-cheat mode: the question before it is switched, and what
//! there is to know and choose while it is on.

use crate::ui::model::Status;
use crate::ui::theme::Palette;
use crate::ui::views::{FocusOn, UiAction, ViewState, WindowState};
use crate::ui::widgets::{card, follow_focus, name_text, primary_button, switch};
use eframe::egui::{Button, Key, Label, Modifiers, Role, Ui, WidgetInfo};

pub(super) const SWITCH: &str = "Anti-cheat mode";

const ON_QUESTION: (&str, &str, &str) = (
    "Turn on Anti-cheat mode?",
    "LanControl stops using its network driver. Connections that it moved are cut, so don't do this during a match. \
     Restart your PC afterwards.",
    "Turn on",
);
const OFF_QUESTION: (&str, &str, &str) = (
    "Turn off Anti-cheat mode?",
    "LanControl loads its network driver again. Close games with strict anti-cheat first.",
    "Turn off",
);
const RESTART: &str = "Restart your PC before you play: the driver stays loaded until then. \
                       Choose Restart, as Shut down can keep it loaded.";
const READY: &str = "The network driver is not loaded.";
const LIMITS: &str = "Your rules now move downloads and web traffic only. Games and calls always use this connection.";

/// The switch in the settings. It only opens the question; `true` when it
/// was clicked.
pub(super) fn mode_switch(ui: &mut Ui, s: &ViewState, w: &mut WindowState, p: &Palette) -> bool {
    let mut on = s.config.anticheat_mode;
    let clicked = switch(ui, &mut on, SWITCH, p).clicked();
    if clicked {
        w.confirm_delete.close();
        w.asks_mode = !w.asks_mode;
        w.focus = w.asks_mode.then_some(FocusOn::ModeQuestion);
    }
    clicked
}

/// The card, if the mode is on or asked about.
pub(super) fn mode_card(ui: &mut Ui, s: &ViewState, w: &mut WindowState, p: &Palette, out: &mut Vec<UiAction>) {
    if !w.asks_mode && !s.config.anticheat_mode {
        return;
    }
    card(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.add_space(6.0);
        if w.asks_mode {
            question(ui, s, w, p, out);
        } else {
            state(ui, s, p, out);
        }
        ui.add_space(6.0);
    });
    ui.add_space(6.0);
}

fn question(ui: &mut Ui, s: &ViewState, w: &mut WindowState, p: &Palette, out: &mut Vec<UiAction>) {
    let turn_on = !s.config.anticheat_mode;
    let (title, text, yes) = if turn_on { ON_QUESTION } else { OFF_QUESTION };
    ui.label(name_text(title));
    ui.add(Label::new(text).wrap());
    ui.horizontal(|ui| {
        let yes = primary_button(ui, yes, p);
        let no = ui.add(Button::new("Cancel"));
        // The safe one gets the focus, which also brings the card into view.
        if w.focus.take_if(|f| *f == FocusOn::ModeQuestion).is_some() {
            no.request_focus();
        }
        follow_focus(&no);
        let escape = ui.is_enabled() && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        if yes.clicked() {
            out.push(UiAction::SetAntiCheat(turn_on));
        }
        if yes.clicked() || no.clicked() || escape {
            w.asks_mode = false;
            w.focus = Some(FocusOn::Settings);
        }
    });
}

fn state(ui: &mut Ui, s: &ViewState, p: &Palette, out: &mut Vec<UiAction>) {
    ui.label(name_text("Anti-cheat mode is on"));
    match s.status {
        Status::RestartNeeded => ui.add(Label::new(name_text(RESTART).color(p.warn)).wrap()),
        Status::AntiCheat => ui.add(Label::new(READY).wrap()),
        _ => ui.add(Label::new("LanControl is getting ready.").wrap()),
    };
    ui.horizontal_wrapped(|ui| {
        ui.label("Everything uses");
        let usable = || s.links.iter().enumerate().filter(|(_, l)| l.usable());
        let chosen = usable().find(|(_, l)| s.config.main_link.as_ref() == Some(&l.id));
        let now = chosen.or_else(|| usable().find(|(_, l)| l.is_default)).map(|(i, _)| i);
        for (i, link) in usable() {
            let is_now = now == Some(i);
            let resp = ui.add(Button::selectable(is_now, link.name.as_str()).frame_when_inactive(true));
            resp.widget_info(|| WidgetInfo::selected(Role::RadioButton, true, is_now, format!("Use {} for everything", link.name)));
            follow_focus(&resp);
            if resp.clicked() && s.config.main_link.as_ref() != Some(&link.id) {
                out.push(UiAction::SetMainLink(i));
            }
        }
    });
    ui.add(Label::new(eframe::egui::RichText::new(LIMITS).small().color(p.text_muted)).wrap());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::harness::{Harness, link, rule};
    use crate::config::Target;
    use crate::links::LinkId;
    use crate::ui::settings::SETTINGS;
    use crate::ui::views::{WINDOW_MIN_SIZE, WINDOW_SIZE};

    fn window() -> Harness {
        let links = vec![link(1, "Ethernet", true), link(2, "Wi-Fi", false), link(3, "iPhone", true)];
        let to = Target::Link(LinkId("1".into()));
        Harness::new(WINDOW_SIZE, links, vec![rule("a.exe", to)])
    }

    #[test]
    fn the_switch_asks_first_both_ways() {
        let mut h = window();
        for (on, title, yes) in [(true, ON_QUESTION.0, "Turn on"), (false, OFF_QUESTION.0, "Turn off")] {
            h.invoke(SETTINGS);
            assert_eq!(h.click(SWITCH, 0), []);
            h.frame(Vec::new());
            assert!(h.places(SWITCH).is_empty() || !on, "the menu closed");
            assert_eq!(h.places(title).len(), 1);
            assert_eq!(h.focused().as_deref(), Some("Cancel"));
            assert_eq!(h.press(Key::Escape), []);
            h.frame(Vec::new());
            assert!(h.places(title).is_empty());
            assert_eq!(h.focused().as_deref(), Some(SETTINGS), "back on the gear");

            h.invoke(SETTINGS);
            h.click(SWITCH, 0);
            assert_eq!(h.click(yes, 0), [UiAction::SetAntiCheat(on)]);
            h.react(vec![UiAction::SetAntiCheat(on)]);
            assert!(h.places(title).is_empty());
            assert_eq!(h.places("Anti-cheat mode is on").len(), usize::from(on));
        }
    }

    #[test]
    fn the_card_names_the_state_and_the_usable_connections() {
        let mut h = window();
        h.config.anticheat_mode = true;
        h.status = Status::RestartNeeded;
        assert!(h.places(RESTART).len() == 1 && h.places(READY).is_empty());
        h.status = Status::AntiCheat;
        assert!(h.places(RESTART).is_empty() && h.places(READY).len() == 1);
        assert!(h.nodes().iter().all(|(n, _)| n != "Use Wi-Fi for everything"));
        let at = h.node("Use iPhone for everything").center();
        assert_eq!(h.click_at(at), [UiAction::SetMainLink(2)]);
        h.react(vec![UiAction::SetMainLink(2)]);
        assert_eq!(h.config.main_link, Some(h.links[2].id.clone()));
        assert_eq!(h.click_at(at), [], "chosen already");
    }

    #[test]
    fn the_question_is_seen_in_a_small_scrolled_window() {
        let mut h = window();
        h.size = WINDOW_MIN_SIZE;
        let to = Target::Link(LinkId("1".into()));
        h.config.rules = (0..20).map(|i| rule(&format!("{i}.exe"), to.clone())).collect();
        let last = h.node("Edit the rule for 19.exe");
        assert!(last.top() > h.size[1]);
        h.frame(vec![eframe::egui::Event::PointerMoved([200.0, 200.0].into())]);
        h.invoke("Edit the rule for 19.exe");
        h.invoke(SETTINGS);
        h.click(SWITCH, 0);
        h.frame(Vec::new());
        let cancel = h.node("Cancel");
        assert!(cancel.top() > 40.0 && cancel.bottom() < h.size[1] - 40.0, "{cancel:?}");
    }
}
