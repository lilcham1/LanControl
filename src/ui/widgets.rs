//! Controls and building blocks that several parts of the window share.

use crate::ui::icons::{Glyph, paint_glyph};
use crate::ui::theme::{self, Palette};
use eframe::egui::epaint::RoundedRect;
use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{
    self, Button, Color32, CornerRadius, Event, FontId, Frame, Galley, Id, Key, Layout, Margin, Modifiers, Painter, Pos2,
    Rect, Response, RichText, Role, Sense, Shape, Stroke, StrokeKind, TextStyle, TextureHandle, Ui, UiBuilder, Vec2,
    WidgetInfo, pos2, style::ScrollAnimation, vec2,
};
use std::sync::Arc;

pub(super) fn card(p: &Palette) -> Frame {
    Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(theme::CARD_RADIUS)
        .inner_margin(Margin::symmetric(theme::CARD_PADDING, 4))
}

pub(super) fn name_text(text: impl Into<String>) -> RichText {
    RichText::new(text).family(theme::semibold())
}

/// Lays out `add` in exactly `rect`.
pub(super) fn in_rect(ui: &mut Ui, rect: Rect, layout: Layout, add: impl FnOnce(&mut Ui)) {
    ui.scope_builder(UiBuilder::new().max_rect(rect).layout(layout), add);
}

/// `text` in one line, cut to `width`.
pub(super) fn elided(ui: &Ui, text: &str, font: FontId, color: Color32, width: f32) -> Arc<Galley> {
    let mut job = LayoutJob::simple_singleline(text.into(), font, color);
    job.wrap = TextWrapping::truncate_at_width(width.max(0.0));
    ui.painter().layout_job(job)
}

/// A program's own icon, or the one for programs without.
pub(super) fn program_icon(painter: &Painter, rect: Rect, icon: Option<TextureHandle>, p: &Palette) {
    match icon {
        Some(texture) => {
            let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
            painter.image(texture.id(), rect, uv, Color32::WHITE);
        }
        None => paint_glyph(painter, rect.shrink(2.0), Glyph::Program, p.text_muted),
    }
}

/// The dashes of a rectangle with round corners.
pub(super) fn dashed_outline(rect: Rect, radius: u8, stroke: Stroke) -> Vec<Shape> {
    let mut path = Vec::new();
    egui::epaint::tessellator::path::rounded_rectangle(&mut path, RoundedRect::new(rect, CornerRadius::same(radius)));
    path.extend(path.first().copied());
    Shape::dashed_line(&path, stroke, 3.0, 3.0)
}

/// A small label on a faint fill of its own colour.
pub(super) fn badge_label(ui: &mut Ui, text: &str, color: Color32, p: &Palette) -> Response {
    let font = TextStyle::Small.resolve(ui.style());
    let galley = ui.painter().layout_no_wrap(text.into(), font, color);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + vec2(14.0, 4.0), Sense::hover());
    ui.painter().rect_filled(rect, theme::BUTTON_RADIUS, theme::tint(color, p.card));
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, color);
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, text));
    resp
}

/// The main action of a place: filled with the accent colour.
pub(super) fn primary_button(ui: &mut Ui, text: &str, p: &Palette) -> Response {
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        for (v, fill) in
            [(&mut w.inactive, p.accent), (&mut w.hovered, p.accent_hover()), (&mut w.active, p.accent_pressed())]
        {
            v.weak_bg_fill = fill;
            v.bg_stroke = Stroke::new(1.0, fill);
            v.fg_stroke.color = p.on_accent();
        }
        let resp = ui.add(Button::new(name_text(text)));
        follow_focus(&resp);
        focus_ring(ui, &resp, resp.rect.expand(2.0), p);
        resp
    })
    .inner
}

/// A button that is plain text until pointed at or focused.
pub(super) fn quiet_button(ui: &mut Ui, text: &str, p: &Palette) -> Response {
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        v.widgets.inactive.fg_stroke.color = p.text_muted;
        ui.spacing_mut().button_padding.x = 10.0;
        ui.add(Button::new(text).frame_when_inactive(false))
    })
    .inner
}

/// What an [`icon_button`] shows and says.
pub(super) struct IconButton<'a> {
    pub glyph: Glyph,
    /// Shows on hover.
    pub tip: &'a str,
    /// What screen readers say.
    pub label: &'a str,
    /// The icon's colour when pointed at or focused.
    pub hover: Color32,
}

/// An icon without a frame until pointed at or focused, filling `rect`.
pub(super) fn icon_button(ui: &mut Ui, id: Id, rect: Rect, button: &IconButton, p: &Palette) -> Response {
    let &IconButton { glyph, tip, label, hover } = button;
    let resp = ui.interact(rect, id, Sense::click());
    let color = if resp.hovered() || resp.has_focus() { hover } else { p.text_muted };
    if resp.is_pointer_button_down_on() {
        ui.painter().rect_filled(rect, theme::BUTTON_RADIUS, p.border);
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, theme::BUTTON_RADIUS, p.card_hover);
    }
    paint_glyph(ui.painter(), Rect::from_center_size(rect.center(), Vec2::splat(16.0)), glyph, color);
    focus_ring(ui, &resp, rect.shrink(2.0), p);
    follow_focus(&resp);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.on_hover_text(tip)
}

/// A Windows-style on/off switch with its label; both can be clicked.
pub(super) fn switch(ui: &mut Ui, on: &mut bool, label: &str, p: &Palette) -> Response {
    const TRACK: Vec2 = vec2(38.0, 20.0);
    const GAP: f32 = 10.0;
    let font = TextStyle::Body.resolve(ui.style());
    let galley = ui.painter().layout_no_wrap(label.into(), font, p.text);
    let (rect, mut resp) = ui.allocate_exact_size(vec2(TRACK.x + GAP + galley.size().x, 28.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let track = Rect::from_center_size(pos2(rect.left() + TRACK.x / 2.0, rect.center().y), TRACK);
    let (off_fill, on_fill, knob_radius) = if resp.is_pointer_button_down_on() {
        (p.border, p.accent_pressed(), 7.0)
    } else if resp.hovered() {
        (p.card_hover, p.accent_hover(), 6.5)
    } else {
        (p.card, p.accent, 5.5)
    };
    let painter = ui.painter();
    painter.rect(
        track,
        TRACK.y / 2.0,
        off_fill.lerp_to_gamma(on_fill, t),
        Stroke::new(1.0, p.outline().lerp_to_gamma(p.accent, t)),
        StrokeKind::Inside,
    );
    let knob = Pos2::new(egui::lerp(track.left() + 10.0..=track.right() - 10.0, t), track.center().y);
    painter.circle_filled(knob, knob_radius, p.text_muted.lerp_to_gamma(p.on_accent(), t));
    painter.galley(pos2(track.right() + GAP, rect.center().y - galley.size().y / 2.0), galley, p.text);
    focus_ring(ui, &resp, track.expand(3.0), p);
    let value = *on;
    resp.widget_info(|| WidgetInfo::selected(Role::Switch, true, value, label));
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// Whether `key` went down now with exactly `modifiers` held. Holding it
/// longer does not count again.
pub(super) fn key_pressed(ui: &Ui, modifiers: Modifiers, key: Key) -> bool {
    ui.input(|i| {
        i.events.iter().any(|e| {
            matches!(e, Event::Key { key: k, pressed: true, repeat: false, modifiers: m, .. }
                if *k == key && m.matches_exact(modifiers))
        })
    })
}

fn followed() -> Id {
    Id::unique("focus followed")
}

/// Scrolls a control into view when it gets the keyboard focus: by Tab, an
/// arrow key or the program. (egui does not, and its `gained_focus` is false
/// after an arrow key.) Only for controls in a scroll area.
pub(super) fn follow_focus(resp: &Response) {
    if resp.has_focus() && resp.ctx.data(|d| d.get_temp(followed())) != Some(Some(resp.id)) {
        // At once: a second key during an animation would aim at a moving page.
        resp.scroll_to_me_animation(None, ScrollAnimation::none());
    }
}

/// Remembers where the focus is. Call it once, at the end of a frame.
pub(super) fn note_focus(ctx: &egui::Context) {
    let focus = ctx.memory(|m| m.focused());
    ctx.data_mut(|d| d.insert_temp(followed(), focus));
}

/// The outline of a control that has the keyboard focus.
pub(super) fn focus_ring(ui: &Ui, resp: &Response, rect: Rect, p: &Palette) {
    if resp.has_focus() {
        ui.painter().rect_stroke(
            rect,
            f32::from(theme::BUTTON_RADIUS) + 2.0,
            Stroke::new(1.5, p.accent),
            StrokeKind::Outside,
        );
    }
}
