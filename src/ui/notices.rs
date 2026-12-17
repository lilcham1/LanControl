//! The messages across the top of the window: which ones are kept and for how
//! long ([`Notices`]), and how they are drawn ([`banner`]).
//!
//! How the app uses it:
//! - `report` a message whenever one arrives, also while the window is hidden,
//!   and show [`toast_text`] as a toast if it says so.
//! - Once per frame, at the end of `App::logic`, call [`Notices::tick`] with
//!   whether the window is visible, and pass the answer to
//!   `request_repaint_after`. `logic` also runs while the window is hidden.
//! - Draw [`banner`]. Give what it returns to [`Notices::dismiss`].

use crate::ui::address::Addresses;
use crate::ui::model::Severity;
use crate::ui::theme::{self, Palette};
use crate::ui::widgets::{focus_ring, follow_focus};
use crate::{log_error, log_info, log_warn};
use eframe::egui::emath::GuiRounding;
use eframe::egui::{
    self, Align, Color32, Frame, Id, Label, Layout, Margin, Painter, Rect, Response, RichText, Role, Sense, Stroke,
    TextStyle, Ui, Vec2, WidgetInfo, pos2, vec2,
};
use std::time::{Duration, Instant};

/// Most notices kept at once.
const MAX_NOTICES: usize = 3;
/// How long an info notice can be read before it goes by itself.
const INFO_TIME: Duration = Duration::from_secs(10);

/// Names one notice for as long as it is in the list, wherever it moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NoticeId(u64);

#[derive(Clone, Debug)]
pub struct Notice {
    id: NoticeId,
    pub text: String,
    pub severity: Severity,
    /// How many times this text was pushed.
    pub count: u32,
    /// For an info: how much longer it stays while the window is visible.
    left: Duration,
    /// The window was visible since this was last pushed, so `left` runs.
    seen: bool,
    /// It came as a toast, and the window was not visible since.
    toasted: bool,
}

impl Notice {
    pub fn id(&self) -> NoticeId {
        self.id
    }
}

/// The current messages, newest first.
#[derive(Clone, Debug, Default)]
pub struct Notices {
    items: Vec<Notice>,
    next_id: u64,
    /// The last tick, if the window was visible then.
    visible_at: Option<Instant>,
}

impl Notices {
    /// Adds a notice at the front. One with the same text is counted up and
    /// moved there instead, and keeps the more serious severity.
    ///
    /// When there are too many, the oldest of the least serious ones goes. That
    /// is the new one itself if all others are more serious, so what went
    /// wrong is never pushed out by what is only good to know.
    ///
    /// Every one is written to the log as well, so none is lost.
    pub fn push(&mut self, text: String, severity: Severity) {
        match severity {
            Severity::Info => log_info!("notice: {text}"),
            Severity::Warning => log_warn!("notice: {text}"),
            Severity::Error => log_error!("notice: {text}"),
        }
        let notice = match self.items.iter().position(|n| n.text == text) {
            Some(i) => {
                let old = self.items.remove(i);
                let severity = if rank(old.severity) > rank(severity) { old.severity } else { severity };
                Notice { severity, count: old.count.saturating_add(1), left: INFO_TIME, seen: false, ..old }
            }
            None => {
                let id = NoticeId(self.next_id);
                self.next_id += 1;
                Notice { id, text, severity, count: 1, left: INFO_TIME, seen: false, toasted: false }
            }
        };
        self.items.insert(0, notice);
        if self.items.len() > MAX_NOTICES {
            // Of several equal ones this finds the first, so search from the
            // oldest.
            let least = (0..self.items.len()).rev().min_by_key(|&i| rank(self.items[i].severity));
            self.items.remove(least.expect("not empty"));
        }
    }

    /// [`push`](Self::push)es a notice. Returns whether it also has to come as
    /// a Windows toast: information always, and an error while the window is
    /// not open, as nobody would see it. The same error gives no second toast
    /// until the window was visible in between.
    pub fn report(&mut self, text: String, severity: Severity, window_open: bool) -> bool {
        self.push(text, severity);
        match severity {
            Severity::Info => true,
            Severity::Warning => false,
            // It is the first one: an error is never the one that goes.
            Severity::Error => !window_open && !std::mem::replace(&mut self.items[0].toasted, true),
        }
    }

    /// Lets time pass: removes the info notices that were readable for
    /// 10 s since they were last pushed. Warnings and errors stay until
    /// dismissed. Returns how long until the next one goes, to schedule one
    /// repaint then; `None` if nothing is waiting to go.
    ///
    /// Only time with a visible window counts, from the first tick that sees
    /// the notice. So a message that arrives while LanControl is in the tray
    /// still has its full time when the window opens. Call this every frame,
    /// after the frame's messages were pushed and after the window was shown
    /// or hidden: the time since the last tick counts if the window was
    /// visible at that one.
    ///
    /// `visible` must be the app's own knowledge, as a window hidden with
    /// `ViewportCommand::Visible(false)` is not "minimized" to egui:
    /// shown, and not `ctx.input(|i| i.viewport().minimized) == Some(true)`.
    #[must_use = "ask for a repaint then, or the notice stays until something else happens"]
    pub fn tick(&mut self, now: Instant, visible: bool) -> Option<Duration> {
        let passed = self.visible_at.map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        self.visible_at = visible.then_some(now);
        for n in &mut self.items {
            if n.seen {
                n.left = n.left.saturating_sub(passed);
            }
            n.seen |= visible;
            n.toasted &= !visible;
        }
        let expires = |n: &Notice| n.severity == Severity::Info;
        self.items.retain(|n| !expires(n) || !n.left.is_zero());
        let next = self.items.iter().filter(|n| expires(n)).map(|n| n.left).min();
        next.filter(|_| visible)
    }

    /// Removes that notice; does nothing if it is gone already.
    pub fn dismiss(&mut self, id: NoticeId) {
        self.items.retain(|n| n.id != id);
    }

    pub fn items(&self) -> &[Notice] {
        &self.items
    }
}

/// What a toast says for a notice: without addresses, as there is no button
/// to show them, and no longer than Windows shows.
pub fn toast_text(text: &str) -> String {
    const LONGEST: usize = 200;
    let text = Addresses::Hidden.in_text(text).split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= LONGEST {
        return text;
    }
    text.chars().take(LONGEST - 1).chain(['…']).collect()
}

/// How serious it is.
fn rank(severity: Severity) -> u8 {
    match severity {
        Severity::Info => 0,
        Severity::Warning => 1,
        Severity::Error => 2,
    }
}

// ---- the banner ----

/// The dismiss button's size, and the height of a notice's first line.
const BUTTON: f32 = 28.0;
const GLYPH: f32 = 16.0;
/// Around the content of a notice, above and below.
const PADDING_Y: i8 = 6;
/// The severity bar's width, and its distance from the notice's edges.
const BAR: f32 = 3.0;
const BAR_INSET: Vec2 = vec2(5.0, 9.0);
/// Between two notices, and between the last one and what follows.
const GAP: f32 = 6.0;
const GAP_BELOW: f32 = 12.0;

/// Draws the notices over the full width, one below the other; nothing if
/// there are none. Returns the one the user dismissed. It names the notice
/// and not its place, so the right one goes even if others arrived or expired
/// in the meantime.
///
/// `text` turns a notice's text into what may be shown, e.g. with addresses
/// masked; everything on screen and for screen readers is made from that.
/// Pass `str::to_string` to show it as it is.
pub fn banner(ui: &mut Ui, notices: &Notices, p: &Palette, text: impl Fn(&str) -> String) -> Option<NoticeId> {
    let items = notices.items();
    if items.is_empty() {
        return None;
    }
    let scope = ui.scope_id();
    let button = |n: &Notice| scope.with(("dismiss", n.id));
    let mut dismissed = None;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = GAP;
        for (i, n) in items.iter().enumerate() {
            if ui.push_id(n.id, |ui| row(ui, n, &text(&n.text), button(n), p)).inner.clicked() {
                dismissed = Some(i);
            }
        }
    });
    ui.add_space(GAP_BELOW - ui.spacing().item_spacing.y);
    let i = dismissed?;
    // Without the mouse the focus moves on to the next notice, instead of back
    // to the start of the window.
    if !ui.input(|input| input.pointer.any_click())
        && let Some(next) = items.get(i + 1).or(items[..i].last())
    {
        ui.memory_mut(|m| m.request_focus(button(next)));
    }
    Some(items[i].id)
}

/// The colour of a severity, and its name for screen readers.
fn look(severity: Severity, p: &Palette) -> (Color32, &'static str) {
    match severity {
        Severity::Info => (p.accent, "Information"),
        Severity::Warning => (p.warn, "Warning"),
        Severity::Error => (p.error, "Error"),
    }
}

/// One notice, reading `text`. Returns its dismiss button, whose id is `id`.
fn row(ui: &mut Ui, n: &Notice, text: &str, id: Id, p: &Palette) -> Response {
    let (color, kind) = look(n.severity, p);
    let wash = |amount| p.card.lerp_to_gamma(color, amount);
    let frame = Frame::new()
        // A card with a hint of the colour; the bar and the sign carry it.
        .fill(wash(0.07))
        .stroke(Stroke::new(1.0, wash(0.25)))
        .corner_radius(theme::CARD_RADIUS)
        .inner_margin(Margin { left: theme::CARD_PADDING + 2, right: PADDING_Y, top: PADDING_Y, bottom: PADDING_Y });
    let shown = frame.show(ui, |ui| {
        ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
            let button = dismiss_button(ui, id, &format!("Dismiss {}: {text}", kind.to_lowercase()), [wash(0.16), wash(0.24)], p);
            if n.count > 1 {
                counter(ui, n.count, color);
            }
            ui.with_layout(Layout::left_to_right(Align::TOP), |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let (rect, glyph) = ui.allocate_exact_size(vec2(GLYPH, BUTTON), Sense::hover());
                paint_severity(ui.painter(), rect, n.severity, color, p.card);
                glyph.widget_info(|| WidgetInfo::labeled(Role::Label, true, kind));
                ui.vertical(|ui| {
                    // The first line is level with the glyph and the button.
                    let pad = (BUTTON - ui.text_style_height(&TextStyle::Body)) / 2.0;
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.add_space(pad);
                    ui.add(Label::new(RichText::new(text).color(p.text)).wrap());
                    ui.add_space(pad);
                });
            });
            button
        })
        .inner
    });
    let edge = shown.response.rect.shrink2(BAR_INSET);
    let bar = Rect::from_min_size(edge.min, vec2(BAR, edge.height())).round_to_pixels(ui.pixels_per_point());
    ui.painter().rect_filled(bar, BAR / 2.0, color);
    shown.inner
}

/// "×3", as high as the button beside it.
fn counter(ui: &mut Ui, count: u32, color: Color32) {
    let font = egui::FontId::new(13.0, theme::semibold());
    let galley = ui.painter().layout_no_wrap(format!("×{count}"), font, color);
    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x, BUTTON), Sense::hover());
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, color);
    let times = format!("Reported {count} times");
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, &times));
    resp.on_hover_text(times);
}

/// A cross without a frame until pointed at, then on the first of `fills`, or
/// on the second while pressed. Screen readers say `label`.
fn dismiss_button(ui: &mut Ui, id: Id, label: &str, fills: [Color32; 2], p: &Palette) -> Response {
    let (_, rect) = ui.allocate_space(Vec2::splat(BUTTON));
    let resp = ui.interact(rect, id, Sense::click());
    if resp.is_pointer_button_down_on() {
        ui.painter().rect_filled(rect, theme::BUTTON_RADIUS, fills[1]);
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, theme::BUTTON_RADIUS, fills[0]);
    }
    let color = if resp.hovered() || resp.has_focus() { p.text } else { p.text_muted };
    cross(ui.painter(), Rect::from_center_size(rect.center(), Vec2::splat(9.0)), Stroke::new(1.25, color));
    focus_ring(ui, &resp, rect.shrink(2.0), p);
    follow_focus(&resp);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.on_hover_text("Dismiss")
}

fn cross(painter: &Painter, r: Rect, stroke: Stroke) {
    painter.line_segment([r.left_top(), r.right_bottom()], stroke);
    painter.line_segment([r.right_top(), r.left_bottom()], stroke);
}

/// A disc with an "i", a "!" or a cross cut out of it, as Windows 11 marks its
/// messages: the sign differs, not only the colour. `mark` is the sign's colour.
fn paint_severity(painter: &Painter, rect: Rect, severity: Severity, color: Color32, mark: Color32) {
    let rect = Rect::from_center_size(rect.center(), Vec2::splat(GLYPH)).round_to_pixels(painter.pixels_per_point());
    let c = rect.center();
    painter.circle_filled(c, GLYPH / 2.0, color);
    // A piece of an upright line 2 wide, from `top` to `bottom`.
    let piece = |top: f32, bottom: f32| {
        let r = Rect::from_min_max(pos2(c.x - 1.0, c.y + top), pos2(c.x + 1.0, c.y + bottom));
        painter.rect_filled(r.round_to_pixels(painter.pixels_per_point()), 0.5, mark);
    };
    match severity {
        Severity::Info => {
            piece(-4.0, -2.0);
            piece(-1.0, 4.0);
        }
        Severity::Warning => {
            piece(-4.0, 1.0);
            piece(2.0, 4.0);
        }
        Severity::Error => cross(painter, Rect::from_center_size(c, Vec2::splat(5.5)), Stroke::new(1.6, mark)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Severity::{Error, Info, Warning};
    use eframe::egui::{Event, Key, PointerButton, Pos2, RawInput, Shape};

    const MS: Duration = Duration::from_millis(1);

    fn notices(items: &[(&str, Severity)]) -> Notices {
        let mut n = Notices::default();
        for (text, severity) in items {
            n.push(text.to_string(), *severity);
        }
        n
    }

    fn texts(n: &Notices) -> Vec<&str> {
        n.items().iter().map(|n| n.text.as_str()).collect()
    }

    // ---- toasts ----

    #[test]
    fn an_error_gets_a_toast_once_while_the_window_is_hidden() {
        let start = Instant::now();
        let mut n = Notices::default();
        assert!(n.report("a".into(), Error, false), "nobody would see it");
        assert!(!n.report("a".into(), Error, false), "the same again");
        assert!(n.report("b".into(), Error, false), "another one");
        let _ = n.tick(start, false);
        assert!(!n.report("a".into(), Error, false), "still hidden");

        // The window was open since: it is news again when it is hidden.
        let _ = n.tick(start, true);
        assert!(!n.report("a".into(), Error, true), "the window shows it");
        assert!(n.report("a".into(), Error, false));
        assert_eq!(n.items()[0].count, 5);
    }

    #[test]
    fn information_always_gets_a_toast_and_a_warning_never() {
        let mut n = Notices::default();
        for open in [true, false] {
            assert!(n.report("i".into(), Info, open));
            assert!(!n.report("w".into(), Warning, open));
        }
    }

    #[test]
    fn a_toast_is_masked_short_and_in_one_line() {
        assert_eq!(toast_text("a 192.168.1.20\n  b"), format!("a {} b", crate::ui::address::MASK));
        let long = toast_text(&"é 2001:db8::7 ".repeat(100));
        assert!(long.chars().count() <= 200 && long.ends_with('…') && !long.contains("2001"), "{long}");
    }

    // ---- which ones are kept ----

    #[test]
    fn newest_first_and_at_most_three() {
        let mut n = notices(&[("a", Info), ("b", Info), ("c", Info), ("d", Info)]);
        assert_eq!(texts(&n), ["d", "c", "b"]);
        for i in 0..1000 {
            n.push(format!("{i}"), [Info, Warning, Error][i % 3]);
            assert!(n.items().len() <= 3);
        }
    }

    #[test]
    fn a_duplicate_moves_to_the_front_and_is_counted() {
        let n = notices(&[("a", Info), ("b", Warning), ("a", Info)]);
        assert_eq!(texts(&n), ["a", "b"]);
        assert_eq!((n.items()[0].count, n.items()[1].count), (2, 1));
    }

    #[test]
    fn a_duplicate_is_never_less_serious_than_before() {
        assert_eq!(notices(&[("a", Error), ("a", Info)]).items()[0].severity, Error);
        assert_eq!(notices(&[("a", Info), ("a", Warning)]).items()[0].severity, Warning);
    }

    #[test]
    fn the_oldest_of_the_least_serious_goes_first() {
        for (before, new, want) in [
            ([("e", Error), ("w", Warning), ("i", Info)], ("new", Info), ["new", "w", "e"]),
            ([("i", Info), ("i2", Info), ("w", Warning)], ("new", Info), ["new", "w", "i2"]),
            ([("w", Warning), ("e", Error), ("w2", Warning)], ("new", Warning), ["new", "w2", "e"]),
            ([("e", Error), ("e2", Error), ("w", Warning)], ("new", Error), ["new", "e2", "e"]),
            ([("e", Error), ("e2", Error), ("e3", Error)], ("new", Error), ["new", "e3", "e2"]),
            // All others are more serious: the new one is not kept.
            ([("e", Error), ("e2", Error), ("e3", Error)], ("new", Warning), ["e3", "e2", "e"]),
            ([("e", Error), ("e2", Error), ("w", Warning)], ("new", Info), ["w", "e2", "e"]),
        ] {
            let mut n = notices(&before);
            n.push(new.0.into(), new.1);
            assert_eq!(texts(&n), want, "{before:?} + {new:?}");
        }
    }

    #[test]
    fn dismissing_names_the_notice_not_its_place() {
        let mut n = notices(&[("a", Info), ("b", Warning)]);
        let b = n.items()[0].id;
        n.push("c".into(), Error);
        n.push("b".into(), Warning);
        n.push("d".into(), Error);
        n.dismiss(b);
        assert_eq!(texts(&n), ["d", "c"]);
        n.dismiss(b);
        assert_eq!(texts(&n), ["d", "c"], "gone already");
        n.push("b".into(), Warning);
        n.dismiss(b);
        assert_eq!(texts(&n), ["b", "d", "c"], "a new notice, not the dismissed one");
    }

    /// The window has room for three only, and the user may be away.
    #[test]
    fn every_notice_is_logged_even_one_that_is_not_kept() {
        crate::logging::defer_begin();
        let mut n = notices(&[("e", Error), ("e2", Error), ("e3", Error)]);
        assert_eq!(crate::logging::deferred_len(), Some(3));
        n.push("w".into(), Warning);
        n.push("e".into(), Error);
        assert_eq!(texts(&n), ["e", "e3", "e2"]);
        let logged = crate::logging::deferred_len();
        crate::logging::defer_end();
        assert_eq!(logged, Some(5));
    }

    // ---- how long ----

    const VISIBLE: bool = true;
    const HIDDEN: bool = false;

    #[test]
    fn info_notices_expire_after_10s_errors_stay() {
        let t = Instant::now();
        let mut n = notices(&[("e", Error), ("w", Warning), ("i", Info)]);
        assert_eq!(n.tick(t, VISIBLE), Some(INFO_TIME));
        assert_eq!(n.tick(t + INFO_TIME - MS, VISIBLE), Some(MS));
        assert_eq!(texts(&n), ["i", "w", "e"]);
        assert_eq!(n.tick(t + INFO_TIME, VISIBLE), None);
        assert_eq!(texts(&n), ["w", "e"]);
        assert_eq!(n.tick(t + 1000 * INFO_TIME, VISIBLE), None);
        assert_eq!(texts(&n), ["w", "e"]);
    }

    /// The app may have slept for long when a notice arrives.
    #[test]
    fn the_time_before_a_notice_does_not_count() {
        let t = Instant::now();
        let mut n = Notices::default();
        assert_eq!(n.tick(t, VISIBLE), None);
        n.push("i".into(), Info);
        assert_eq!(n.tick(t + 10 * INFO_TIME, VISIBLE), Some(INFO_TIME));
        assert_eq!(texts(&n), ["i"]);
    }

    #[test]
    fn the_next_expiry_is_that_of_the_first_to_go() {
        let t = Instant::now();
        let mut n = notices(&[("a", Info)]);
        assert_eq!(n.tick(t, VISIBLE), Some(INFO_TIME));
        n.push("b".into(), Info);
        assert_eq!(n.tick(t + 4000 * MS, VISIBLE), Some(6000 * MS));
        assert_eq!(n.tick(t + 10_000 * MS, VISIBLE), Some(4000 * MS));
        assert_eq!(texts(&n), ["b"]);
        assert_eq!(n.tick(t + 14_000 * MS, VISIBLE), None);
        assert_eq!(texts(&n), [""; 0]);
    }

    #[test]
    fn a_merged_duplicate_starts_its_10s_again() {
        let t = Instant::now();
        let mut n = notices(&[("a", Info)]);
        let _ = n.tick(t, VISIBLE);
        let _ = n.tick(t + 9000 * MS, VISIBLE);
        n.push("a".into(), Info);
        assert_eq!(n.tick(t + 9500 * MS, VISIBLE), Some(INFO_TIME));
        assert_eq!(n.tick(t + 19_000 * MS, VISIBLE), Some(500 * MS));
        assert_eq!(n.items()[0].count, 2);
        assert_eq!(n.tick(t + 19_500 * MS, VISIBLE), None);
        assert!(n.items().is_empty());
    }

    #[test]
    fn a_notice_that_arrives_in_the_tray_waits_for_the_window() {
        let t = Instant::now();
        let mut n = Notices::default();
        assert_eq!(n.tick(t, HIDDEN), None);
        n.push("i".into(), Info);
        assert_eq!(n.tick(t + MS, HIDDEN), None, "no need to wake up for it");
        let days = 300_000 * Duration::from_secs(1);
        assert_eq!(n.tick(t + days, VISIBLE), Some(INFO_TIME));
        assert_eq!(n.tick(t + days + INFO_TIME - MS, VISIBLE), Some(MS));
        assert_eq!(n.tick(t + days + INFO_TIME, VISIBLE), None);
        assert!(n.items().is_empty());
    }

    #[test]
    fn the_time_stops_while_the_window_is_hidden() {
        let t = Instant::now();
        let mut n = notices(&[("i", Info)]);
        let _ = n.tick(t, VISIBLE);
        assert_eq!(n.tick(t + 3000 * MS, HIDDEN), None);
        assert_eq!(n.tick(t + 90_000 * MS, HIDDEN), None);
        assert_eq!(n.tick(t + 95_000 * MS, VISIBLE), Some(7000 * MS));
        assert_eq!(n.tick(t + 102_000 * MS, VISIBLE), None);
        assert!(n.items().is_empty());
    }

    // ---- the banner ----

    /// Draws the banner without a window.
    struct Window {
        ctx: egui::Context,
        width: f32,
        notices: Notices,
        text: fn(&str) -> String,
        tree: Option<egui::accesskit::TreeUpdate>,
        shapes: Vec<(String, Rect)>,
        /// The height the banner took.
        height: f32,
    }

    impl Window {
        fn new(width: f32, items: &[(&str, Severity)]) -> Window {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            theme::apply(&ctx, true);
            theme::apply(&ctx, false);
            let mut w = Window {
                ctx,
                width,
                notices: notices(items),
                text: str::to_string,
                tree: None,
                shapes: Vec::new(),
                height: 0.0,
            };
            w.frame(Vec::new());
            w.frame(Vec::new());
            w
        }

        fn frame(&mut self, events: Vec<Event>) -> Option<NoticeId> {
            let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(self.width, 3000.0)));
            let (mut hit, mut height) = (None, 0.0);
            let out = self.ctx.clone().run_ui(RawInput { screen_rect, events, ..Default::default() }, |ui| {
                let top = ui.cursor().top();
                let p = theme::palette(ui.visuals().dark_mode);
                hit = hit.or(banner(ui, &self.notices, &p, self.text));
                height = ui.cursor().top() - top;
            });
            self.height = height;
            self.tree = out.platform_output.accesskit_update.clone();
            self.shapes = Vec::new();
            for s in &out.shapes {
                if let Shape::Text(t) = &s.shape {
                    self.shapes.push((t.galley.text().to_string(), t.visual_bounding_rect()));
                }
            }
            out.drop_without_applying_deltas();
            hit
        }

        /// The names of all buttons and texts for screen readers, in order.
        fn nodes(&self) -> Vec<(String, Rect)> {
            let nodes = self.tree.iter().flat_map(|t| &t.nodes);
            let named = nodes.filter_map(|(_, n)| {
                let b = n.bounds()?;
                let rect = Rect::from_min_max(pos2(b.x0 as f32, b.y0 as f32), pos2(b.x1 as f32, b.y1 as f32));
                Some((n.label().or(n.value())?.to_string(), rect))
            });
            named.collect()
        }

        fn button(&self, label: &str) -> Rect {
            let found: Vec<Rect> = self.nodes().into_iter().filter(|(l, _)| l == label).map(|(_, r)| r).collect();
            assert_eq!(found.len(), 1, "{label}: {:?}", self.nodes());
            found[0]
        }

        fn focused(&self) -> Option<String> {
            let tree = self.tree.as_ref()?;
            tree.nodes.iter().find(|(id, _)| *id == tree.focus)?.1.label().map(Into::into)
        }

        fn press(&mut self, key: Key) -> Option<NoticeId> {
            let event = |pressed| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Default::default() };
            let hit = self.frame(vec![event(true)]);
            let hit = hit.or(self.frame(vec![event(false)]));
            hit.or(self.frame(Vec::new()))
        }

        fn mouse(&mut self, pos: Pos2, pressed: bool) -> Option<NoticeId> {
            let button = PointerButton::Primary;
            let moved = self.frame(vec![Event::PointerMoved(pos)]);
            moved.or(self.frame(vec![Event::PointerButton { pos, button, pressed, modifiers: Default::default() }]))
        }
    }

    #[test]
    fn no_notices_take_no_space() {
        assert_eq!(Window::new(720.0, &[]).height, 0.0);
    }

    #[test]
    fn the_button_dismisses_its_own_notice() {
        let mut w = Window::new(720.0, &[("a", Info), ("b", Warning), ("c", Error)]);
        let b = w.notices.items()[1].id;
        let pos = w.button("Dismiss warning: b").center();
        assert_eq!(w.mouse(pos, true), None);
        assert_eq!(w.mouse(pos, false), Some(b));
    }

    /// The notice pressed goes, not the one that takes its place under the
    /// pointer before the release.
    #[test]
    fn a_notice_that_arrives_during_the_click_is_not_dismissed() {
        let mut w = Window::new(720.0, &[("a", Info)]);
        let a = w.notices.items()[0].id;
        let pos = w.button("Dismiss information: a").center();
        w.mouse(pos, true);
        w.notices.push("new".into(), Error);
        w.frame(Vec::new());
        assert_eq!(w.button("Dismiss error: new").center(), pos);
        assert_eq!(w.mouse(pos, false), Some(a));
    }

    #[test]
    fn the_button_is_large_enough_and_level_with_the_first_line() {
        let long = "words that wrap over several lines of the window ".repeat(8);
        let mut w = Window::new(520.0, &[(&long, Warning), ("short", Info)]);
        w.frame(Vec::new());
        for (label, text) in [(format!("Dismiss warning: {long}"), long.as_str()), ("Dismiss information: short".into(), "short")] {
            let button = w.button(&label);
            assert!(button.width() >= 28.0 && button.height() >= 28.0, "{button:?}");
            let text = w.shapes.iter().find(|(t, _)| t == text).unwrap().1;
            assert!((text.top()..text.top() + 22.0).contains(&button.center().y), "{text:?} {button:?}");
            assert!(text.right() < button.left(), "{text:?} {button:?}");
        }
    }

    #[test]
    fn long_texts_wrap_inside_the_window_and_are_not_cut() {
        let words = "Not saved: the old settings file could not be backed up. ".repeat(8);
        let path = format!(r"C:\{}", "no-space-to-break-at-".repeat(20));
        for width in [720.0, 520.0] {
            let mut w = Window::new(width, &[(&words, Error), (&path, Error), (&words, Error)]);
            w.notices.items[0].count = u32::MAX;
            w.frame(Vec::new());
            for text in [&words, &path] {
                let (_, rect) = w.shapes.iter().find(|(t, _)| t == text).unwrap();
                assert!(rect.height() > 30.0, "several lines: {rect:?}");
            }
            for (what, r) in w.shapes.iter().cloned().chain(w.nodes()) {
                assert!(r.left() >= 0.0 && r.right() <= width, "{width}: {r:?}: {what}");
            }
        }
    }

    #[test]
    fn only_repeated_notices_show_a_count() {
        let w = Window::new(720.0, &[("a", Info), ("b", Info), ("a", Info), ("a", Info)]);
        let counts: Vec<&str> = w.shapes.iter().map(|(t, _)| t.as_str()).filter(|t| t.starts_with('×')).collect();
        assert_eq!(counts, ["×3"]);
        w.button("Reported 3 times");
    }

    #[test]
    fn screen_readers_hear_the_severity() {
        let w = Window::new(720.0, &[("a", Info), ("b", Warning), ("c", Error)]);
        for kind in ["Information", "Warning", "Error"] {
            w.button(kind);
        }
    }

    #[test]
    fn only_the_filtered_text_gets_out() {
        let mut w = Window::new(720.0, &[("Wi-Fi has 192.168.1.20", Info)]);
        w.text = |t| t.replace("192.168.1.20", "•••");
        w.frame(Vec::new());
        // The button's tooltip too.
        let pos = w.button("Dismiss information: Wi-Fi has •••").center();
        for _ in 0..3 {
            w.frame(vec![Event::PointerMoved(pos)]);
            assert!(w.shapes.iter().any(|(t, _)| t == "Wi-Fi has •••"), "{:?}", w.shapes);
            for (t, _) in w.shapes.iter().cloned().chain(w.nodes()) {
                assert!(!t.contains("192"), "{t}");
            }
        }
    }

    #[test]
    fn the_keyboard_dismisses_and_stays_in_the_list() {
        let mut w = Window::new(720.0, &[("a", Info), ("b", Warning), ("c", Error)]);
        w.press(Key::Tab);
        assert_eq!(w.focused().as_deref(), Some("Dismiss error: c"));
        w.press(Key::Tab);
        assert_eq!(w.focused().as_deref(), Some("Dismiss warning: b"));
        for next in [Some("Dismiss information: a"), Some("Dismiss error: c"), None] {
            let hit = w.press(Key::Enter).expect("dismissed");
            w.notices.dismiss(hit);
            w.frame(Vec::new());
            w.frame(Vec::new());
            assert_eq!(w.focused().as_deref(), next);
        }
        assert!(w.notices.items().is_empty());
    }

    #[test]
    fn a_click_does_not_move_the_focus() {
        let mut w = Window::new(720.0, &[("a", Info), ("b", Info)]);
        let pos = w.button("Dismiss information: b").center();
        w.mouse(pos, true);
        let hit = w.mouse(pos, false).expect("dismissed");
        w.notices.dismiss(hit);
        w.frame(Vec::new());
        w.frame(Vec::new());
        assert_eq!(w.focused(), None);
    }
}
