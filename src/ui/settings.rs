//! The settings, behind the gear in the header: adding a rule, starting with Windows,
//! Anti-cheat mode, updates and the log folder.

use crate::ui::anticheat::mode_switch;
use crate::ui::icons::Glyph;
use crate::ui::theme::Palette;
use crate::ui::views::{FocusOn, UiAction, ViewState, WindowState};
use crate::ui::widgets::{IconButton, icon_button, name_text, primary_button, quiet_button, switch};
use eframe::egui::{Label, Popup, PopupCloseBehavior, RichText, Sense, Ui, Vec2, vec2};

pub(super) const SETTINGS: &str = "Settings";
const UPDATES: &str = "Asks GitHub once a day whether a newer version is out. Nothing about you is sent.";
const MODE: &str = "For games whose anti-cheat may not accept LanControl's network driver. \
                    Games with strict anti-cheat can get a rule only while it is on.";

/// The gear, with a dot on it when a newer version is out, and its menu.
pub(super) fn settings_button(ui: &mut Ui, s: &ViewState, w: &mut WindowState, p: &Palette, out: &mut Vec<UiAction>) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
    let id = ui.scope_id().with("settings");
    let (tip, label) = match s.newer {
        Some(_) => ("Settings: a newer version is out", "Settings, update available"),
        None => (SETTINGS, SETTINGS),
    };
    let button = icon_button(ui, id, rect, &IconButton { glyph: Glyph::Gear, tip, label, hover: p.text }, p);
    if s.newer.is_some() {
        ui.painter().circle_filled(rect.right_top() + vec2(-7.0, 7.0), 3.5, p.accent);
    }
    if std::mem::take(&mut w.open_settings) {
        Popup::open_id(ui.ctx(), Popup::default_response_id(&button));
    }
    if w.focus.take_if(|f| *f == FocusOn::Settings).is_some() {
        button.request_focus();
    }
    Popup::menu(&button)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| menu(ui, s, w, p, out));
}

fn menu(ui: &mut Ui, s: &ViewState, w: &mut WindowState, p: &Palette, out: &mut Vec<UiAction>) {
    ui.set_width(290.0);
    ui.spacing_mut().item_spacing.y = 6.0;
    let muted = |text: &str| Label::new(RichText::new(text).small().color(p.text_muted)).wrap();
    ui.add_space(4.0);
    let hint = "For a program that is not in the list of apps (Ctrl+N)";
    if quiet_button(ui, "+  Add rule", p).on_hover_text(hint).clicked() {
        out.push(UiAction::AddRule);
        ui.close();
    }
    let mut on = s.config.start_with_windows;
    if switch(ui, &mut on, "Start with Windows", p).clicked() {
        out.push(UiAction::SetAutostart(on));
    }
    // Its question opens in the window.
    if mode_switch(ui, s, w, p) {
        ui.close();
    }
    ui.add(muted(MODE));
    ui.separator();
    match s.newer {
        Some(v) => {
            ui.label(name_text(format!("LanControl {v} is out")));
            ui.label(format!("You have {}. Quit LanControl from the tray before you replace its files.", s.version));
            if primary_button(ui, &format!("Download {v}"), p).clicked() {
                out.push(UiAction::OpenDownload);
                ui.close();
            }
        }
        None => {
            ui.label(format!("LanControl {}", s.version));
        }
    }
    let mut check = !s.config.no_update_check;
    if ui.checkbox(&mut check, "Check for updates").clicked() {
        out.push(UiAction::SetUpdateCheck(check));
    }
    ui.add(muted(UPDATES));
    ui.separator();
    let hint = "Opens the folder with LanControl's log and settings";
    if quiet_button(ui, "Open log folder", p).on_hover_text(hint).clicked() {
        out.push(UiAction::OpenLogFolder);
        ui.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::harness::{Harness, link, two_rules};
    use crate::ui::views::{WINDOW_MIN_SIZE, WINDOW_SIZE};
    use crate::update::Version;

    #[test]
    fn the_gear_opens_the_settings() {
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Wi-Fi", true)], two_rules());
        assert!(h.places("Start with Windows").is_empty(), "behind the gear");
        h.invoke(SETTINGS);
        assert_eq!(h.places("LanControl 1.2.3").len(), 1);
        assert_eq!(h.click("Start with Windows", 0), [UiAction::SetAutostart(true)]);
        assert_eq!(h.click("Check for updates", 0), [UiAction::SetUpdateCheck(false)]);
        assert_eq!(h.places("LanControl 1.2.3").len(), 1, "still open");
        assert_eq!(h.click("Open log folder", 0), [UiAction::OpenLogFolder]);
        h.frame(Vec::new());
        assert!(h.places("Open log folder").is_empty(), "closed");
    }

    #[test]
    fn a_newer_version_shows_on_the_gear_and_in_the_menu() {
        let mut h = Harness::new(WINDOW_MIN_SIZE, vec![link(1, "Wi-Fi", true)], two_rules());
        h.newer = Some(Version(9, 0, 0));
        h.invoke("Settings, update available");
        assert_eq!(h.places("LanControl 9.0.0 is out").len(), 1);
        assert_eq!(h.click("Download 9.0.0", 0), [UiAction::OpenDownload]);
        h.invoke("Settings, update available");
        for what in ["+  Add rule", "Start with Windows", "Anti-cheat mode", "Download 9.0.0", "Check for updates", "Open log folder"] {
            let rect = h.node(what);
            assert!(rect.left() >= 0.0 && rect.right() <= h.size[0] && rect.bottom() <= h.size[1], "{rect:?}: {what}");
        }
    }
}
