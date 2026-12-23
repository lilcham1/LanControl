//! The list of apps: those with a rule and the connections they use, then the
//! others that run now.

use crate::apps::App;
use crate::config::{Config, Rule, Target};
use crate::ui::icons::{Glyph, IconCache, glyph_for, paint_glyph};
use crate::ui::model::{self, Chip, LinkState, RemoveQuestion, Status};
use crate::ui::theme::{self, Palette};
use crate::ui::views::{FocusOn, UiAction, ViewState, WindowState};
use crate::ui::widgets::{IconButton, card, dashed_outline, elided, follow_focus, icon_button, in_rect, key_pressed, name_text, program_icon};
use eframe::egui::{
    self, Align, Button, Color32, CursorIcon, Galley, Key, Label, Layout, Mesh, Modifiers, Painter, PointerButton, Popup,
    Rect, Response, RichText, Role, Sense, Shape, Stroke, StrokeKind, Ui, Vec2, WidgetInfo, pos2, vec2,
};
use std::sync::Arc;

/// A row is this high, or higher if its connections need several lines.
const ROW_HEIGHT: f32 = 42.0;
const ROW_PADDING: f32 = 8.0;
/// The program's icon and name take this share of a row.
const PROGRAM_SHARE: f32 = 0.36;
const PROGRAM_ICON: f32 = 24.0;
const GAP: f32 = 12.0;
const ARROW: f32 = 16.0;
const ICON_BUTTON: f32 = 32.0;
/// At the right end of a row: pause, edit and remove.
const BUTTONS: f32 = 3.0;
const CHIP_HEIGHT: f32 = 26.0;
const CHIP_GAP: f32 = 6.0;
/// Longer names are cut.
const CHIP_MAX_WIDTH: f32 = 190.0;
const CHIP_PADDING: f32 = 10.0;
const CHIP_ICON: f32 = 16.0;
/// The small arrow of a chip that opens a menu.
const CARET: f32 = 8.0;

pub(super) fn rules(
    ui: &mut Ui,
    s: &ViewState,
    icons: &mut IconCache,
    w: &mut WindowState,
    p: &Palette,
    out: &mut Vec<UiAction>,
) {
    let rules = &s.config.rules;
    let asking = w.confirm_delete.index(rules);
    let running = w.running.iter().flatten().enumerate();
    let others: Vec<(usize, &App)> = running.filter(|(_, a)| !has_rule(a, s.config)).collect();
    if rules.is_empty() && others.is_empty() {
        return empty(ui, w.running.is_none(), p);
    }
    let divider = |ui: &Ui| {
        let y = ui.cursor().top();
        ui.painter().hline(ui.max_rect().x_range(), y, Stroke::new(1.0, p.border));
    };
    card(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 0.0;
        for (i, rule) in rules.iter().enumerate() {
            if i > 0 {
                divider(ui);
            }
            let asked = if asking == Some(i) { Some(&mut w.confirm_delete) } else { None };
            let here = |f: &mut FocusOn| *f == FocusOn::Edit(i) || *f == FocusOn::Bin(i);
            let focus = if asked.is_none() { w.focus.take_if(here) } else { None };
            match ui.push_id(i, |ui| rule_row(ui, rule, s, icons, asked, focus, p)).inner {
                Some(Clicked::Edit) => out.push(UiAction::EditRule(i)),
                Some(Clicked::Pause) => out.push(UiAction::PauseRule(i, !rule.paused)),
                Some(Clicked::Switch(link)) => out.push(UiAction::SwitchRule(i, link)),
                Some(Clicked::Bin { by_key }) => w.confirm_delete.open(i, rule, by_key),
                Some(Clicked::Yes) => {
                    if w.confirm_delete.by_key() {
                        // The next rule moves up to this place.
                        w.focus = Some(FocusOn::Bin(i));
                    }
                    w.confirm_delete.close();
                    out.push(UiAction::DeleteRule(i));
                }
                None => {}
            }
        }
        for (n, (i, app)) in others.iter().enumerate() {
            if n > 0 || !rules.is_empty() {
                divider(ui);
            }
            // By its program: the list changes while a menu is open.
            match ui.push_id(&app.program, |ui| app_row(ui, app, s, icons, p)).inner {
                Some(Picked::Link(link)) => out.push(UiAction::UseLink(*i, link)),
                Some(Picked::Several) => out.push(UiAction::AddRuleFor(*i)),
                None => {}
            }
        }
    });
    ui.label(RichText::new("All other programs use Windows' default connection.").small().color(p.text_muted));
}

/// Whether a rule, perhaps a paused one, is for `app`: then that is its row.
fn has_rule(app: &App, config: &Config) -> bool {
    config.closest_rule(&app.program).is_some()
}

fn empty(ui: &mut Ui, looking: bool, p: &Palette) {
    card(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.vertical_centered(|ui| {
            ui.add_space(12.0);
            let (badge, _) = ui.allocate_exact_size(Vec2::splat(38.0), Sense::hover());
            ui.painter().circle_filled(badge.center(), badge.width() / 2.0, theme::tint(p.accent, p.card));
            paint_glyph(ui.painter(), Rect::from_center_size(badge.center(), Vec2::splat(20.0)), Glyph::Program, p.accent);
            ui.label(RichText::new(if looking { LOOKING } else { NOTHING_RUNS }).size(15.0));
            ui.add_space(10.0);
        });
    });
}

const LOOKING: &str = "Looking for running apps…";
const NOTHING_RUNS: &str = "Open a game or an app and it shows up here.";

/// An app without a rule: its icon and name, and a button to pick what it
/// uses.
fn app_row(ui: &mut Ui, app: &App, s: &ViewState, icons: &mut IconCache, p: &Palette) -> Option<Picked> {
    let width = ui.available_width();
    let program_width = (width * PROGRAM_SHARE).round();
    let (row, _) = ui.allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::hover());
    let at = |left: f32, size: Vec2| Rect::from_min_size(pos2(row.left() + left, row.center().y - size.y / 2.0), size);
    let icon = if ui.is_rect_visible(row) { icons.get(ui.ctx(), &app.program) } else { None };
    program_icon(ui.painter(), at(0.0, Vec2::splat(PROGRAM_ICON)), icon, p);
    let left = PROGRAM_ICON + GAP;
    in_rect(ui, at(left, vec2(program_width - left, ROW_HEIGHT)), Layout::left_to_right(Align::Center), |ui| {
        let text = Label::new(name_text(&app.name)).truncate().show_tooltip_when_elided(false);
        ui.add(text).on_hover_text(app.program.display().to_string());
    });
    paint_glyph(ui.painter(), at(program_width + GAP, Vec2::splat(ARROW)), Glyph::ArrowRight, p.text_muted);
    let item = Item::default(ui, p);
    let rect = at(program_width + ARROW + 2.0 * GAP, vec2(item.width, CHIP_HEIGHT));
    item.paint(ui.painter(), rect, p);
    let button = ui.interact(rect, ui.scope_id().with("chip"), Sense::click());
    let blocked = app.strict_anticheat && !s.config.anticheat_mode;
    let picked = menu_of(ui, &button, &item, |ui| pick_menu(ui, None, blocked, s, p));
    button.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("{}: {DEFAULT}", app.name)));
    button.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(format!("Click to pick a connection for {}", app.name));
    picked
}

const DEFAULT: &str = "Default connection";

enum Clicked {
    Pause,
    Edit,
    /// To the link with this index.
    Switch(usize),
    /// `by_key`: not with the pointer, so the focus has to move along.
    Bin { by_key: bool },
    Yes,
}

/// One rule: program, arrow, connections and, on the right, its buttons or,
/// if it has one, the "Remove?" `question`. That one is laid over the row's
/// right end, so it never changes the height or moves anything.
fn rule_row(
    ui: &mut Ui,
    rule: &Rule,
    s: &ViewState,
    icons: &mut IconCache,
    question: Option<&mut RemoveQuestion>,
    focus: Option<FocusOn>,
    p: &Palette,
) -> Option<Clicked> {
    let name = rule.label();
    let width = ui.available_width();
    let program_width = (width * PROGRAM_SHARE).round();
    let chips_left = program_width + ARROW + 2.0 * GAP;
    let room = width - chips_left - GAP - BUTTONS * ICON_BUTTON;

    let (chips, combined) = model::rule_chips(&rule.target, s.links);
    // The chip of a rule for one connection is a button to pick another.
    let mut items: Vec<Item> = chips.iter().map(|c| Item::chip(ui, c, rule.paused, !combined, s, room, p)).collect();
    if combined {
        items.push(Item::tag(ui, "Combined", p));
    }
    let places = flow(&items.iter().map(|i| i.width).collect::<Vec<_>>(), room);
    let lines = places.last().map_or(1, |(line, _)| line + 1) as f32;
    let chips_height = lines * (CHIP_HEIGHT + CHIP_GAP) - CHIP_GAP;
    let height = ROW_HEIGHT.max(chips_height + 2.0 * ROW_PADDING);

    let (row, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let at = |left: f32, size: Vec2| Rect::from_min_size(pos2(row.left() + left, row.center().y - size.y / 2.0), size);

    // Icons are read from disk on demand: only for rows that can be seen.
    let icon = if ui.is_rect_visible(row) { icons.get(ui.ctx(), &rule.program) } else { None };
    let mut painter = ui.painter().clone();
    if rule.paused {
        painter.multiply_opacity(0.45);
    }
    program_icon(&painter, at(0.0, Vec2::splat(PROGRAM_ICON)), icon, p);
    let name_left = PROGRAM_ICON + GAP;
    let mut name_place = at(name_left, vec2(program_width - name_left, ROW_HEIGHT));
    if rule.paused {
        // Below the name and inside the row, where it moves nothing else.
        let line = |y: f32, height: f32| {
            Rect::from_center_size(name_place.center() + vec2(0.0, y), vec2(name_place.width(), height))
        };
        let below = line(10.0, 18.0);
        name_place = line(-8.0, 24.0);
        in_rect(ui, below, Layout::left_to_right(Align::Center), |ui| {
            let text = RichText::new("Paused").small().color(p.text_muted);
            ui.add(Label::new(text).selectable(false)).on_hover_text(paused_text(&name));
        });
    }
    in_rect(ui, name_place, Layout::left_to_right(Align::Center), |ui| {
        let text = name_text(&name).color(if rule.paused { p.text_muted } else { p.text });
        let place = match &rule.folder {
            Some(folder) => format!("{name}: every program in {}", folder.display()),
            None => rule.program.display().to_string(),
        };
        ui.add(Label::new(text).truncate().show_tooltip_when_elided(false)).on_hover_text(place);
    });
    paint_glyph(ui.painter(), at(program_width + GAP, Vec2::splat(ARROW)), Glyph::ArrowRight, p.text_muted);

    let usable = chips.iter().any(|c| c.state == LinkState::Usable);
    let question_left = row.right() - QUESTION_WIDTH;
    let (mut switched, mut chip_focus) = (None, false);
    for (n, (item, (line, left))) in items.iter().zip(places).enumerate() {
        let top = row.center().y - chips_height / 2.0 + line as f32 * (CHIP_HEIGHT + CHIP_GAP);
        let rect = Rect::from_min_size(pos2(row.left() + chips_left + left, top.round()), vec2(item.width, CHIP_HEIGHT));
        // What the question covers must not react to the pointer. A chip
        // fades out behind it; half of a small word would look broken.
        let covered = question.is_some() && rect.right() >= question_left;
        if !covered || item.look != Look::Tag {
            item.paint(ui.painter(), rect, p);
        }
        if !covered {
            let sense = if item.menu { Sense::click() } else { Sense::hover() };
            let resp = ui.interact(rect, ui.scope_id().with(("chip", n)), sense);
            if item.menu {
                chip_focus |= resp.has_focus();
                if let Some(Picked::Link(i)) = menu_of(ui, &resp, item, |ui| pick_menu(ui, Some(&rule.target), false, s, p)) {
                    switched = Some(i);
                }
            }
            match chips.get(n) {
                Some(chip) => describe_chip(resp, chip, item, &name, usable, rule.paused, s),
                None => describe_tag(resp, &item.galley, &name, rule.paused, s),
            }
        }
    }

    if let Some(link) = switched {
        return Some(Clicked::Switch(link));
    }
    if let Some(question) = question {
        return remove_question(ui, row, &name, question, p);
    }
    let button = |n: f32| at(width - n * ICON_BUTTON, Vec2::splat(ICON_BUTTON));
    let (glyph, tip, verb) =
        if rule.paused { (Glyph::Play, "Resume rule", "Resume") } else { (Glyph::Pause, "Pause rule", "Pause") };
    let label = format!("{verb} the rule for {name}");
    let pause = IconButton { glyph, tip, label: &label, hover: p.text };
    let pause = icon_button(ui, ui.scope_id().with(PAUSE), button(3.0), &pause, p);
    let label = format!("Edit the rule for {name}");
    let edit = IconButton { glyph: Glyph::Edit, tip: "Edit rule", label: &label, hover: p.text };
    let edit = icon_button(ui, ui.scope_id().with(EDIT), button(2.0), &edit, p);
    let label = format!("Remove the rule for {name}");
    let bin = IconButton { glyph: Glyph::Trash, tip: "Remove rule (Delete)", label: &label, hover: p.error };
    let bin = icon_button(ui, ui.scope_id().with(BIN), button(1.0), &bin, p);
    match focus {
        Some(FocusOn::Edit(_)) => edit.request_focus(),
        Some(FocusOn::Bin(_)) => bin.request_focus(),
        _ => {}
    }
    if bin.clicked() {
        // A screen reader presses it without a key and without the pointer.
        return Some(Clicked::Bin { by_key: bin.has_focus() || !bin.clicked_by(PointerButton::Primary) });
    }
    // The row has the focus if one of its buttons does.
    if ui.is_enabled() && (chip_focus || pause.has_focus() || edit.has_focus() || bin.has_focus()) && key_pressed(ui, Modifiers::NONE, Key::Delete) {
        return Some(Clicked::Bin { by_key: true });
    }
    if pause.clicked() {
        return Some(Clicked::Pause);
    }
    edit.clicked().then_some(Clicked::Edit)
}

/// The ids of a row's buttons, in the row's own scope.
const PAUSE: &str = "pause";
const EDIT: &str = "edit";
const BIN: &str = "bin";

// ---- the question ----

const ANSWER: Vec2 = vec2(48.0, 28.0);
/// "Remove?" and its two answers.
const QUESTION_WIDTH: f32 = 180.0;
/// Over this width, what is behind the question fades out.
const FADE: f32 = 28.0;

fn remove_question(
    ui: &mut Ui,
    row: Rect,
    name: &str,
    question: &mut RemoveQuestion,
    p: &Palette,
) -> Option<Clicked> {
    let area = Rect::from_min_max(pos2(row.right() - QUESTION_WIDTH, row.top() + 1.0), row.max);
    ui.painter().rect_filled(area, 0.0, p.card);
    let mut fade = Mesh::default();
    for (x, color) in [(area.left() - FADE, p.card.gamma_multiply(0.0)), (area.left(), p.card)] {
        fade.colored_vertex(pos2(x, area.top()), color);
        fade.colored_vertex(pos2(x, area.bottom()), color);
    }
    fade.add_triangle(0, 1, 2);
    fade.add_triangle(1, 2, 3);
    ui.painter().add(fade);

    let answer = |n: f32| {
        let left = row.right() - n * ANSWER.x - (n - 1.0) * CHIP_GAP;
        Rect::from_min_size(pos2(left, row.center().y - ANSWER.y / 2.0), ANSWER)
    };
    let text = Rect::from_min_max(area.min, pos2(answer(2.0).left() - GAP, area.bottom()));
    in_rect(ui, text, Layout::right_to_left(Align::Center), |ui| {
        ui.label("Remove?").widget_info(|| WidgetInfo::labeled(Role::Label, true, format!("Remove the rule for {name}?")));
    });
    let yes = ui.put(answer(2.0), Button::new(name_text("Yes").color(p.error)));
    let no = ui.put(answer(1.0), Button::new("No"));
    if question.take_focus() {
        no.request_focus();
    }
    let escape = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
    if yes.clicked() {
        return Some(Clicked::Yes);
    }
    if no.clicked() || escape {
        if question.by_key() {
            // Back to where the keyboard was; the bin is drawn next time.
            ui.memory_mut(|m| m.request_focus(ui.scope_id().with(BIN)));
        }
        question.close();
    }
    None
}

// ---- switching ----

/// What was picked in the menu of a connection.
enum Picked {
    /// The link with this index.
    Link(usize),
    /// To pick more than one in the panel.
    Several,
}

/// Shows that `button`, drawn as `item`, is one, and its menu once it is open.
fn menu_of(ui: &Ui, button: &Response, item: &Item, menu: impl FnOnce(&mut Ui) -> Option<Picked>) -> Option<Picked> {
    follow_focus(button);
    if button.hovered() || button.has_focus() {
        let line = Stroke::new(if button.has_focus() { 2.0 } else { 1.0 }, item.color);
        ui.painter().rect_stroke(button.rect, theme::BUTTON_RADIUS, line, StrokeKind::Inside);
    }
    Popup::menu(button).show(menu).and_then(|shown| shown.inner)
}

/// The connections that can be used now, with a mark at the one of the rule's
/// `target`, which does nothing. Without a rule there is also "More than one".
/// `blocked`: it cannot have a rule now, and the menu only says why.
fn pick_menu(ui: &mut Ui, target: Option<&Target>, blocked: bool, s: &ViewState, p: &Palette) -> Option<Picked> {
    ui.set_width(MENU_WIDTH);
    let note = |ui: &mut Ui, text: &str| {
        ui.add(Label::new(RichText::new(text).small().color(p.text_muted)).wrap());
    };
    if blocked {
        note(ui, BLOCKED);
        return None;
    }
    let mut picked = None;
    let mut choice = |ui: &mut Ui, own: bool, text: String, what: Picked| {
        if ui.add(Button::selectable(own, text).min_size(vec2(MENU_WIDTH, 28.0))).clicked() {
            picked = (!own).then_some(what);
            ui.close();
        }
    };
    let usable = || s.links.iter().enumerate().filter(|(_, l)| l.usable());
    for (i, link) in usable() {
        let own = target.is_some_and(|t| *t == Target::Link(link.id.clone()));
        choice(ui, own, format!("Use {}", link.name), Picked::Link(i));
    }
    if target.is_none() && usable().count() > 1 {
        choice(ui, false, "Use more than one…".into(), Picked::Several);
    }
    note(ui, match () {
        _ if usable().count() < 2 => "No other connection can be used now.",
        _ if s.config.anticheat_mode => SWITCHES_ANTICHEAT,
        _ => SWITCHES,
    });
    picked
}

const MENU_WIDTH: f32 = 220.0;
const SWITCHES: &str = "Switches at once. A match in progress moves too and may freeze or reconnect for a moment.";
const SWITCHES_ANTICHEAT: &str =
    "In Anti-cheat mode this moves downloads and web traffic. Games use the connection after Everything uses.";
const BLOCKED: &str = "This game's anti-cheat may not accept LanControl's network driver. \
                       Turn on Anti-cheat mode in the settings (the gear at the top) first.";

// ---- chips ----

/// A connection's chip, or the "Combined" tag after the last one.
struct Item {
    galley: Arc<Galley>,
    glyph: Option<Glyph>,
    color: Color32,
    look: Look,
    width: f32,
    /// It opens a menu.
    menu: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Look {
    Chip,
    /// A connection that cannot be used now.
    Dashed,
    Tag,
}

impl Item {
    /// `chip` in its connection's colour, or grey in a paused rule, at most
    /// `room` wide.
    fn chip(ui: &Ui, chip: &Chip, paused: bool, menu: bool, s: &ViewState, room: f32, p: &Palette) -> Item {
        let (color, look) = match chip.state {
            LinkState::Usable if paused => (p.text_muted, Look::Chip),
            LinkState::Usable => (s.hues.color(&chip.id, ui.visuals().dark_mode), Look::Chip),
            LinkState::Down | LinkState::Missing => (p.text_muted, Look::Dashed),
        };
        let glyph = s.links.iter().find(|l| l.id == chip.id).map(|l| glyph_for(l.kind));
        let around = 2.0 * CHIP_PADDING + if glyph.is_some() { CHIP_ICON + CHIP_GAP } else { 0.0 }
            + if menu { CARET + CHIP_GAP } else { 0.0 };
        let font = egui::FontId::proportional(13.0);
        let galley = elided(ui, &chip.label, font, color, room.min(CHIP_MAX_WIDTH) - around);
        Item { width: (galley.size().x + around).ceil(), galley, glyph, color, look, menu }
    }

    /// For an app without a rule.
    fn default(ui: &Ui, p: &Palette) -> Item {
        let galley = ui.painter().layout_no_wrap(DEFAULT.into(), egui::FontId::proportional(13.0), p.text_muted);
        let width = (galley.size().x + 2.0 * CHIP_PADDING + CARET + CHIP_GAP).ceil();
        Item { width, galley, glyph: None, color: p.text_muted, look: Look::Chip, menu: true }
    }

    fn tag(ui: &Ui, text: &str, p: &Palette) -> Item {
        let font = egui::TextStyle::Small.resolve(ui.style());
        let galley = ui.painter().layout_no_wrap(text.into(), font, p.text_muted);
        Item { width: galley.size().x.ceil() + 2.0, galley, glyph: None, color: p.text_muted, look: Look::Tag, menu: false }
    }

    fn paint(&self, painter: &Painter, rect: Rect, p: &Palette) {
        let line = Stroke::new(1.0, p.card.lerp_to_gamma(self.color, 0.45));
        match self.look {
            Look::Chip => {
                let fill = theme::tint(self.color, p.card);
                painter.rect(rect, theme::BUTTON_RADIUS, fill, line, StrokeKind::Inside);
            }
            Look::Dashed => painter.extend(dashed_outline(rect.shrink(0.5), theme::BUTTON_RADIUS, line)),
            Look::Tag => {}
        }
        let mut left = rect.left() + if self.look == Look::Tag { 2.0 } else { CHIP_PADDING };
        if let Some(glyph) = self.glyph {
            let icon = Rect::from_min_size(pos2(left, rect.center().y - CHIP_ICON / 2.0), Vec2::splat(CHIP_ICON));
            paint_glyph(painter, icon, glyph, self.color);
            left += CHIP_ICON + CHIP_GAP;
        }
        if self.menu {
            let c = pos2(rect.right() - CHIP_PADDING - CARET / 2.0, rect.center().y);
            let points = [vec2(-3.5, -1.5), vec2(0.0, 2.0), vec2(3.5, -1.5)].map(|d| c + d);
            painter.add(Shape::line(points.to_vec(), Stroke::new(1.5, self.color)));
        }
        let text = pos2(left, rect.center().y - self.galley.size().y / 2.0);
        painter.galley(text, self.galley.clone(), self.color);
    }
}

/// Where each of `widths` goes when they fill lines `room` wide: its line,
/// and its place in it. One that is too wide has a line to itself.
fn flow(widths: &[f32], room: f32) -> Vec<(usize, f32)> {
    let (mut line, mut left) = (0, 0.0);
    let mut out = Vec::with_capacity(widths.len());
    for width in widths {
        if left > 0.0 && left + width > room {
            (line, left) = (line + 1, 0.0);
        }
        out.push((line, left));
        left += width + CHIP_GAP;
    }
    out
}

/// Says what a chip does not show: a name that was cut, and, if it cannot be
/// used, why, and what `program` does instead. `others` is whether another
/// connection of the rule can be used.
fn describe_chip(resp: Response, chip: &Chip, item: &Item, program: &str, others: bool, paused: bool, s: &ViewState) {
    let up = s.links.iter().any(|l| l.id == chip.id && l.up);
    let (state, why) = match chip.state {
        LinkState::Usable => ("", String::new()),
        LinkState::Down if up => (", no internet", format!("{} has no internet access.", chip.label)),
        LinkState::Down => (", not connected", format!("{} is not connected.", chip.label)),
        LinkState::Missing => ("", "This connection is no longer on this PC.".into()),
    };
    let role = if item.menu { Role::Button } else { Role::Label };
    resp.widget_info(|| WidgetInfo::labeled(role, true, format!("{}{state}", chip.label)));
    let resp = if item.menu { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
    if chip.state != LinkState::Usable {
        resp.on_hover_text(match (s.status, others) {
            (Status::SteppedAside, _) => format!("{why} {}", not_routing(program)),
            _ if paused => format!("{why} {}", paused_text(program)),
            (_, true) => format!("{why} Until it is back, {program} uses the other connections of this rule."),
            (_, false) => format!("{why} Until it is back, {program} uses Windows' default connection."),
        });
    } else if item.menu {
        resp.on_hover_text(format!("{}: click to switch {program} to another connection", chip.label));
    } else if item.galley.elided {
        resp.on_hover_text(&chip.label);
    }
}

fn describe_tag(resp: Response, galley: &Galley, program: &str, paused: bool, s: &ViewState) {
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, galley.text()));
    resp.on_hover_text(match s.status {
        Status::SteppedAside => not_routing(program),
        _ if paused => paused_text(program),
        _ => "New connections are spread over these.".into(),
    });
}

fn paused_text(program: &str) -> String {
    format!("This rule is paused, so {program} uses Windows' default connection.")
}

/// What happens to a rule's program after a failure, whatever the rule says.
fn not_routing(program: &str) -> String {
    format!("LanControl is not routing now, so {program} uses Windows' default connection.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Target;
    use crate::links::{Link, LinkId};
    use crate::ui::harness::{Harness, link, rule, two_rules};
    use crate::ui::views::{WINDOW_MIN_SIZE, WINDOW_SIZE};
    use eframe::egui::{Event, Key, Rect, Shape};
    use std::path::Path;
    use std::time::{Duration, Instant};

    const GEAR: &str = "Settings";
    const REMOVE_ONE: &str = "Remove the rule for one.exe";
    const REMOVE_TWO: &str = "Remove the rule for two.exe";
    const EDIT_TWO: &str = "Edit the rule for two.exe";

    fn two() -> Harness {
        Harness::new(WINDOW_SIZE, vec![link(1, "Wi-Fi", true)], two_rules())
    }

    fn combined(ids: impl IntoIterator<Item = u32>) -> Target {
        let links = ids.into_iter().map(|n| LinkId(format!("{{{n}}}"))).collect();
        Target::Combined { links, sticky_by_destination: true }
    }

    impl Harness {
        fn press_button(&mut self, label: &str) -> Vec<UiAction> {
            let at = self.node(label).center();
            self.click_at(at)
        }

        /// The places of the chips whose label starts with `label`.
        fn chips(&mut self, label: &str) -> Vec<Rect> {
            let top = self.places("APPS")[0].bottom();
            self.nodes().into_iter().filter(|(l, r)| l.starts_with(label) && r.top() > top).map(|(_, r)| r).collect()
        }

        fn asks(&mut self) -> bool {
            !self.places("Remove?").is_empty()
        }
    }

    /// The section above has a control without a frame.
    #[test]
    fn the_answers_look_like_buttons() {
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Wi-Fi", true), link(2, "Old", false)], two_rules());
        assert_eq!(h.places("Other adapters (1)").len(), 1);
        let at = h.node("Remove the rule for one.exe").center();
        h.click_at(at);
        h.frame(vec![Event::PointerMoved(pos2(1.0, 1.0))]);
        let no = h.node("No");
        let (_, shapes) = h.frame(Vec::new());
        let framed = shapes.iter().any(|s| match &s.shape {
            Shape::Rect(r) => r.rect.contains_rect(no.shrink(1.0)) && no.expand(1.0).contains_rect(r.rect) && r.fill.a() > 0,
            _ => false,
        });
        assert!(framed);
    }

    #[test]
    fn the_delete_key_asks_about_the_row_with_the_focus() {
        let modified = Modifiers { shift: true, ..Modifiers::NONE };
        for button in ["Pause the rule for two.exe", "Edit the rule for two.exe", "Remove the rule for two.exe"] {
            let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Wi-Fi", true)], two_rules());
            h.press(Key::Delete);
            assert!(h.places("Remove?").is_empty(), "no row has the focus");
            while h.focused().as_deref() != Some(button) {
                h.press(Key::Tab);
            }
            h.shortcut(modified, Key::Delete);
            assert!(h.places("Remove?").is_empty());
            assert_eq!(h.press(Key::Delete), []);
            h.node("Remove the rule for two.exe?");
            assert_eq!(h.focused().as_deref(), Some("No"));
            assert_eq!(h.press(Key::Delete), [], "it does not answer");
            assert_eq!(h.config.rules.len(), 2);
        }
    }

    #[test]
    fn delete_asks_first() {
        let mut h = two();
        assert_eq!(h.press_button(REMOVE_TWO), []);
        assert!(h.asks());
        assert_eq!(h.click("No", 0), []);
        assert!(!h.asks());
        h.press_button(REMOVE_TWO);
        assert_eq!(h.click("Yes", 0), [UiAction::DeleteRule(1)]);
        assert!(!h.asks());
    }

    #[test]
    fn edit_names_the_rule_of_its_row() {
        let mut h = two();
        assert_eq!(h.press_button(EDIT_TWO), [UiAction::EditRule(1)]);
    }

    #[test]
    fn a_click_on_the_connection_switches_to_another() {
        let links = vec![link(1, "Ethernet", true), link(2, "iPhone", true), link(3, "Wi-Fi", false)];
        let one = Target::Link(LinkId("{1}".into()));
        let mut h = Harness::new(WINDOW_SIZE, links, vec![rule("a.exe", one), rule("b.exe", combined([1, 2]))]);
        let chip = h.chips("Ethernet")[0].center();
        assert_eq!(h.click_at(chip), []);
        h.node("Use Ethernet");
        assert!(h.places("Use Wi-Fi").is_empty(), "it is not connected");
        let to = UiAction::SwitchRule(0, 1);
        assert_eq!(h.click("Use iPhone", 0), [to]);
        assert!(h.places("Use iPhone").is_empty(), "the menu closes");
        h.react(vec![to]);
        // Its own one again changes nothing.
        let chip = h.chips("iPhone")[0].center();
        h.click_at(chip);
        assert_eq!(h.click("Use iPhone", 0), []);
        // Combined rules are changed in the panel.
        let chip = h.chips("iPhone")[1].center();
        h.click_at(chip);
        assert!(h.places("Use iPhone").is_empty());
    }

    #[test]
    fn a_rule_is_paused_and_resumed() {
        let mut h = two();
        h.config.rules[0].target = combined([1, 2]);
        let before = h.node(EDIT_TWO);
        for (button, paused) in [("Pause the rule for one.exe", true), ("Resume the rule for one.exe", false)] {
            assert_eq!(h.press_button(button), [UiAction::PauseRule(0, paused)]);
            h.react(vec![UiAction::PauseRule(0, paused)]);
            assert_eq!(h.places("Paused").len(), usize::from(paused));
            h.node("Pause the rule for two.exe");
            assert_eq!(h.node(EDIT_TWO), before, "nothing moves");
        }
    }

    #[test]
    fn a_paused_rule_says_what_its_program_does() {
        let links = vec![link(1, "Ethernet", true), link(2, "Wi-Fi", false)];
        let paused = Rule { paused: true, ..rule("a.exe", combined([1, 2])) };
        let mut h = Harness::new([760.0, 900.0], links, vec![paused]);
        for label in ["Wi-Fi, not connected", "Combined", "Paused"] {
            let at = h.node(label);
            let tip = h.tooltip(at).concat();
            assert!(tip.contains("is paused, so a.exe uses Windows' default connection."), "{label}: {tip}");
            assert!(!tip.contains("Until") && !tip.contains("spread"), "{label}: {tip}");
        }
    }

    #[test]
    fn a_rule_for_a_folder_shows_the_name_and_the_folder() {
        let dota = Rule { name: Some("Dota 2".into()), folder: Some(r"D:\dota".into()), ..rule(r"D:\dota\x.exe", combined([1])) };
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Wi-Fi", true)], vec![dota]);
        h.node("Edit the rule for Dota 2");
        let name = h.places("Dota 2")[0];
        assert_eq!(h.tooltip(name), [r"Dota 2: every program in D:\dota"]);
    }

    #[test]
    fn escape_takes_the_question_back() {
        let mut h = two();
        h.press_button(REMOVE_ONE);
        assert!(h.asks());
        assert_eq!(h.press(Key::Escape), []);
        assert!(!h.asks());
    }

    #[test]
    fn the_question_moves_nothing() {
        let links = vec![link(1, "Ethernet", true), link(2, "Wi-Fi", true), link(3, "iPhone", true)];
        let rules = vec![rule("one.exe", combined([1, 2, 3])), rule("two.exe", combined([1]))];
        for size in [WINDOW_SIZE, [WINDOW_MIN_SIZE[0], 900.0]] {
            let mut h = Harness::new(size, links.clone(), rules.clone());
            let before = h.texts();
            h.press_button(REMOVE_ONE);
            let after = h.texts();
            let added: Vec<_> = after.iter().filter(|t| !before.contains(t)).map(|(t, _)| t.as_str()).collect();
            assert_eq!(added, ["Remove?", "Yes", "No"], "{size:?}");
            // The question may cover the tag.
            assert!(before.iter().all(|t| after.contains(t) || t.0 == "Combined"), "{size:?}");
        }
    }

    /// A double click on the bin must not remove the rule.
    #[test]
    fn no_takes_the_place_of_the_bin() {
        let mut h = two();
        let bin = h.node(REMOVE_TWO);
        h.press_button(REMOVE_TWO);
        assert!(h.node("No").contains(bin.center()));
    }

    #[test]
    fn the_question_follows_its_rule() {
        let mut h = two();
        h.press_button(REMOVE_TWO);
        h.config.rules.insert(0, rule("new.exe", combined([1])));
        assert_eq!(h.click("Yes", 0), [UiAction::DeleteRule(2)]);

        h.press_button(REMOVE_ONE);
        assert!(h.asks());
        h.config.rules[1].target = combined([1, 2]);
        assert!(!h.asks(), "its rule was changed");
    }

    #[test]
    fn the_buttons_work_from_the_keyboard() {
        let mut h = two();
        let mut order = Vec::new();
        for _ in 0..12 {
            h.press(Key::Tab);
            order.extend(h.focused());
        }
        let at = |label: &str| order.iter().position(|l| l == label).unwrap_or_else(|| panic!("{label}: {order:?}"));
        assert!(at(EDIT_TWO) < at(REMOVE_TWO), "{order:?}");

        h = two();
        while h.focused().as_deref() != Some(REMOVE_TWO) {
            h.press(Key::Tab);
        }
        assert_eq!(h.press(Key::Enter), []);
        h.frame(Vec::new());
        assert_eq!(h.focused().as_deref(), Some("No"), "the harmless answer");
        h.press(Key::Escape);
        h.frame(Vec::new());
        assert!(!h.asks());
        assert_eq!(h.focused().as_deref(), Some(REMOVE_TWO), "back where it was");
    }

    #[test]
    fn the_keyboard_focus_scrolls_into_view() {
        let rules = (0..15).map(|n| rule(&format!("p{n}.exe"), combined([1]))).collect();
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Wi-Fi", true)], rules);
        let last = "Remove the rule for p14.exe";
        let fold = h.size[1];
        assert!(h.node(last).top() > fold);
        for _ in 0..60 {
            h.press(Key::Tab);
            if h.focused().as_deref() == Some(last) {
                break;
            }
        }
        assert_eq!(h.focused().as_deref(), Some(last));
        assert!(h.node(last).bottom() < fold);
    }

    /// A screen reader's "invoke" is a click without a key or a pointer.
    #[test]
    fn a_screen_reader_gets_the_focus_on_the_question_too() {
        let mut h = two();
        assert_eq!(h.invoke(REMOVE_TWO), []);
        h.frame(Vec::new());
        assert!(h.asks());
        assert_eq!(h.focused().as_deref(), Some("No"));
    }

    #[test]
    fn a_click_with_the_mouse_moves_no_focus() {
        let mut h = two();
        h.press_button(REMOVE_TWO);
        h.frame(Vec::new());
        assert_eq!(h.focused(), None);
        h.click("Yes", 0);
        h.config.rules.remove(1);
        h.frame(Vec::new());
        h.frame(Vec::new());
        assert_eq!(h.focused(), None);
    }

    #[test]
    fn after_a_removal_the_focus_goes_to_the_next_rule_or_to_the_settings() {
        let mut h = two();
        h.config.rules.push(rule("three.exe", combined([1])));
        for (remove, then) in [(REMOVE_TWO, "Remove the rule for three.exe"), ("Remove the rule for three.exe", GEAR), (REMOVE_ONE, GEAR)] {
            while h.focused().as_deref() != Some(remove) {
                h.press(Key::Tab);
            }
            h.press(Key::Enter);
            h.frame(Vec::new());
            while h.focused().as_deref() != Some("Yes") {
                h.press(Key::Tab);
            }
            let actions = h.key(Key::Enter, true);
            let [UiAction::DeleteRule(i)] = actions[..] else { panic!("{actions:?}") };
            h.config.rules.remove(i);
            h.key(Key::Enter, false);
            h.frame(Vec::new());
            assert_eq!(h.focused().as_deref(), Some(then), "after {remove}");
        }
        assert!(h.config.rules.is_empty());
    }

    /// Where the keyboard is must show, also for arrow keys.
    #[test]
    fn every_control_on_the_page_scrolls_into_view_with_the_focus() {
        let links = (1..=8).map(|n| link(n, &format!("Adapter {n}"), n < 7)).collect();
        let mut h = Harness::new(WINDOW_MIN_SIZE, links, two_rules());
        let top = h.places("LanControl")[0].bottom();
        let fold = h.size[1];
        let eye = "Show IP addresses";
        for (key, start, want) in [(Key::Tab, eye, ["Other adapters (2)", REMOVE_ONE]), (Key::ArrowUp, REMOVE_TWO, [REMOVE_ONE, "Other adapters (2)"])] {
            while h.focused().as_deref() != Some(start) {
                h.press(Key::Tab);
            }
            let mut seen = Vec::new();
            for _ in 0..12 {
                h.press(key);
                let Some(name) = h.focused() else { continue };
                if name.starts_with("Settings") || name == "Minimize" {
                    break;
                }
                // A connection's button is called as its card above.
                let places = if name.starts_with("Adapter") {
                    h.nodes().into_iter().filter(|(l, _)| *l == name).map(|(_, r)| r).collect()
                } else {
                    vec![h.node(&name)]
                };
                let seen_whole = places.iter().any(|r| r.top() > top && r.bottom() < fold);
                assert!(seen_whole, "{key:?}: {name} at {places:?}");
                seen.push(name);
            }
            for want in want {
                assert!(seen.iter().any(|s| s == want), "{key:?}: {seen:?}");
            }
        }
    }

    #[test]
    fn icon_buttons_are_big_enough_and_say_what_they_do() {
        let mut h = two();
        for (label, tip) in [("Pause the rule for two.exe", "Pause rule"), (EDIT_TWO, "Edit rule"), (REMOVE_TWO, "Remove rule (Delete)")] {
            let rect = h.node(label);
            assert!(rect.width() >= 28.0 && rect.height() >= 28.0, "{rect:?}");
            assert_eq!(h.tooltip(rect), [tip]);
        }
    }

    #[test]
    fn a_chip_that_cannot_be_used_says_what_happens_meanwhile() {
        let links = vec![link(1, "Ethernet", true), link(2, "Wi-Fi", false), Link { has_gateway: false, ..link(3, "LAN", true) }];
        let to = |n: u32| Target::Link(LinkId(format!("{{{n}}}")));
        let rules = vec![rule("a.exe", to(1)), rule("b.exe", to(2)), rule("c.exe", to(3)), rule("d.exe", to(9)), rule("e.exe", combined([1, 9]))];
        let mut h = Harness::new([760.0, 900.0], links, rules);
        let ethernet = h.chips("Ethernet")[0];
        assert_eq!(h.tooltip(ethernet), ["Ethernet: click to switch a.exe to another connection"]);
        let default = "Windows' default connection";
        for (label, why, instead) in [
            ("Wi-Fi, not connected", "Wi-Fi is not connected.", format!("b.exe uses {default}")),
            ("LAN, no internet", "LAN has no internet access.", format!("c.exe uses {default}")),
        ] {
            let at = h.node(label);
            let tip = h.tooltip(at).concat();
            assert!(tip.contains(why) && tip.contains(&instead), "{tip}");
        }
        let missing = h.chips("Missing connection");
        let tips = [h.tooltip(missing[0]).concat(), h.tooltip(missing[1]).concat()];
        assert!(tips[0].contains(&format!("d.exe uses {default}")), "{tips:?}");
        assert!(tips[1].contains("e.exe uses the other connections of this rule"), "{tips:?}");
    }

    /// Nothing is routed then, whatever the rule says.
    #[test]
    fn no_hover_promises_routing_while_lancontrol_is_not_routing() {
        let links = vec![link(1, "Ethernet", true), link(2, "Wi-Fi", false)];
        let mut h = Harness::new([760.0, 900.0], links, vec![rule("a.exe", combined([1, 2, 9]))]);
        let spread = h.node("Combined");
        assert_eq!(h.tooltip(spread), ["New connections are spread over these."]);
        h.status = Status::SteppedAside;
        for label in ["Wi-Fi, not connected", "Missing connection", "Combined"] {
            let at = h.node(label);
            let tip = h.tooltip(at).concat();
            assert!(tip.contains("LanControl is not routing now, so a.exe uses Windows' default connection."), "{label}: {tip}");
            assert!(!tip.contains("spread") && !tip.contains("other connections") && !tip.contains("Until"), "{label}: {tip}");
        }
        let at = h.node("Wi-Fi, not connected");
        assert!(h.tooltip(at).concat().contains("Wi-Fi is not connected."));
    }

    #[test]
    fn only_a_combined_rule_has_the_tag() {
        let mut h = two();
        assert!(h.places("Combined").is_empty());
        h.config.rules.push(rule("three.exe", combined([1, 77])));
        assert_eq!(h.places("Combined").len(), 1);
    }

    #[test]
    fn chips_wrap_without_overlapping() {
        let links: Vec<Link> = (1..=9).map(|n| link(n, &format!("Adapter number {n}"), n != 4)).collect();
        for width in [WINDOW_MIN_SIZE[0], WINDOW_SIZE[0]] {
            let program = format!("{}.exe", "long-program-name-".repeat(9));
            let mut h = Harness::new([width, 2500.0], links.clone(), vec![rule(&program, combined(1..=9)), rule("b.exe", combined([1]))]);
            let edit = h.node(&format!("Edit the rule for {program}"));
            let chips = h.chips("Adapter");
            let (first, second) = chips.split_at(9);
            assert_eq!(second.len(), 1);
            for (i, a) in first.iter().enumerate() {
                assert!(a.right() < edit.left(), "{a:?} and {edit:?}");
                assert!(first[..i].iter().all(|b| !a.intersects(*b)), "{first:?}");
                assert!(a.bottom() < second[0].top(), "the next row starts below");
            }
        }
    }

    #[test]
    fn the_flow_starts_a_line_when_one_is_full() {
        assert_eq!(flow(&[40.0, 50.0, 30.0, 200.0, 10.0], 100.0), [(0, 0.0), (0, 46.0), (1, 0.0), (2, 0.0), (3, 0.0)]);
        assert_eq!(flow(&[], 100.0), []);
        assert_eq!(flow(&[47.0, 47.0], 100.0), [(0, 0.0), (0, 53.0)], "exactly full");
    }

    /// An icon costs a disk access, so only the rows on screen ask for one.
    #[test]
    fn icons_are_read_only_for_rows_on_screen() {
        let rules = (0..80).map(|n| rule(&format!(r"C:\p{n}.exe"), combined([1]))).collect();
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Wi-Fi", true)], rules);
        let (tx, asked) = std::sync::mpsc::channel();
        h.icons = crate::ui::icons::IconCache::with_extractor(move |p: &Path| {
            let _ = tx.send(p.to_path_buf());
            None
        });
        h.texts();
        let start = Instant::now();
        while h.icons.loading() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let asked: Vec<_> = asked.try_iter().collect();
        assert!((1..12).contains(&asked.len()), "{asked:?}");
        assert_eq!(asked[0], Path::new(r"C:\p0.exe"));
    }

    /// With three cards and the line of other adapters, as on most laptops.
    #[test]
    fn the_first_rules_and_the_empty_state_fit_the_default_window() {
        let links = (1..=4).map(|n| link(n, &format!("Adapter {n}"), n < 4)).collect();
        let mut h = Harness::new(WINDOW_SIZE, links, Vec::new());
        let fold = h.size[1] - 14.0;
        assert!(h.places(NOTHING_RUNS)[0].bottom() < fold);
        h.config.rules = (1..=3).map(|n| rule(&format!("p{n}.exe"), combined([1, 2]))).collect();
        assert!(h.node("Remove the rule for p3.exe").bottom() < fold);
    }

    #[test]
    fn the_empty_state_says_how_apps_get_there() {
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Wi-Fi", true)], Vec::new());
        assert_eq!(h.places(NOTHING_RUNS).len(), 1);
        h.window.running = None;
        assert_eq!(h.places(LOOKING).len(), 1);
    }

    fn running(name: &str, program: &str, folder: Option<&str>, strict_anticheat: bool) -> App {
        let kind = if folder.is_some() { crate::apps::Kind::Game } else { crate::apps::Kind::Program };
        App { name: name.into(), program: program.into(), folder: folder.map(Into::into), kind, running: true, strict_anticheat }
    }

    #[test]
    fn a_running_app_gets_its_connection_with_two_clicks() {
        let links = vec![link(1, "Ethernet", true), link(2, "iPhone", true)];
        let mut h = Harness::new(WINDOW_SIZE, links, vec![rule(r"C:\one.exe", combined([1, 2]))]);
        h.window.running = Some(vec![
            running("one.exe", r"C:\one.exe", None, false),
            running("Dota 2", r"D:\dota\dota2.exe", Some(r"D:\dota"), false),
            running("Strict", r"D:\strict\s.exe", Some(r"D:\strict"), true),
            running("chat.exe", r"C:\chat.exe", None, false),
        ]);
        assert_eq!(h.places("one.exe").len(), 1, "its rule is its row");
        let dota = "Dota 2: Default connection";
        assert!(h.node("Edit the rule for one.exe").bottom() < h.node(dota).top());
        h.press_button(dota);
        let actions = h.click("Use iPhone", 0);
        assert_eq!(actions, [UiAction::UseLink(1, 1)]);
        h.react(actions);
        let file = rule(r"D:\dota\dota2.exe", Target::Link(LinkId("{2}".into())));
        assert_eq!(h.config.rules[1], Rule { name: Some("Dota 2".into()), folder: Some(r"D:\dota".into()), ..file });
        assert!(h.places("Dota 2").len() == 1 && !h.nodes().iter().any(|(l, _)| l == dota));

        h.press_button("Strict: Default connection");
        assert!(h.places("Use iPhone").is_empty() && h.places(BLOCKED).len() == 1);
        h.window.use_link(2, &h.links[1], &mut h.config);
        assert_eq!(h.config.rules.len(), 2);
        h.press(Key::Escape);

        h.press_button("chat.exe: Default connection");
        let actions = h.click("Use more than one…", 0);
        assert_eq!(actions, [UiAction::AddRuleFor(3)]);
        h.react(actions);
        let editor = &h.window.editor.as_ref().unwrap().editor;
        assert_eq!((editor.step, editor.program.as_deref()), (crate::ui::editor::EditorStep::Connection, Some(Path::new(r"C:\chat.exe"))));
    }

    #[test]
    fn a_connection_is_picked_with_the_keyboard() {
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Ethernet", true), link(2, "iPhone", true)], Vec::new());
        h.window.running = Some(vec![running("chat.exe", r"C:\chat.exe", None, false)]);
        let to = |h: &mut Harness, label: &str| {
            for _ in 0..40 {
                if h.focused().as_deref() == Some(label) {
                    return;
                }
                h.press(Key::Tab);
            }
            panic!("no Tab reaches {label}");
        };
        to(&mut h, "chat.exe: Default connection");
        h.press(Key::Enter);
        to(&mut h, "Use iPhone");
        assert_eq!(h.press(Key::Enter), [UiAction::UseLink(0, 1)]);
    }
}
