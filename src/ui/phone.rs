//! The strip below the connections that shows the phone data used and by
//! which programs, and lets the user set when to warn.

use crate::config::Config;
use crate::links::LinkKind;
use crate::ui::icons::{IconCache, glyph_for, paint_glyph};
use crate::ui::model::fmt_mbps;
use crate::ui::theme::Palette;
use crate::ui::views::{FocusOn, UiAction, ViewState, WindowState};
use crate::ui::widgets::{card, elided, follow_focus, name_text, primary_button, program_icon, quiet_button};
use crate::usage::{AppUse, GB, LAST_START_DAY, fmt_amount, fmt_gb};
use eframe::egui::{
    Align, Button, DragValue, Key, Layout, Modifiers, Rect, Response, RichText, Role, Sense, TextStyle, Ui, Vec2, WidgetInfo, pos2,
    vec2,
};

const BAR: Vec2 = vec2(120.0, 6.0);
/// Without room for this much of it, the bar is left out.
const BAR_MIN: f32 = 60.0;
/// What the two buttons right of it take.
const BUTTONS: f32 = 210.0;
/// So many programs are listed; the rest is one line.
const LISTED: usize = 8;
const APP_ROW: f32 = 28.0;
const APP_ICON: f32 = 18.0;
/// The column of the amounts, and the one of the speeds left of it.
const AMOUNT: f32 = 84.0;
const SPEED: f32 = 84.0;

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

pub(super) fn phone_data(
    ui: &mut Ui,
    s: &ViewState,
    icons: &mut IconCache,
    w: &mut WindowState,
    p: &Palette,
    out: &mut Vec<UiAction>,
) {
    let Some(used) = s.phone_used else {
        w.phone = None;
        return;
    };
    ui.add_space(4.0);
    card(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        match w.phone {
            None => {
                let listed = w.phone_apps;
                counter(ui, s, used, w, p);
                // As it was when `s` was made.
                if listed {
                    apps(ui, s.phone_apps, used, icons, p);
                }
            }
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
        let bar = BAR.x.min(ui.available_width() - BUTTONS);
        if let Some(limit) = limit.filter(|_| bar >= BAR_MIN) {
            let part = used as f64 / (f64::from(limit.max(1)) * GB as f64);
            let color = if part >= 1.0 { p.error } else if part >= 0.8 { p.warn } else { p.accent };
            let (bar, _) = ui.allocate_exact_size(vec2(bar, BAR.y), Sense::hover());
            ui.painter().rect_filled(bar, BAR.y / 2.0, p.border);
            let filled = Rect::from_min_size(bar.min, vec2(bar.width() * part.min(1.0) as f32, BAR.y));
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
            let button = quiet_button(ui, if w.phone_apps { "Hide apps" } else { "Show apps" }, p);
            follow_focus(&button);
            if button.on_hover_text("What used the phone data").clicked() {
                w.phone_apps = !w.phone_apps;
            }
        });
    });
}

/// The programs that used most, and how fast they go now.
fn apps(ui: &mut Ui, apps: &[AppUse], used: u64, icons: &mut IconCache, p: &Palette) {
    ui.separator();
    if apps.is_empty() {
        let text = "Nothing counted per app yet. LanControl counts this while it runs and a phone is connected.";
        ui.label(RichText::new(text).color(p.text_muted));
        ui.add_space(4.0);
        return;
    }
    ui.spacing_mut().item_spacing.y = 0.0;
    let listed = &apps[..apps.len().min(LISTED)];
    for app in listed {
        let icon = |ui: &Ui, row: Rect, at: Rect, icons: &mut IconCache| {
            let icon = if ui.is_rect_visible(row) { icons.get(ui.ctx(), &app.path) } else { None };
            program_icon(ui.painter(), at, icon, p);
        };
        let resp = app_row(ui, &app.name, app.bytes, app.bps, p, |ui, row, at| icon(ui, row, at, icons));
        resp.on_hover_text(app.path.display().to_string());
    }
    let rest = used.saturating_sub(listed.iter().map(|a| a.bytes).sum());
    if rest >= 1_000_000 {
        let bps = apps[listed.len()..].iter().map(|a| a.bps).sum();
        app_row(ui, "Everything else", rest, bps, p, |_, _, _| {}).on_hover_text(
            "Other apps, Windows itself, and what was used while LanControl was closed or before it counted per app",
        );
    }
    ui.add_space(4.0);
}

fn app_row(ui: &mut Ui, name: &str, bytes: u64, bps: u64, p: &Palette, icon: impl FnOnce(&Ui, Rect, Rect)) -> Response {
    let (row, resp) = ui.allocate_exact_size(vec2(ui.available_width(), APP_ROW), Sense::hover());
    let y = row.center().y;
    icon(ui, row, Rect::from_center_size(pos2(row.left() + APP_ICON / 2.0, y), Vec2::splat(APP_ICON)));
    let left = row.left() + APP_ICON + 8.0;
    let font = TextStyle::Body.resolve(ui.style());
    let amount = fmt_amount(bytes);
    let mut right = row.right();
    let mut put = |text: &str, color, width: f32| {
        let text = elided(ui, text, font.clone(), color, width);
        ui.painter().galley(pos2(right - text.size().x, y - text.size().y / 2.0), text, color);
        right -= width;
    };
    put(&amount, p.text, AMOUNT);
    let speed = if bps > 0 { format!("{} Mbps", fmt_mbps(bps)) } else { String::new() };
    put(&speed, p.ok, SPEED);
    let text = elided(ui, name, font.clone(), p.text, right - left - 8.0);
    ui.painter().galley(pos2(left, y - text.size().y / 2.0), text, p.text);
    let now = if bps > 0 { format!(", now {speed}") } else { String::new() };
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, format!("{name}: {amount}{now}")));
    resp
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
    fn the_programs_are_listed_on_request() {
        let mut h = window();
        let app = |n: u64| AppUse { name: format!("app{n}.exe"), path: format!("{n}").into(), bytes: (20 - n) * 10_000_000, bps: 0 };
        h.phone_apps = (1..=10).map(app).collect();
        h.phone_apps[0].bps = 3_400_000;
        assert!(h.places("app1.exe").is_empty());
        assert_eq!(h.click("Show apps", 0), []);
        for text in ["app1.exe", "190 MB", "3.4 Mbps", "app8.exe", "Everything else"] {
            assert_eq!(h.places(text).len(), 1, "{text}");
        }
        // 3290 MB less 190 + 180 + … + 120.
        assert!(h.places("app9.exe").is_empty() && h.places("2.0 GB").len() == 1);
        h.node("app1.exe: 190 MB, now 3.4 Mbps");
        h.size = WINDOW_MIN_SIZE;
        assert!(h.places("app1.exe")[0].right() < h.places("3.4 Mbps")[0].left());
        assert!(h.places("190 MB")[0].right() <= h.size[0] - 16.0);
        h.click("Hide apps", 0);
        assert!(h.places("app1.exe").is_empty());
        h.phone_apps.clear();
        h.click("Show apps", 0);
        assert!(h.texts().iter().any(|(t, _)| t.starts_with("Nothing counted per app yet")));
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
        assert!(right <= h.size[0] - 16.0 && h.places("3.2 of 100000 GB")[0].right() < h.node("Show apps").left());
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
