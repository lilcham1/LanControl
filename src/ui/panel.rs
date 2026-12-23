//! The panel that adds or edits a rule: an overlay that takes the whole
//! window until it is saved or cancelled.

use crate::apps::{App, Kind};
use crate::config::{Config, Rule};
use crate::links::Link;
use crate::ui::address::Addresses;
use crate::ui::editor::{Choice, EditorStep, RuleEditor};
use crate::ui::frame;
use crate::ui::icons::{Glyph, IconCache, glyph_for, paint_glyph};
use crate::ui::model::{self, LinkState, MISSING};
use crate::ui::theme::{self, Palette};
use crate::ui::views::ViewState;
use crate::ui::widgets::{
    card, dashed_outline, elided, focus_ring, follow_focus, in_rect, name_text, primary_button, program_icon, switch,
};
use eframe::egui::text::{LayoutJob, TextFormat};
use eframe::egui::{
    self, Align, Align2, Button, Context, EventFilter, FocusDirection, FontId, Frame, Id, Key, Label, Layout, Margin, Modal, Modifiers, Rect,
    Response, RichText, Role, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, TextStyle, Ui, Vec2, WidgetInfo, pos2, vec2,
};
use std::path::PathBuf;

/// The panel's size, as far as the window has room for it.
const SIZE: Vec2 = vec2(560.0, 456.0);
/// Between the panel and the edge of a small window.
const WINDOW_MARGIN: f32 = 16.0;
const PADDING: f32 = 20.0;
const HEADER: f32 = 52.0;
const FOOTER: f32 = 56.0;
const BUTTON: Vec2 = vec2(88.0, 32.0);
const GAP: f32 = 10.0;

const SEARCH_HEIGHT: f32 = 34.0;
const PROGRAM_ROW: f32 = 36.0;
/// Rows drawn beyond the edges of the list, for Tab to go to.
const SPARE_ROWS: usize = 1;
const PROGRAM_ICON: f32 = 20.0;

const CARD_MIN_WIDTH: f32 = 200.0;
const CARD_HEIGHT: f32 = 64.0;
const CARD_ICON: f32 = 20.0;
const CHECK: f32 = 18.0;

/// What the user asked of the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PanelAction {
    Browse,
    Cancel,
    Save,
}

/// The open panel.
#[derive(Debug)]
pub struct EditorPanel {
    pub editor: RuleEditor,
    /// The rule being edited and its index, as they were when it was opened.
    original: Option<(usize, Rule)>,
    /// This panel waits for its "Browse…" file dialog.
    pub browsing: bool,
    /// The step that was given the keyboard focus, once each time it opens.
    focused: Option<EditorStep>,
    /// The controls that leave Enter to the panel's main button: those where
    /// Enter means nothing else. As drawn last.
    leave_enter: Vec<Id>,
    /// How far the list of programs is scrolled.
    scrolled: f32,
    /// Games and apps are still being looked for.
    pub looking: bool,
    /// Counts the changes of the list while it is open.
    pub(super) list: u32,
}

impl EditorPanel {
    fn new(editor: RuleEditor, original: Option<(usize, Rule)>) -> EditorPanel {
        EditorPanel { editor, original, browsing: false, focused: None, leave_enter: Vec::new(), scrolled: 0.0, looking: false, list: 0 }
    }

    pub fn new_rule(apps: Vec<App>) -> EditorPanel {
        Self::new(RuleEditor::new_rule(apps), None)
    }

    /// The games and apps have been looked for: `apps` is the whole list now,
    /// or stays as it was if that failed.
    pub fn found(&mut self, apps: Option<Vec<App>>) {
        self.looking = false;
        // The rows move either way, so a click on its way is for another one.
        self.list += 1;
        if let Some(apps) = apps {
            self.editor.set_apps(apps);
        }
    }

    pub fn edit(index: usize, rule: &Rule) -> EditorPanel {
        Self::new(RuleEditor::edit(index, rule), Some((index, rule.clone())))
    }

    /// The "Browse…" dialog closed, with the program picked in it, if any.
    pub fn browsed(&mut self, picked: Option<PathBuf>) {
        self.browsing = false;
        if let Some(path) = picked {
            self.editor.choose_program(path);
        }
    }

    /// Puts the rule into `config`: in the place of the one that was opened,
    /// or else of those it replaces, or at the end. If the one that
    /// was opened has changed or gone meanwhile, nothing changes, and the
    /// error says so.
    pub(super) fn save(&self, config: &mut Config, links: &[Link]) -> Result<(), String> {
        if blocked(self.editor.strict_anticheat, config) {
            return Err(BLOCKED.into());
        }
        let Some(rule) = self.editor.rule(links) else { return Ok(()) };
        let Some((index, original)) = &self.original else {
            model::upsert_rule(config, rule);
            return Ok(());
        };
        let name = rule.label();
        match model::replace_rule(config, *index, original, rule) {
            Some(_) => Ok(()),
            None => Err(format!(
                "The rule for {name} was changed or removed while you were editing it, so your changes were not saved."
            )),
        }
    }
}

/// What the parts of the panel need to draw.
struct Look<'a> {
    s: &'a ViewState<'a>,
    addresses: Addresses,
    p: &'a Palette,
}

/// Draws the panel over the window. What is behind it has to be disabled by
/// the caller; this keeps the pointer and Tab from getting there.
pub(super) fn editor_panel(
    ctx: &Context,
    s: &ViewState,
    icons: &mut IconCache,
    panel: &mut EditorPanel,
    addresses: Addresses,
    p: &Palette,
) -> Option<PanelAction> {
    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        return Some(PanelAction::Cancel);
    }
    // Taken before the controls see it, as egui makes Enter a click.
    let ours = ctx.memory(|m| m.focused()).is_none_or(|id| panel.leave_enter.contains(&id));
    let enter = ours && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
    panel.leave_enter.clear();

    let window = ctx.content_rect().size() - Vec2::splat(2.0 * WINDOW_MARGIN);
    let size = SIZE.min(window).floor();
    let visuals = ctx.global_style().visuals.clone();
    let frame = Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(theme::CARD_RADIUS)
        .shadow(visuals.window_shadow);
    let dim = egui::Color32::from_black_alpha(if visuals.dark_mode { 150 } else { 90 });
    let look = Look { s, addresses, p };
    let modal = Modal::new(Id::unique("rule panel")).frame(frame).backdrop_color(dim);
    let shown = modal.show(ctx, |ui| {
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        let title = if panel.original.is_some() { "Edit rule" } else { "Add rule" };
        ctx.accesskit_node_builder(ui.unique_id(), |node| {
            node.set_role(Role::Dialog);
            node.set_label(title);
            node.set_modal();
        });
        let (head, rest) = rect.split_top_bottom_at_y(rect.top() + HEADER);
        let (body, foot) = rest.split_top_bottom_at_y(rest.bottom() - FOOTER);
        let step = panel.editor.step;
        header(ui, head, title, step, p);
        let first = match step {
            EditorStep::Program => Some(program_step(ui, body, panel, icons, enter, look.s.config, p)),
            EditorStep::Connection => connection_step(ui, body, panel, icons, &look),
        };
        if panel.focused != Some(step) {
            panel.focused = Some(step);
            if let Some(id) = first {
                ctx.memory_mut(|m| m.request_focus(id));
            }
        }
        // Its own ids in each step: a press in one is no click in the other.
        ui.push_id(step, |ui| footer(ui, foot, panel, step, enter, &look)).inner
    });
    // The dimmed window is still a window that can be moved.
    frame::drag_window(&shown.backdrop_response);
    shown.inner
}

fn header(ui: &mut Ui, rect: Rect, title: &str, step: EditorStep, p: &Palette) {
    ui.painter().hline(rect.x_range(), rect.bottom(), Stroke::new(1.0, p.border));
    in_rect(ui, rect.shrink2(vec2(PADDING, 0.0)), Layout::left_to_right(Align::Center), |ui| {
        ui.label(name_text(title).size(17.0));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let mut job = LayoutJob::default();
            let mut part = |text: &str, now: bool| {
                let font = if now { FontId::new(13.0, theme::semibold()) } else { FontId::proportional(13.0) };
                job.append(text, 0.0, TextFormat::simple(font, if now { p.accent } else { p.text_muted }));
            };
            part("1 Program", step == EditorStep::Program);
            part(" · ", false);
            part("2 Connection", step == EditorStep::Connection);
            let now = match step {
                EditorStep::Program => "Step 1 of 2: program",
                EditorStep::Connection => "Step 2 of 2: connection",
            };
            let steps = ui.add(Label::new(job).selectable(false));
            steps.widget_info(|| WidgetInfo::labeled(Role::Label, true, now));
        });
    });
}

/// Why Save is disabled.
const NOTHING_PICKED: &str = "Pick a connection to save the rule.";
const BLOCKED: &str = "This game's anti-cheat may not accept LanControl's network driver, so it can get a rule \
                       only in Anti-cheat mode. Turn that on in the settings (the gear at the top) first.";
const BLOCKED_SHORT: &str = "Needs Anti-cheat mode";

/// A game whose anti-cheat may not accept the driver, outside Anti-cheat mode.
fn blocked(strict_anticheat: bool, config: &Config) -> bool {
    strict_anticheat && !config.anticheat_mode
}

/// The buttons, always in sight. `enter`: Enter was pressed for the main one.
fn footer(
    ui: &mut Ui,
    rect: Rect,
    panel: &mut EditorPanel,
    step: EditorStep,
    enter: bool,
    look: &Look,
) -> Option<PanelAction> {
    let (p, links) = (look.p, look.s.links);
    let mut action = None;
    ui.painter().hline(rect.x_range(), rect.top(), Stroke::new(1.0, p.border));
    let inner = rect.shrink2(vec2(PADDING, (FOOTER - BUTTON.y) / 2.0));
    let left = Rect::from_min_size(inner.min, BUTTON);
    let right = |n: f32| Rect::from_min_size(pos2(inner.right() - n * BUTTON.x - (n - 1.0) * GAP, inner.top()), BUTTON);
    let cancel = |ui: &mut Ui, at: Rect| ui.put(at, Button::new("Cancel")).clicked();
    match step {
        EditorStep::Program => {
            let can_browse = !panel.browsing && !look.s.file_dialog;
            let browse = ui.add_enabled_ui(can_browse, |ui| ui.put(left, Button::new("Browse…"))).inner;
            let browse = browse.on_hover_text("Pick a program that is not in the list");
            if browse.on_disabled_hover_text("The file dialog is still open. Close it first.").clicked() {
                panel.browsing = true;
                action = Some(PanelAction::Browse);
            }
            // Picking a program goes on by itself: this is for after "Back".
            let chosen = panel.editor.program.is_some();
            if cancel(ui, right(if chosen { 2.0 } else { 1.0 })) {
                action = Some(PanelAction::Cancel);
            }
            if chosen && ui.put(right(1.0), |ui: &mut Ui| primary_button(ui, "Next", p)).clicked() {
                panel.editor.next();
            }
        }
        EditorStep::Connection => {
            let blocked = blocked(panel.editor.strict_anticheat, look.s.config);
            let why = if blocked { BLOCKED_SHORT } else { NOTHING_PICKED };
            let can_save = panel.editor.can_save(links) && !blocked;
            let editing = panel.editor.editing.is_some();
            if !editing && ui.put(left, Button::new("Back")).clicked() {
                panel.editor.back();
            }
            if !can_save {
                let from = if editing { left.left() } else { left.right() + GAP };
                let room = Rect::from_min_max(pos2(from, inner.top()), pos2(right(2.0).left() - GAP, inner.bottom()));
                in_rect(ui, room, Layout::right_to_left(Align::Center), |ui| {
                    ui.add(Label::new(RichText::new(why).small().color(p.text_muted)).truncate());
                });
            }
            if cancel(ui, right(2.0)) {
                action = Some(PanelAction::Cancel);
            }
            let save = |ui: &mut Ui| ui.put(right(1.0), |ui: &mut Ui| primary_button(ui, "Save", p));
            let save = ui.add_enabled_ui(can_save, save).inner.on_disabled_hover_text(if blocked { BLOCKED } else { why });
            panel.leave_enter.push(save.id);
            if save.clicked() || (enter && can_save) {
                action = Some(PanelAction::Save);
            }
        }
    }
    action
}

// ---- step 1 ----

/// A line of the list.
enum Row<'a> {
    Header(&'static str),
    App(&'a App),
}

/// The list as it is shown: in sections if there is more than one kind. A
/// search puts the best match first instead, whatever its kind.
fn rows(editor: &RuleEditor, looking: bool) -> Vec<Row<'_>> {
    let found = editor.visible_apps();
    let searching = !editor.search.trim().is_empty();
    let sections = !searching && found.iter().any(|a| a.kind != found[0].kind);
    let mut out = Vec::new();
    if looking {
        out.push(Row::Header("Looking for installed games and apps…"));
    }
    let mut kind = None;
    for app in found {
        if sections && kind != Some(app.kind) {
            kind = Some(app.kind);
            out.push(Row::Header(match app.kind {
                Kind::Game => "Games",
                Kind::App => "Apps",
                Kind::Program => "Other running programs",
            }));
        }
        out.push(Row::App(app));
    }
    out
}

/// Draws the search box and the programs; returns the search box's id.
fn program_step(
    ui: &mut Ui,
    body: Rect,
    panel: &mut EditorPanel,
    icons: &mut IconCache,
    enter: bool,
    config: &Config,
    p: &Palette,
) -> Id {
    let inner = body.shrink2(vec2(PADDING, 14.0));
    let arrow_to = arrow_key(ui, panel);
    let (search_rect, _) = inner.split_top_bottom_at_y(inner.top() + SEARCH_HEIGHT);
    let search = search_box(ui, search_rect, &mut panel.editor.search, p);
    panel.leave_enter.push(search.id);

    let list = Rect::from_min_max(pos2(inner.left(), search_rect.bottom() + GAP), inner.max);
    ui.painter().rect(list, theme::CARD_RADIUS, p.card, Stroke::new(1.0, p.border), StrokeKind::Inside);
    let searching = !panel.editor.search.trim().is_empty();
    let rows = rows(&panel.editor, panel.looking);
    let first_app = rows.iter().find_map(|r| if let Row::App(app) = r { Some(*app) } else { None });
    let chosen = panel.editor.program.as_deref();
    let mut picked = None;
    if rows.is_empty() {
        let text = if searching { "Nothing matches." } else { "No games or apps found." };
        in_rect(ui, list.shrink(16.0), Layout::top_down(Align::Center), |ui| {
            ui.add_space((ui.available_height() / 2.0 - 24.0).max(0.0));
            ui.label(text);
            ui.label(RichText::new("Use Browse… to pick any program on this PC.").small().color(p.text_muted));
        });
    } else {
        in_rect(ui, list.shrink2(vec2(1.0, 4.0)), Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut area = ScrollArea::vertical().id_salt("programs").auto_shrink(false);
            if search.changed() {
                area = area.vertical_scroll_offset(0.0);
            } else if let Some(i) = arrow_to {
                let bottom = (i + 1) as f32 * PROGRAM_ROW;
                // With the header above it, if there is one.
                let first = if i > 0 && matches!(rows[i - 1], Row::Header(_)) { i - 1 } else { i };
                let in_view = panel.scrolled.max(bottom - ui.available_height()).min(first as f32 * PROGRAM_ROW);
                area = area.vertical_scroll_offset(in_view);
            }
            let shown = area.show_viewport(ui, |ui, view| {
                ui.set_height(PROGRAM_ROW * rows.len() as f32);
                let top_left = ui.max_rect().min;
                let first = ((view.top() / PROGRAM_ROW) as usize).saturating_sub(SPARE_ROWS);
                let end = (view.bottom() / PROGRAM_ROW).ceil() as usize + SPARE_ROWS;
                for (i, row) in rows.iter().enumerate().take(end).skip(first) {
                    let at = top_left + vec2(0.0, i as f32 * PROGRAM_ROW);
                    let rect = Rect::from_min_size(at, vec2(ui.available_width(), PROGRAM_ROW));
                    let app = match *row {
                        Row::Header(text) => {
                            header_row(ui, rect, text, p);
                            continue;
                        }
                        Row::App(app) => app,
                    };
                    // Enter in the search box picks the first: it stands out.
                    let first = first_app.is_some_and(|f| std::ptr::eq(f, app));
                    let next = first && searching && ui.memory(|m| m.has_focus(search.id));
                    let is_blocked = blocked(app.strict_anticheat, config);
                    let row = app_row(ui, rect, app, chosen == Some(&app.program), next, is_blocked, icons, p);
                    if row.clicked() && !is_blocked {
                        picked = Some(app.clone());
                    }
                }
            });
            panel.scrolled = shown.state.clamped_offset().y;
        });
    }
    if enter && searching {
        picked = first_app.filter(|a| !blocked(a.strict_anticheat, config)).cloned();
    }
    if let Some(app) = picked {
        panel.editor.choose_app(&app);
    }
    search.id
}

/// Moves the focus through the search box and the programs with the up and
/// down keys. Returns the row it went to. (egui's own arrow keys skip what is
/// scrolled out of view.)
fn arrow_key(ui: &Ui, panel: &EditorPanel) -> Option<usize> {
    let focus = ui.memory(|m| m.focused())?;
    let rows = rows(&panel.editor, panel.looking);
    // The apps alone, each with its row.
    let apps: Vec<(usize, &App)> =
        rows.iter().enumerate().filter_map(|(i, r)| if let Row::App(app) = r { Some((i, *app)) } else { None }).collect();
    let on_search = focus == search_id();
    let now = apps.iter().position(|(_, app)| row_id(app) == focus);
    if !on_search && now.is_none() {
        return None;
    }
    let pressed = |key| ui.input_mut(|i| i.consume_key(Modifiers::NONE, key));
    let to = if pressed(Key::ArrowDown) {
        now.map_or(0, |i| i + 1)
    } else if pressed(Key::ArrowUp) && !on_search {
        let Some(above) = now.and_then(|i| i.checked_sub(1)) else {
            ui.memory_mut(|m| m.request_focus(search_id()));
            return None;
        };
        above
    } else {
        return None;
    };
    let (row, app) = *apps.get(to)?;
    let id = row_id(app);
    ui.memory_mut(|m| {
        m.request_focus(id);
        m.move_focus(FocusDirection::None); // egui may have seen the key too
    });
    Some(row)
}

fn search_id() -> Id {
    Id::unique("search programs")
}

/// By path, so that the focus stays on a program while the list changes.
fn row_id(app: &App) -> Id {
    Id::unique(("program", &app.program))
}

fn search_box(ui: &mut Ui, rect: Rect, text: &mut String, p: &Palette) -> Response {
    const SEARCH: &str = "Search games and apps";
    let id = search_id();
    let focused = ui.memory(|m| m.has_focus(id));
    let line = if focused { Stroke::new(1.5, p.accent) } else { Stroke::new(1.0, p.outline().gamma_multiply(0.6)) };
    let fill = ui.visuals().text_edit_bg_color();
    ui.painter().rect(rect, theme::BUTTON_RADIUS, fill, line, StrokeKind::Inside);
    let icon = Rect::from_center_size(pos2(rect.left() + 19.0, rect.center().y), Vec2::splat(16.0));
    paint_glyph(ui.painter(), icon, Glyph::Search, p.text_muted);
    let edit = TextEdit::singleline(text)
        .id(id)
        .frame(Frame::NONE)
        .align(Align2::LEFT_CENTER)
        .hint_text(RichText::new(SEARCH).color(p.text_muted));
    let at = Rect::from_min_max(pos2(rect.left() + 36.0, rect.top() + 2.0), rect.max - vec2(10.0, 2.0));
    let resp = ui.put(at, edit);
    ui.ctx().accesskit_node_builder(id, |node| node.set_label(SEARCH));
    resp
}

/// The name of a section, at the foot of its row.
fn header_row(ui: &mut Ui, rect: Rect, text: &str, p: &Palette) {
    let resp = ui.interact(rect, Id::unique(("program section", text)), Sense::hover());
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, text));
    let at = rect.left_bottom() + vec2(14.0, -7.0);
    ui.painter().text(at, Align2::LEFT_BOTTOM, text, FontId::new(12.0, theme::semibold()), p.text_muted);
}

/// One game, app or program: its icon, its name, the folder it is in, and
/// what is special about it. `next`: Enter picks it. `blocked`: it cannot be
/// picked; it says why.
#[allow(clippy::too_many_arguments)]
fn app_row(
    ui: &mut Ui,
    rect: Rect,
    app: &App,
    chosen: bool,
    next: bool,
    blocked: bool,
    icons: &mut IconCache,
    p: &Palette,
) -> Response {
    let resp = ui.interact(rect, row_id(app), Sense::click());
    follow_focus(&resp);
    if resp.has_focus() {
        // For `arrow_key`.
        let filter = EventFilter { vertical_arrows: true, ..Default::default() };
        ui.memory_mut(|m| m.set_focus_lock_filter(resp.id, filter));
    }
    // All of the last section are running.
    let running = app.running && app.kind != Kind::Program;
    let strict = if blocked { ", needs Anti-cheat mode" } else { ", strict anti-cheat" };
    let spoken = [(running, ", running"), (app.strict_anticheat, strict)];
    let spoken = spoken.iter().filter(|s| s.0).fold(app.name.clone(), |name, s| name + s.1);
    resp.widget_info(|| WidgetInfo::selected(Role::Button, true, chosen, &spoken));
    // An icon is read from disk when it is first asked for.
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let back = rect.shrink2(vec2(4.0, 1.0));
    if chosen {
        ui.painter().rect_filled(back, theme::BUTTON_RADIUS, theme::tint(p.accent, p.card));
    } else if (resp.hovered() || next) && !blocked {
        ui.painter().rect_filled(back, theme::BUTTON_RADIUS, p.card_hover);
    }
    if resp.is_pointer_button_down_on() {
        ui.painter().rect_filled(back, theme::BUTTON_RADIUS, p.text.gamma_multiply(0.06));
    }
    focus_ring(ui, &resp, back.shrink(2.0), p);

    let inner = back.shrink2(vec2(10.0, 0.0));
    let y = inner.center().y;
    let icon = Rect::from_center_size(pos2(inner.left() + PROGRAM_ICON / 2.0, y), Vec2::splat(PROGRAM_ICON));
    program_icon(ui.painter(), icon, icons.get(ui.ctx(), &app.program), p);
    let left = icon.right() + GAP;
    let mut right = inner.right();
    if chosen {
        let check = Rect::from_center_size(pos2(right - 8.0, y), Vec2::splat(16.0));
        paint_glyph(ui.painter(), check, Glyph::Check, p.accent);
        right = check.left() - GAP;
    }
    let strict = if blocked { BLOCKED_SHORT } else { "Anti-cheat" };
    for (text, color) in [(running, "Running", p.ok), (app.strict_anticheat, strict, p.warn)]
        .into_iter()
        .filter_map(|(on, text, color)| on.then_some((text, color)))
    {
        let mark = ui.painter().layout_no_wrap(text.into(), TextStyle::Small.resolve(ui.style()), color);
        right -= mark.size().x;
        ui.painter().galley(pos2(right, y - mark.size().y / 2.0 + 0.5), mark, color);
        right -= GAP;
    }
    let text = if blocked { p.text_muted } else { p.text };
    let name = elided(ui, &app.name, TextStyle::Body.resolve(ui.style()), text, (right - left) * 0.6);
    let folder_left = left + name.size().x + GAP;
    let folder = app.folder.as_deref().or(app.program.parent()).map(|d| d.display().to_string()).unwrap_or_default();
    let folder = elided(ui, &folder, TextStyle::Small.resolve(ui.style()), p.text_muted, right - folder_left);
    ui.painter().galley(pos2(left, y - name.size().y / 2.0), name, text);
    ui.painter().galley(pos2(folder_left, y - folder.size().y / 2.0 + 0.5), folder, p.text_muted);
    if blocked {
        return resp.on_hover_text(BLOCKED);
    }
    resp.on_hover_text(app.program.display().to_string())
}

// ---- step 2 ----

/// Draws the connections to pick from; returns the first card's id.
fn connection_step(ui: &mut Ui, body: Rect, panel: &mut EditorPanel, icons: &mut IconCache, look: &Look) -> Option<Id> {
    let mut first = None;
    in_rect(ui, body.shrink2(vec2(0.0, 1.0)), Layout::top_down(Align::Min), |ui| {
        ScrollArea::vertical().id_salt("connections").auto_shrink(false).show(ui, |ui| {
            Frame::new().inner_margin(Margin::symmetric(PADDING as i8, 14)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = GAP;
                first = connection_content(ui, panel, icons, look);
            });
        });
    });
    first
}

fn connection_content(ui: &mut Ui, panel: &mut EditorPanel, icons: &mut IconCache, look: &Look) -> Option<Id> {
    let (s, p) = (look.s, look.p);
    let muted = |text: &str| Label::new(RichText::new(text).color(p.text_muted)).wrap();
    let draft = panel.editor.draft()?;
    let name = draft.label();
    program_line(ui, &draft, &name, icons, p);
    if s.config.anticheat_mode {
        let why = "In Anti-cheat mode a rule moves downloads and web traffic only. Games and calls use your main connection.";
        note(ui, why, p.accent, p);
    } else if panel.editor.strict_anticheat {
        note(ui, BLOCKED, p.warn, p);
    }
    if panel.original.is_none() {
        replace_note(ui, &draft, s, p);
    }

    let choices = panel.editor.choices(s.links);
    let (mut first, mut toggled) = (None, None);
    if choices.is_empty() {
        card(p).inner_margin(Margin::symmetric(theme::CARD_PADDING, 12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(muted("No connection can be used right now. One that comes up appears here."));
        });
    }
    for (choice, rect) in choices.iter().zip(choice_rects(ui, choices.len())) {
        let card = choice_card(ui, rect, choice, look);
        first = first.or(Some(card.id));
        panel.leave_enter.push(card.id);
        if card.clicked() {
            toggled = Some(choice.id.clone());
        }
    }
    let selected = choices.iter().filter(|c| c.selected).count();
    let unusable = choices.iter().filter(|c| c.selected && c.state != LinkState::Usable).count();
    if unusable > 0 {
        let until = if unusable == 1 { "it is" } else { "they are" };
        let instead = if unusable < selected { "the other connections" } else { "Windows' default connection" };
        ui.add(muted(&format!("Until {until} back, {name} uses {instead}.")));
    }
    ui.add(muted("Pick one connection, or two or more to spread downloads across them (Combined)."));
    if selected >= 2 {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let keep = switch(ui, &mut panel.editor.sticky, "Keep same site on same connection", p);
            follow_focus(&keep);
            panel.leave_enter.push(keep.id);
            let why = "Sites that log you out when your address changes keep working.";
            // In line with the switch's own text.
            Frame::new().inner_margin(Margin { left: 48, ..Margin::ZERO }).show(ui, |ui| {
                ui.add(Label::new(RichText::new(why).small().color(p.text_muted)).wrap());
            });
        });
    }
    ui.add(muted("Tip: leave games on your default connection for the best ping."));
    if let Some(id) = toggled {
        panel.editor.toggle(id, s.links);
    }
    first
}

/// What the rule is for: its icon, its name and where it is.
fn program_line(ui: &mut Ui, rule: &Rule, name: &str, icons: &mut IconCache, p: &Palette) {
    const ICON: f32 = 28.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::hover());
    let icon = Rect::from_center_size(pos2(rect.left() + ICON / 2.0, rect.center().y), Vec2::splat(ICON));
    program_icon(ui.painter(), icon, icons.get(ui.ctx(), &rule.program), p);
    let left = icon.right() + GAP;
    let path = match &rule.folder {
        Some(folder) => format!("Every program in {}", folder.display()),
        None => rule.program.display().to_string(),
    };
    let title = elided(ui, name, FontId::new(15.0, theme::semibold()), p.text, rect.right() - left);
    let small = elided(ui, &path, TextStyle::Small.resolve(ui.style()), p.text_muted, rect.right() - left);
    let top = rect.center().y - (title.size().y + small.size().y) / 2.0;
    let below = top + title.size().y;
    ui.painter().galley(pos2(left, top), title, p.text);
    ui.painter().galley(pos2(left, below), small, p.text_muted);
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, format!("Program: {name}")));
    resp.on_hover_text(path);
}

/// Says which rules Save will replace with `draft`, if any.
fn replace_note(ui: &mut Ui, draft: &Rule, s: &ViewState, p: &Palette) {
    let old: Vec<&Rule> = s.config.rules.iter().filter(|r| draft.replaces(r)).collect();
    let text = match old[..] {
        [] => return,
        [one] => {
            let (chips, _) = model::rule_chips(&one.target, s.links);
            let now = chips.into_iter().map(|c| c.label).collect::<Vec<_>>().join(" + ");
            let name = if one.key() == draft.key() { draft.label() } else { one.label() };
            format!("{name} already has a rule ({now}). Save replaces it.")
        }
        _ => {
            let names = old.iter().map(|r| r.label()).collect::<Vec<_>>().join(", ");
            format!("{} already has {} rules ({names}). Save replaces them.", draft.label(), old.len())
        }
    };
    note(ui, &text, p.accent, p);
}

/// A text to notice, on a faint fill of `color`.
fn note(ui: &mut Ui, text: &str, color: egui::Color32, p: &Palette) {
    Frame::new()
        .fill(theme::tint(color, p.panel))
        .stroke(Stroke::new(1.0, p.panel.lerp_to_gamma(color, 0.3)))
        .corner_radius(theme::BUTTON_RADIUS)
        .inner_margin(Margin::symmetric(12, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(Label::new(text).wrap());
        });
}

/// Takes the space of a grid of `n` cards; returns their places.
fn choice_rects(ui: &mut Ui, n: usize) -> Vec<Rect> {
    if n == 0 {
        return Vec::new();
    }
    let width = ui.available_width();
    let columns = (((width + GAP) / (CARD_MIN_WIDTH + GAP)) as usize).max(1);
    let pitch = (width + GAP) / columns as f32;
    let height = n.div_ceil(columns) as f32 * (CARD_HEIGHT + GAP) - GAP;
    let (area, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    (0..n)
        .map(|i| {
            let (row, column) = ((i / columns) as f32, (i % columns) as f32);
            let at = area.min + vec2((column * pitch).round(), row * (CARD_HEIGHT + GAP));
            Rect::from_min_size(at, vec2((pitch - GAP).floor(), CARD_HEIGHT))
        })
        .collect()
}

/// A connection to tick: what it is, its address and speed, and a check box.
/// One that cannot be used now is grey and dashed, as in the rules table.
fn choice_card(ui: &mut Ui, rect: Rect, choice: &Choice, look: &Look) -> Response {
    let (s, p) = (look.s, look.p);
    let resp = ui.interact(rect, Id::unique(("connection choice", &choice.id.0)), Sense::click());
    follow_focus(&resp);
    let usable = choice.state == LinkState::Usable;
    let name = choice.link.map_or(MISSING, |l| &l.name);
    // The left of the second line, and what screen readers say instead.
    let (detail, spoken) = match choice.link {
        Some(l) if usable => (look.addresses.of(l), if l.is_default { "default" } else { "up" }),
        Some(l) if l.up => ("No internet".into(), "no internet"),
        Some(_) => ("Not connected".into(), "not connected"),
        None => ("No longer on this PC".into(), "no longer on this PC"),
    };
    resp.widget_info(|| WidgetInfo::selected(Role::CheckBox, true, choice.selected, format!("{name}, {spoken}")));

    let painter = ui.painter();
    let base = if choice.selected && usable { theme::tint(p.accent, p.card) } else { p.card };
    let fill = if resp.is_pointer_button_down_on() {
        base.lerp_to_gamma(p.text, 0.09)
    } else if resp.hovered() {
        base.lerp_to_gamma(p.text, 0.04)
    } else {
        base
    };
    painter.rect_filled(rect, theme::CARD_RADIUS, fill);
    let line = match (choice.selected, usable) {
        (true, true) => Stroke::new(1.5, p.accent),
        (true, false) => Stroke::new(1.5, p.text_muted),
        (false, _) => Stroke::new(1.0, p.border.lerp_to_gamma(p.text_muted, 0.3)),
    };
    if usable {
        painter.rect_stroke(rect, theme::CARD_RADIUS, line, StrokeKind::Inside);
    } else {
        painter.extend(dashed_outline(rect.shrink(0.75), theme::CARD_RADIUS, line));
    }
    focus_ring(ui, &resp, rect.expand(1.0), p);

    let inner = rect.shrink2(vec2(14.0, 10.0));
    let (upper, lower) = (inner.top() + 11.0, inner.bottom() - 9.0);
    let color = if usable { s.hues.color(choice.id, ui.visuals().dark_mode) } else { p.text_muted };
    let glyph = choice.link.map_or(Glyph::Warning, |l| glyph_for(l.kind));
    let icon = Rect::from_min_size(pos2(inner.left(), upper - CARD_ICON / 2.0), Vec2::splat(CARD_ICON));
    paint_glyph(painter, icon, glyph, color);

    let check = Rect::from_min_size(pos2(inner.right() - CHECK, upper - CHECK / 2.0), Vec2::splat(CHECK));
    if choice.selected {
        let (fill, mark) = if usable { (p.accent, p.on_accent()) } else { (p.text_muted, p.card) };
        painter.rect_filled(check, 4.0, fill);
        paint_glyph(painter, check.shrink(3.0), Glyph::Check, mark);
    } else {
        painter.rect_stroke(check, 4.0, Stroke::new(1.0, p.outline()), StrokeKind::Inside);
    }

    let small = TextStyle::Small.resolve(ui.style());
    let mut right = check.left() - GAP;
    if choice.link.is_some_and(|l| l.is_default) {
        let text = painter.layout_no_wrap("Default".into(), small.clone(), p.accent);
        let size = text.size() + vec2(14.0, 4.0);
        let badge = Rect::from_min_size(pos2(right - size.x, upper - size.y / 2.0), size);
        painter.rect_filled(badge, theme::BUTTON_RADIUS, theme::tint(p.accent, fill));
        painter.galley(badge.center() - text.size() / 2.0, text, p.accent);
        right = badge.left() - 6.0;
    }
    let text = if usable { p.text } else { p.text_muted };
    let left = icon.right() + GAP;
    let title = elided(ui, name, FontId::new(14.0, theme::semibold()), text, right - left);
    let cut = title.elided;
    painter.galley(pos2(left, upper - title.size().y / 2.0), title, text);

    let mut right = inner.right();
    if usable {
        let down = s.throughput.get(choice.id).map_or("–".into(), |t| model::fmt_mbps(t.down_bps));
        let speed = painter.layout_no_wrap(format!("↓ {down} Mbps"), small.clone(), p.text_muted);
        right -= speed.size().x;
        painter.galley(pos2(right, lower - speed.size().y / 2.0), speed, p.text_muted);
        right -= GAP;
    }
    let detail = elided(ui, &detail, small, p.text_muted, right - inner.left());
    painter.galley(pos2(inner.left(), lower - detail.size().y / 2.0), detail, p.text_muted);
    if cut { resp.on_hover_text(name) } else { resp }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Target;
    use crate::links::LinkId;
    use crate::ui::model::Severity;
    use crate::ui::address::MASK;
    use crate::ui::harness::{Harness, link, programs, rule, two_rules};
    use crate::ui::views::{UiAction, WINDOW_MIN_SIZE, WINDOW_SIZE};
    use crate::procs::RunningProgram;
    use eframe::egui::Event;
    use std::path::Path;
    use std::time::{Duration, Instant};

    const ADD: &str = "+  Add rule";
    const SEARCH: &str = "Search games and apps";
    const EDIT_TWO: &str = "Edit the rule for two.exe";

    fn id(n: u32) -> LinkId {
        LinkId(format!("{{{n}}}"))
    }

    fn to(n: u32) -> Target {
        Target::Link(id(n))
    }

    fn combined(ids: &[u32]) -> Target {
        Target::Combined { links: ids.iter().map(|n| id(*n)).collect(), sticky_by_destination: true }
    }

    /// Two usable connections, one that is down, and some programs.
    fn window(rules: Vec<Rule>) -> Harness {
        let links = vec![link(1, "Ethernet", true), link(2, "Wi-Fi", true), link(3, "iPhone", false)];
        let mut h = Harness::new(WINDOW_SIZE, links, rules);
        h.apps = programs(["chrome.exe", "discord.exe", "steam.exe"]);
        h
    }

    fn game(name: &str, program: &str, folder: &str) -> App {
        let (program, folder) = (program.into(), Some(folder.into()));
        App { name: name.into(), program, folder, kind: Kind::Game, running: false, strict_anticheat: false }
    }

    /// Two games, an app and a running program.
    fn installed() -> Vec<App> {
        let dota = App { running: true, ..game("Dota 2", r"D:\dota\bin\dota2.exe", r"D:\dota") };
        let elden = App { strict_anticheat: true, ..game("ELDEN RING", r"D:\er\eldenring.exe", r"D:\er") };
        let steam = App { kind: Kind::App, folder: None, running: true, ..game("Steam", r"C:\s\steam.exe", "") };
        [vec![dota, elden, steam], programs(["notepad.exe"])].concat()
    }

    impl Harness {
        /// Presses the control called `label` and does what the app does.
        fn act(&mut self, label: &str) -> Vec<UiAction> {
            if label == ADD {
                // Its button is in a menu of its own.
                let ctrl = Modifiers { ctrl: true, command: true, ..Modifiers::NONE };
                let actions = self.shortcut(ctrl, Key::N);
                return self.react(actions);
            }
            let at = self.node(label).center();
            let actions = self.click_at(at);
            self.react(actions)
        }

        fn act_key(&mut self, key: Key) -> Vec<UiAction> {
            let actions = self.key(key, true);
            let actions = self.react(actions);
            self.key(key, false);
            self.frame(Vec::new());
            actions
        }

        fn is_open(&self) -> bool {
            self.window.editor.is_some()
        }

        fn tab_to(&mut self, label: &str) {
            for _ in 0..60 {
                if self.focused().as_deref() == Some(label) {
                    return;
                }
                self.press(Key::Tab);
            }
            panic!("no Tab reaches {label}");
        }

        fn picture(&mut self) -> String {
            self.texts().into_iter().map(|(t, _)| t + "\n").collect()
        }
    }

    #[test]
    fn a_rule_is_added_in_two_steps() {
        let mut h = window(two_rules());
        h.act(ADD);
        assert!(h.places("Add rule").len() == 1 && h.places("1 Program · 2 Connection").len() == 1);
        h.act("steam.exe");
        let body = h.picture();
        assert!(body.contains("Pick one connection, or two or more to spread downloads across them (Combined)."), "{body}");
        assert!(body.contains("Tip: leave games on your default connection for the best ping."), "{body}");
        assert_eq!(h.act("Wi-Fi, up"), []);
        assert_eq!(h.act("Save"), [UiAction::SaveRule]);
        assert!(!h.is_open());
        assert_eq!(h.config.rules.len(), 3);
        assert_eq!(h.config.rules[2], rule(r"C:\p\steam.exe", to(2)));
    }

    #[test]
    fn games_come_first_and_a_rule_for_one_covers_its_folder() {
        let mut h = window(vec![rule(r"D:\dota\bin\dota2.exe", to(3)), rule(r"D:\dota\other.exe", to(1)), rule("b.exe", to(1))]);
        h.apps = installed();
        h.act(ADD);
        let tops: Vec<f32> = ["Games", "Dota 2, running", "ELDEN RING, needs Anti-cheat mode", "Apps", "Steam, running", "Other running programs", "notepad.exe"]
            .map(|l| h.node(l).top())
            .into();
        assert!(tops.is_sorted_by(|a, b| a < b), "{tops:?}");
        h.act("Dota 2, running");
        assert_eq!(h.places(r"Every program in D:\dota").len(), 1);
        assert_eq!(h.places("Dota 2 already has 2 rules (dota2.exe, other.exe). Save replaces them.").len(), 1);
        assert!(!h.picture().contains("anti-cheat"));
        h.act("Wi-Fi, up");
        h.act("Save");
        let file = rule(r"D:\dota\bin\dota2.exe", to(2));
        let dota = Rule { name: Some("Dota 2".into()), folder: Some(r"D:\dota".into()), ..file };
        assert_eq!(h.config.rules, [dota, rule("b.exe", to(1))]);

        h.act(ADD);
        h.act("ELDEN RING, needs Anti-cheat mode");
        assert!(h.is_open() && !h.picture().contains("Back"), "not picked: {}", h.picture());
        h.act("Steam, running");
        assert!(!h.picture().contains("anti-cheat"));
        h.act("Wi-Fi, up");
        h.act("Save");
        assert_eq!(h.config.rules[2], Rule { name: Some("Steam".into()), ..rule(r"C:\s\steam.exe", to(2)) });
    }

    #[test]
    fn a_game_with_strict_anti_cheat_needs_anti_cheat_mode() {
        let mut h = window(two_rules());
        h.apps = installed();
        h.act(ADD);
        h.act("ELDEN RING, needs Anti-cheat mode");
        assert!(h.places("Back").is_empty(), "not picked");
        // Nor by hand, from its folder.
        h.window.editor.as_mut().unwrap().browsed(Some(r"D:\er\bin\start.exe".into()));
        h.frame(Vec::new());
        assert!(h.picture().contains("only in Anti-cheat mode"));
        assert!(h.act("Wi-Fi, up").is_empty());
        assert_eq!(h.act("Save"), [], "Save is off");
        h.act("Cancel");

        h.config.anticheat_mode = true;
        h.act(ADD);
        h.act("ELDEN RING, strict anti-cheat");
        h.act("Wi-Fi, up");
        assert_eq!(h.act("Save"), [UiAction::SaveRule]);
        assert_eq!(h.config.rules.len(), 3);
    }

    #[test]
    fn the_arrow_keys_and_a_search_pass_over_the_headers() {
        let mut h = window(Vec::new());
        h.apps = installed();
        h.act(ADD);
        h.frame(Vec::new());
        let mut seen = Vec::new();
        for _ in 0..5 {
            h.press(Key::ArrowDown);
            seen.extend(h.focused());
        }
        let last = "notepad.exe";
        assert_eq!(seen, ["Dota 2, running", "ELDEN RING, needs Anti-cheat mode", "Steam, running", last, last]);
        for _ in 0..4 {
            h.press(Key::ArrowUp);
        }
        assert_eq!(h.focused().as_deref(), Some(SEARCH));
        h.frame(vec![Event::Text("ste".into())]);
        assert!(h.places("Games").is_empty() && h.places("Apps").is_empty());
        h.act_key(Key::Enter);
        assert_eq!(h.window.editor.as_ref().unwrap().editor.program, Some(r"C:\s\steam.exe".into()));
    }

    #[test]
    fn games_found_later_join_the_open_list() {
        const LOOKING: &str = "Looking for installed games and apps…";
        let mut h = window(Vec::new());
        h.act(ADD);
        h.window.editor.as_mut().unwrap().looking = true;
        h.frame(Vec::new());
        h.press(Key::ArrowDown);
        assert_eq!(h.focused().as_deref(), Some("chrome.exe"));
        h.node(LOOKING);
        // A click on its way when the rows move is for none of them.
        let at = h.node("chrome.exe").center();
        h.frame(vec![Event::PointerMoved(at)]);
        h.window.editor.as_mut().unwrap().found(Some([installed(), programs(["chrome.exe"])].concat()));
        let button = |pressed| Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        h.frame(vec![button(true), button(false)]);
        assert_eq!(h.window.editor.as_ref().unwrap().editor.step, EditorStep::Program);
        assert!(h.places(LOOKING).is_empty() && h.places("Dota 2").len() == 1);
        assert_eq!(h.focused().as_deref(), Some("chrome.exe"), "the focus stays on its program");

        let panel = h.window.editor.as_mut().unwrap();
        panel.looking = true;
        panel.found(None);
        assert!(!panel.looking && h.places("Dota 2").len() == 1, "nothing new was found");
    }

    #[test]
    fn two_connections_make_it_combined_and_offer_to_keep_sites_together() {
        let keep = "Keep same site on same connection";
        let mut h = window(Vec::new());
        h.act(ADD);
        h.act("steam.exe");
        h.act("Wi-Fi, up");
        assert!(h.places(keep).is_empty());
        h.act("Ethernet, default");
        h.act(keep);
        h.act("Save");
        let target = Target::Combined { links: vec![id(1), id(2)], sticky_by_destination: false };
        assert_eq!(h.config.rules, [rule(r"C:\p\steam.exe", target)]);
    }

    #[test]
    fn a_second_file_dialog_waits_for_the_first() {
        let mut h = window(Vec::new());
        h.act(ADD);
        assert_eq!(h.act("Browse…"), [UiAction::BrowseProgram]);
        h.file_dialog = true;
        h.act("Cancel");
        h.act(ADD);
        assert_eq!(h.act("Browse…"), [], "the first is still open");
        h.frame(vec![Event::PointerGone]);
        let browse = h.node("Browse…");
        let tip = h.tooltip(browse);
        assert!(tip.iter().any(|t| t.contains("still open")), "{tip:?}");
        h.file_dialog = false;
        assert_eq!(h.act("Browse…"), [UiAction::BrowseProgram]);
    }

    #[test]
    fn back_keeps_the_choices_and_next_goes_on() {
        let mut h = window(Vec::new());
        h.act(ADD);
        assert!(h.places("Next").is_empty() && h.places("Back").is_empty());
        h.act("steam.exe");
        h.act("Wi-Fi, up");
        h.act("Back");
        h.frame(Vec::new());
        assert_eq!(h.focused().as_deref(), Some(SEARCH));
        h.act("Next");
        h.act("Save");
        assert_eq!(h.config.rules, [rule(r"C:\p\steam.exe", to(2))]);
    }

    /// The first of two rules for a program is the one that counts, so an
    /// edit of the second must not land there.
    #[test]
    fn an_edit_is_saved_to_the_rule_it_was_opened_from() {
        let rules = vec![rule("game.exe", to(1)), rule("game.exe", to(2))];
        let mut h = window(rules.clone());
        let edit = h.nodes().into_iter().filter(|(l, _)| l == "Edit the rule for game.exe").nth(1).unwrap().1;
        let actions = h.click_at(edit.center());
        assert_eq!(h.react(actions), [UiAction::EditRule(1)]);
        assert!(h.places("Back").is_empty(), "the program is fixed");
        h.act("Ethernet, default");
        h.act("Save");
        assert_eq!(h.config.rules, [rules[0].clone(), rule("game.exe", combined(&[1, 2]))]);
    }

    #[test]
    fn an_edit_of_a_rule_that_has_gone_overwrites_nothing() {
        let mut h = window(two_rules());
        h.act(EDIT_TWO);
        h.act("Wi-Fi, up");
        h.config.rules[1] = rule("other.exe", to(1));
        let before = h.config.rules.clone();
        h.act("Save");
        assert_eq!(h.config.rules, before);
        assert!(!h.is_open());
        assert!(h.notices.items()[0].text.contains("two.exe was changed or removed"), "{:?}", h.notices);

        // Only its place has changed.
        let mut h = window(two_rules());
        h.act(EDIT_TWO);
        h.act("Wi-Fi, up");
        h.config.rules.insert(0, rule("other.exe", to(1)));
        h.act("Save");
        let names: Vec<_> = h.config.rules.iter().map(|r| r.label()).collect();
        assert_eq!(names, ["other.exe", "one.exe", "two.exe"]);
        assert_eq!(h.config.rules[2].target, combined(&[2, 77]));
    }

    #[test]
    fn a_program_that_has_a_rule_is_pointed_out() {
        let mut h = window(vec![rule("C:/P/Steam.EXE", combined(&[1, 77])), rule("b.exe", to(1))]);
        h.act(ADD);
        h.act("chrome.exe");
        assert!(!h.picture().contains("already has a rule"));
        h.act("Back");
        h.act("steam.exe");
        let note = "steam.exe already has a rule (Ethernet + Missing connection). Save replaces it.";
        assert_eq!(h.places(note).len(), 1);
        h.act("Wi-Fi, up");
        h.act("Save");
        assert_eq!(h.config.rules, [rule(r"C:\p\steam.exe", to(2)), rule("b.exe", to(1))]);
    }

    /// All that the main window offers, with the panel open.
    const BEHIND: [&str; 6] = [
        "Show IP addresses",
        "Other adapters (1)",
        "Edit the rule for one.exe",
        "Remove the rule for one.exe",
        "Dismiss information: A notice",
        "Settings",
    ];

    #[test]
    fn nothing_behind_the_panel_reacts() {
        let open = |size| {
            let mut h = window(two_rules());
            h.size = size;
            h.notices.push("A notice".into(), Severity::Info);
            // Seen by egui before the panel opens, as in the app.
            let places: Vec<Rect> = BEHIND.iter().map(|l| h.node(l)).collect();
            h.react(vec![UiAction::AddRule]); // its button may be below the fold
            h.frame(Vec::new());
            assert!(h.is_open());
            (h, places)
        };
        // Wide, so that all of it can be clicked beside the panel or through it.
        let (mut h, places) = open([1500.0, 900.0]);
        let before = h.picture();
        for rect in &places {
            assert_eq!(h.click_at(rect.center()), [], "{rect:?}");
            h.frame(Vec::new());
        }
        assert!(h.is_open() && h.window.addresses == Addresses::Hidden);
        assert_eq!(h.picture(), before);

        for key in [Key::Tab, Key::ArrowUp, Key::ArrowLeft, Key::ArrowRight, Key::ArrowDown] {
            let (mut h, _) = open(WINDOW_SIZE);
            for _ in 0..12 {
                assert_eq!(h.press(key), []);
                let at = h.focused().unwrap_or_default();
                assert!(!BEHIND.contains(&at.as_str()), "{key:?} leads to {at}");
            }
        }
        for label in BEHIND {
            assert_eq!(h.invoke(label), [], "a screen reader presses {label}");
        }

        let (mut h, _) = open(WINDOW_MIN_SIZE);
        let before = h.places("APPS");
        h.frame(vec![Event::PointerMoved(pos2(8.0, 200.0))]);
        for _ in 0..10 {
            let delta = vec2(0.0, -50.0);
            h.frame(vec![Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta,
                source: egui::MouseWheelSource::Wheel,
                phase: egui::TouchPhase::Move,
                modifiers: Modifiers::NONE,
            }]);
        }
        assert_eq!(h.places("APPS"), before, "the page behind does not scroll");
    }

    #[test]
    fn opening_the_panel_closes_the_remove_question() {
        let mut h = window(two_rules());
        h.act("Remove the rule for one.exe");
        assert!(!h.places("Remove?").is_empty());
        h.act(EDIT_TWO);
        assert!(h.is_open() && h.places("Remove?").is_empty());
        // Escape is the panel's, and the question stays closed.
        assert_eq!(h.act_key(Key::Escape), []);
        assert!(!h.is_open() && h.places("Remove?").is_empty());
        assert_eq!(h.config.rules, two_rules());
    }

    #[test]
    fn the_focus_goes_into_the_panel_and_back_to_the_button() {
        for (opener, first) in [(ADD, SEARCH), (EDIT_TWO, "Ethernet, default")] {
            for close in ["Escape", "Cancel", "Save"] {
                let mut h = window(two_rules());
                h.act(opener);
                // egui draws a new overlay unseen at first, to measure it.
                h.frame(Vec::new());
                h.frame(Vec::new());
                assert_eq!(h.focused().as_deref(), Some(first));
                if close == "Escape" {
                    h.act_key(Key::Escape);
                } else {
                    if close == "Save" && opener == ADD {
                        h.act("steam.exe");
                        h.frame(Vec::new());
                        assert_eq!(h.focused().as_deref(), Some("Ethernet, default"));
                        h.act_key(Key::Space);
                    }
                    h.act(close);
                }
                h.frame(Vec::new());
                h.frame(Vec::new());
                assert!(!h.is_open());
                let back = if opener == ADD { "Settings" } else { opener };
                assert_eq!(h.focused().as_deref(), Some(back), "after {close}");
            }
        }
        // The first rule: the menu that opened the panel is closed now.
        let mut h = window(Vec::new());
        h.act(ADD);
        h.act("steam.exe");
        h.act("Wi-Fi, up");
        h.act("Save");
        h.frame(Vec::new());
        h.frame(Vec::new());
        assert_eq!(h.focused().as_deref(), Some("Settings"));
    }

    #[test]
    fn enter_saves_unless_a_button_has_the_focus() {
        let mut h = window(two_rules());
        h.act(EDIT_TWO);
        h.frame(Vec::new());
        assert_eq!(h.act_key(Key::Space), [], "the space bar ticks the first card");
        assert_eq!(h.act_key(Key::Enter), [UiAction::SaveRule]);
        assert_eq!(h.config.rules[1].target, combined(&[1, 77]));

        h.act(EDIT_TWO);
        h.tab_to("Cancel");
        assert_eq!(h.act_key(Key::Enter), []);
        assert!(!h.is_open(), "it cancels");

        h.act(EDIT_TWO);
        h.tab_to("Save");
        assert_eq!(h.act_key(Key::Enter), [UiAction::SaveRule], "once");

        h.act(ADD);
        h.act("steam.exe");
        h.frame(Vec::new());
        assert_eq!(h.act_key(Key::Enter), []);
        assert!(h.is_open(), "nothing to save yet");
        assert!(h.window.editor.as_ref().unwrap().editor.selected.is_empty());
        h.tab_to("Back");
        h.act_key(Key::Enter);
        assert_eq!(h.places("Back").len(), 0);
    }

    #[test]
    fn ctrl_n_opens_the_panel_but_not_behind_it_or_while_typing() {
        let ctrl = Modifiers { ctrl: true, command: true, ..Modifiers::NONE };
        let mut h = window(two_rules());
        for other in [Modifiers::NONE, Modifiers { alt: true, ..ctrl }, Modifiers { shift: true, ..ctrl }] {
            assert_eq!(h.shortcut(other, Key::N), [], "{other:?}");
        }
        h.act("Remove the rule for one.exe");
        let actions = h.shortcut(ctrl, Key::N);
        assert_eq!(h.react(actions), [UiAction::AddRule]);
        assert!(h.places("Remove?").is_empty());
        h.frame(Vec::new());
        h.frame(Vec::new());
        assert_eq!(h.focused().as_deref(), Some(SEARCH));
        h.frame(vec![Event::Text("st".into())]);
        assert_eq!(h.shortcut(ctrl, Key::N), []);
        h.press(Key::Delete);
        assert_eq!(h.window.editor.as_ref().unwrap().editor.search, "st", "still the same panel");
        h.act("steam.exe");
        assert_eq!(h.shortcut(ctrl, Key::N), [], "nor on a card");
        assert_eq!(h.press(Key::Delete), []);
        assert!(h.places("Remove?").is_empty());
    }

    #[test]
    fn enter_in_an_empty_search_picks_nothing() {
        let mut h = window(Vec::new());
        h.act(ADD);
        h.act("steam.exe");
        h.act("Back");
        h.frame(Vec::new());
        h.window.editor.as_mut().unwrap().editor.search = "  ".into();
        assert_eq!(h.focused().as_deref(), Some(SEARCH));
        h.act_key(Key::Enter);
        assert_eq!(h.window.editor.as_ref().unwrap().editor.step, EditorStep::Program);
    }

    #[test]
    fn a_search_narrows_the_list_and_enter_picks_the_first() {
        let mut h = window(Vec::new());
        h.act(ADD);
        h.frame(Vec::new());
        assert_eq!(h.act_key(Key::Enter), []);
        assert_eq!(h.places("1 Program · 2 Connection").len(), 1);
        assert!(h.window.editor.as_ref().unwrap().editor.program.is_none(), "Enter alone picks nothing");
        h.frame(vec![Event::Text("ST".into())]);
        assert!(h.places("chrome.exe").is_empty() && h.places("steam.exe").len() == 1);
        h.act_key(Key::Enter);
        assert_eq!(h.window.editor.as_ref().unwrap().editor.program, Some(r"C:\p\steam.exe".into()));
        h.act("Back");
        h.frame(Vec::new());
        h.frame(vec![Event::Text("xyz".into())]);
        assert_eq!(h.places("Nothing matches.").len(), 1);
    }

    #[test]
    fn the_list_works_with_the_arrow_keys() {
        let mut h = window(Vec::new());
        h.apps = programs((0..40).map(|n| format!("p{n:02}.exe")));
        h.act(ADD);
        h.frame(Vec::new());
        for _ in 0..30 {
            h.press(Key::ArrowDown);
        }
        assert_eq!(h.focused().as_deref(), Some("p29.exe"));
        let (row, list_end) = (h.node("p29.exe"), h.node("Browse…").top());
        assert!(row.bottom() < list_end && row.top() > h.node(SEARCH).bottom(), "{row:?}");
        for _ in 0..30 {
            h.press(Key::ArrowUp);
        }
        assert_eq!(h.focused().as_deref(), Some(SEARCH));
        for _ in 0..50 {
            h.press(Key::ArrowDown);
        }
        assert_eq!(h.focused().as_deref(), Some("p39.exe"), "it ends at the last one");
        for _ in 0..10 {
            h.press(Key::ArrowUp);
        }
        h.act_key(Key::Enter);
        assert_eq!(h.window.editor.as_ref().unwrap().editor.program, Some(r"C:\p\p29.exe".into()));
    }

    #[test]
    fn a_disabled_save_says_why() {
        let mut h = window(two_rules());
        h.act(ADD);
        h.act("steam.exe");
        assert_eq!(h.places(NOTHING_PICKED).len(), 1);
        assert_eq!(h.act("Save"), []);
        assert!(h.is_open());
        h.act("Wi-Fi, up");
        assert!(h.places(NOTHING_PICKED).is_empty());
        h.act("Wi-Fi, up");
        assert_eq!(h.places(NOTHING_PICKED).len(), 1);
    }

    #[test]
    fn a_connection_that_cannot_be_used_stays_and_says_what_happens_meanwhile() {
        let mut h = window(vec![rule("one.exe", to(1)), rule("two.exe", combined(&[3, 77]))]);
        h.act(EDIT_TWO);
        h.node("iPhone, not connected");
        h.node("Missing connection, no longer on this PC");
        let default = "Windows' default connection.";
        assert!(h.picture().contains(&format!("Until they are back, two.exe uses {default}")));
        h.act("iPhone, not connected");
        assert!(h.picture().contains(&format!("Until it is back, two.exe uses {default}")));
        h.act("Wi-Fi, up");
        assert!(h.picture().contains("Until it is back, two.exe uses the other connections."));
        h.act("Save");
        assert_eq!(h.config.rules[1].target, combined(&[2, 77]));
    }

    #[test]
    fn the_cards_hide_the_addresses_too() {
        let mut h = window(two_rules());
        h.links[1].v4 = None;
        h.links[1].v6 = Some("2001:db8::7".parse().unwrap());
        h.act(EDIT_TWO);
        assert_eq!(h.places(MASK).len(), 4, "on two cards, and on two behind");
        let all = h.everything();
        assert!(h.is_open() && all.contains("Edit rule"));
        for address in ["192.168.", "2001:db8"] {
            assert!(!all.contains(address), "{address}");
        }
        h.window.addresses = Addresses::Shown;
        assert_eq!((h.places("192.168.100.200").len(), h.places("2001:db8::7").len()), (2, 2));
        h.window.set_open(false);
        assert!(h.is_open(), "it is still there when the window comes back");
        assert_eq!(h.places(MASK).len(), 4);
    }

    /// An icon costs a disk access, and there may be hundreds of programs.
    #[test]
    fn icons_are_read_for_drawn_rows_and_failures_retried_once_per_opening() {
        let (tx, asked) = std::sync::mpsc::channel();
        let mut h = window(Vec::new());
        h.apps = programs((0..250).map(|n| format!("p{n:03}.exe")));
        h.icons = IconCache::with_extractor(move |p: &Path| {
            let _ = tx.send(p.to_path_buf());
            None
        });
        let mut counts = Vec::new();
        for _ in 0..2 {
            h.act(ADD);
            for _ in 0..5 {
                h.texts();
                let start = Instant::now();
                while h.icons.loading() && start.elapsed() < Duration::from_secs(10) {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            counts.push(asked.try_iter().count());
            h.act_key(Key::Escape);
        }
        assert!((5..15).contains(&counts[0]), "{counts:?}");
        assert_eq!(counts[0], counts[1], "each failure is tried once more");
    }

    #[test]
    fn it_fits_the_smallest_window() {
        let long = "An adapter with a very long name that cannot possibly fit its card";
        let mut links: Vec<Link> = (1..=9).map(|n| link(n, &format!("{long} {n}"), true)).collect();
        links[1].v4 = None;
        links[1].v6 = Some("2001:db8:1234:5678:9abc:def0:1234:5678".parse().unwrap());
        let program = format!(r"C:\{}\{}.exe", "folder-".repeat(30), "long-program-name-".repeat(12));
        let mut h = Harness::new(WINDOW_MIN_SIZE, links, vec![rule(&program, combined(&[1, 2, 3, 77]))]);
        let folder = Path::new(&program).parent().map(Into::into);
        let running = RunningProgram { path: program.clone().into(), name: "a long name ".repeat(20) };
        h.apps = vec![App { folder, strict_anticheat: true, kind: Kind::App, ..running.into() }];
        h.window.addresses = Addresses::Shown;
        h.config.anticheat_mode = true; // or the strict app could not be picked
        h.speeds(98_765_432_100, 98_765_432_100);
        let screen = Rect::from_min_size(pos2(0.0, 0.0), WINDOW_MIN_SIZE.into());
        h.react(vec![UiAction::AddRule]); // its button is below the fold
        h.frame(Vec::new());
        for buttons in [["Browse…", "Cancel"], ["Back", "Cancel"]] {
            for (what, rect) in h.nodes() {
                assert!(rect.left() >= 0.0 && rect.right() <= screen.right(), "{rect:?}: {what}");
            }
            for button in buttons {
                assert!(screen.shrink(WINDOW_MARGIN).contains_rect(h.node(button)), "{button}");
            }
            h.act_key(Key::ArrowDown);
            h.act_key(Key::Enter);
        }
        // By keyboard through all the cards: each scrolls into view.
        let save = h.node("Save");
        for n in 1..=9 {
            let name = format!("{long} {n}, {}", if n == 1 { "default" } else { "up" });
            h.tab_to(&name);
            h.frame(Vec::new());
            let card = h.node(&name);
            assert!(card.top() > 60.0 && card.bottom() < save.top(), "{n}: {card:?}");
        }
    }

    #[test]
    fn a_browsed_program_goes_on_to_the_connections() {
        let mut h = window(Vec::new());
        h.act(ADD);
        assert_eq!(h.act("Browse…"), [UiAction::BrowseProgram]);
        assert_eq!(h.act("Browse…"), [], "one dialog at a time");
        let panel = h.window.editor.as_mut().unwrap();
        panel.browsed(None);
        assert_eq!(panel.editor.step, EditorStep::Program);
        panel.browsed(Some(r"D:\games\g.exe".into()));
        assert_eq!(h.places("g.exe").len(), 1);
        h.act("Wi-Fi, up");
        h.act("Save");
        assert_eq!(h.config.rules, [rule(r"D:\games\g.exe", to(2))]);
    }

    #[test]
    fn the_open_panel_does_not_keep_the_window_repainting() {
        let mut h = window(two_rules());
        h.act(EDIT_TWO);
        for _ in 0..60 {
            h.frame(Vec::new());
        }
        assert_eq!(h.repaint_after, Duration::MAX);
    }
}
