//! The strip below the connections that shows the phone data used, and lets
//! the user set when to warn.

use crate::config::Config;
use crate::links::LinkKind;
use crate::ui::icons::{glyph_for, paint_glyph};
use crate::ui::theme::Palette;
use crate::ui::views::{FocusOn, UiAction, ViewState, WindowState};
use crate::ui::widgets::{card, follow_focus, name_text, primary_button, quiet_button};
use crate::usage::{GB, LAST_START_DAY, fmt_gb};
use eframe::egui::{Align, Button, DragValue, Key, Layout, Modifiers, Rect, Response, RichText, Sense, Ui, Vec2, vec2};

const BAR: Vec2 = vec2(120.0, 6.0);

/// The settings while they are being changed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhoneDraft {
    /// In GB; 0 for none.
    limit: u32,
    start_day: u8,
    used_gb: f64,
    used_changed: bool,
}

impl PhoneDraft {
    pub fn new(used: u64, config: &Config) -> PhoneDraft {
        PhoneDraft {
            limit: config.phone_limit_gb.unwrap_or(0),
            start_day: config.phone_start_day(),
            used_gb: (used / (GB / 10)) as f64 / 10.0,
            used_changed: false,
        }
    }
}

pub(super) fn phone_data(ui: &mut Ui, s: &ViewState, w: &mut WindowState, p: &Palette, out: &mut Vec<UiAction>) {
    let Some(used) = s.phone_used else {
        w.phone = None;
        return;
    };
    ui.add_space(4.0);
    card(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        match w.phone {
            None => counter(ui, s, used, w, p),
            Some(draft) => settings(ui, draft, w, p, out),
        }
    });
}

fn counter(ui: &mut Ui, s: &ViewState, used: u64, w: &mut WindowState, p: &Palette) {
    let limit = s.config.phone_limit_gb;
    ui.horizontal(|ui| {
        ui.set_min_height(32.0);
        let (icon, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
        paint_glyph(ui.painter(), icon, glyph_for(LinkKind::Tether), p.text_muted);
        ui.label("Phone data this month");
        let text = match limit {
            Some(limit) => format!("{} of {limit} GB", fmt_gb(used)),
            None => format!("{} GB", fmt_gb(used)),
        };
        ui.label(name_text(text));
        if let Some(limit) = limit {
            let part = used as f64 / (f64::from(limit.max(1)) * GB as f64);
            let color = if part >= 1.0 { p.error } else if part >= 0.8 { p.warn } else { p.accent };
            let (bar, _) = ui.allocate_exact_size(BAR, Sense::hover());
            ui.painter().rect_filled(bar, BAR.y / 2.0, p.border);
            let filled = Rect::from_min_size(bar.min, vec2(BAR.x * part.min(1.0) as f32, BAR.y));
            ui.painter().rect_filled(filled, BAR.y / 2.0, color);
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let button = quiet_button(ui, if limit.is_some() { "Change limit" } else { "Set limit" }, p);
            follow_focus(&button);
            if w.focus.take_if(|f| *f == FocusOn::PhoneButton).is_some() {
                button.request_focus();
            }
            if button.on_hover_text("LanControl warns you at 80% and at 100%").clicked() {
                w.phone = Some(PhoneDraft::new(used, s.config));
                w.focus = Some(FocusOn::PhoneLimit);
            }
        });
    });
}

fn settings(ui: &mut Ui, mut draft: PhoneDraft, w: &mut WindowState, p: &Palette, out: &mut Vec<UiAction>) {
    let field = |ui: &mut Ui, name: &str, value: DragValue| -> Response {
        let label = ui.label(name);
        let resp = ui.add(value).labelled_by(label.id);
        follow_focus(&resp);
        ui.add_space(8.0);
        resp
    };
    ui.add_space(4.0);
    // Before the fields see it. While one is typed in, Escape is its own.
    let escape = ui.is_enabled()
        && !ui.ctx().text_edit_focused()
        && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
    ui.horizontal_wrapped(|ui| {
        let limit = DragValue::new(&mut draft.limit)
            .range(0..=100_000)
            .speed(0.2)
            .custom_formatter(|n, _| if n < 1.0 { "no limit".into() } else { format!("{n:.0} GB") })
            .custom_parser(number);
        let limit = field(ui, "Warn me at", limit);
        if w.focus.take_if(|f| *f == FocusOn::PhoneLimit).is_some() {
            limit.request_focus();
        }
        field(ui, "Month starts on day", DragValue::new(&mut draft.start_day).range(1..=LAST_START_DAY).speed(0.1));
        let used = DragValue::new(&mut draft.used_gb)
            .range(0.0..=100_000.0)
            .speed(0.1)
            .fixed_decimals(1)
            .suffix(" GB")
            .custom_parser(number);
        draft.used_changed |= field(ui, "Used so far", used).changed();
    });
    ui.add_space(2.0);
    ui.label(RichText::new("LanControl only warns you; it does not stop the data.").small().color(p.text_muted));
    let (save, cancel) = ui.horizontal(|ui| (primary_button(ui, "Save", p), ui.add(Button::new("Cancel")))).inner;
    ui.add_space(4.0);
    w.phone = Some(draft);
    if save.clicked() {
        out.push(UiAction::SetPhoneData {
            limit_gb: Some(draft.limit).filter(|gb| *gb > 0),
            start_day: draft.start_day,
            used: draft.used_changed.then_some((draft.used_gb * 10.0).round() as u64 * (GB / 10)),
        });
    }
    if save.clicked() || cancel.clicked() || escape {
        w.phone = None;
        w.focus = Some(FocusOn::PhoneButton);
    }
}

/// What was typed, with or without "GB", and with a decimal comma or point.
fn number(text: &str) -> Option<f64> {
    let text = text.trim().to_lowercase();
    if text.is_empty() || text == "no limit" {
        return Some(0.0);
    }
    text.trim_end_matches("gb").trim().replace(',', ".").parse().ok().filter(|n: &f64| n.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::harness::{Harness, link, two_rules};
    use crate::ui::views::{WINDOW_MIN_SIZE, WINDOW_SIZE};

    fn window() -> Harness {
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Ethernet", true), link(2, "iPhone", true)], two_rules());
        h.phone_used = Some(3_290_000_000);
        h
    }

    #[test]
    fn the_counter_shows_only_with_a_phone() {
        let mut h = window();
        assert_eq!(h.places("3.2 GB").len(), 1);
        h.config.phone_limit_gb = Some(20);
        assert!(h.places("3.2 of 20 GB").len() == 1 && h.places("Change limit").len() == 1);
        h.phone_used = None;
        assert!(h.places("Phone data this month").is_empty());
    }

    #[test]
    fn saving_without_a_change_keeps_the_count() {
        let mut h = window();
        h.config.phone_limit_gb = Some(20);
        assert_eq!(h.click("Change limit", 0), []);
        h.frame(Vec::new());
        let save = UiAction::SetPhoneData { limit_gb: Some(20), start_day: 1, used: None };
        assert_eq!(h.click("Save", 0), [save]);
        h.frame(Vec::new());
        assert!(h.places("Save").is_empty());
        assert_eq!(h.focused().as_deref(), Some("Change limit"));
    }

    #[test]
    fn cancel_and_escape_change_nothing() {
        let mut h = window();
        h.click("Set limit", 0);
        assert_eq!(h.click("Cancel", 0), []);
        assert_eq!(h.places("Set limit").len(), 1);
        h.click("Set limit", 0);
        for _ in 0..2 {
            assert_eq!(h.press(Key::Escape), []);
            h.frame(Vec::new());
        }
        assert_eq!(h.places("Set limit").len(), 1);
    }

    #[test]
    fn a_limit_can_be_typed() {
        let mut h = window();
        h.click("Set limit", 0);
        h.frame(Vec::new());
        h.frame(Vec::new());
        h.shortcut(Modifiers { ctrl: true, command: true, ..Modifiers::NONE }, Key::A);
        h.frame(vec![eframe::egui::Event::Text("25 gb".into())]);
        h.press(Key::Enter);
        let save = UiAction::SetPhoneData { limit_gb: Some(25), start_day: 1, used: None };
        assert_eq!(h.click("Save", 0), [save]);
    }

    #[test]
    fn it_fits_the_smallest_window() {
        let mut h = window();
        h.size = WINDOW_MIN_SIZE;
        h.config.phone_limit_gb = Some(100_000);
        let right = h.node("Change limit").right();
        assert!(right <= h.size[0] - 16.0 && h.places("3.2 of 100000 GB")[0].right() < h.node("Change limit").left());
        h.click("Change limit", 0);
        for (name, rect) in h.nodes() {
            assert!(rect.right() <= h.size[0], "{name}: {rect:?}");
        }
    }

    #[test]
    fn numbers_are_read_as_people_write_them() {
        assert_eq!(["20", " 20 GB", "2,5gb", "", "no limit"].map(number), [20.0, 20.0, 2.5, 0.0, 0.0].map(Some));
        assert_eq!(["x", "1.2.3", "inf"].map(number), [None; 3]);
    }
}
