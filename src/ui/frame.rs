//! What Windows' title bar and borders would do: the window has none, and its
//! header stands in for the title bar.

use crate::ui::theme::{self, Palette};
use eframe::CreationContext;
use eframe::egui::viewport::ResizeDirection;
use eframe::egui::{
    Area, Color32, Context, CursorIcon, Id, Order, Painter, PointerButton, Rect, Response, Sense, Stroke, StrokeKind, Ui,
    Vec2, ViewportCommand, WidgetInfo, accesskit::Role, pos2, vec2,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DwmSetWindowAttribute};

const BUTTON: Vec2 = vec2(36.0, 30.0);
/// From the buttons to the window's right edge.
const RIGHT: f32 = 8.0;
/// What the header has to leave free at the window's right edge.
pub const BUTTONS_WIDTH: f32 = 3.0 * BUTTON.x + RIGHT;

/// How near the window's edge, and corner, it can be taken to resize it.
const EDGE: f32 = 5.0;
const CORNER: f32 = 12.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Button {
    Minimize,
    Maximize,
    Close,
}

/// Removes the thin line that Windows 11 draws around every window. Windows 10
/// has none, and refuses this.
pub(super) fn remove_outline(cc: &CreationContext) {
    let Ok(RawWindowHandle::Win32(window)) = cc.window_handle().map(|h| h.as_raw()) else { return };
    let (none, size) = (DWMWA_COLOR_NONE, size_of::<u32>() as u32);
    // SAFETY: the window is open, and the value is a u32 of that size.
    let _ = unsafe { DwmSetWindowAttribute(HWND(window.hwnd.get() as _), DWMWA_BORDER_COLOR, (&raw const none).cast(), size) };
}

/// Moves the window when `area` is dragged.
pub(super) fn drag_window(area: &Response) {
    if area.drag_started_by(PointerButton::Primary) {
        area.ctx.send_viewport_cmd(ViewportCommand::StartDrag);
    }
}

/// Lets `rect`, with nothing else in it, act as a title bar.
pub(super) fn title_bar(ui: &Ui, rect: Rect) {
    let resp = ui.interact(rect, Id::unique("title bar"), Sense::CLICK | Sense::DRAG);
    if resp.double_clicked() {
        toggle_maximized(ui.ctx());
    } else {
        drag_window(&resp);
    }
}

fn maximized(ctx: &Context) -> bool {
    ctx.input(|i| i.viewport().maximized) == Some(true)
}

fn toggle_maximized(ctx: &Context) {
    ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized(ctx)));
}

/// The window's buttons, centered in a header of `height`, and its edges. They
/// are above all else, so they also work while a panel is open.
pub(super) fn window_frame(ctx: &Context, height: f32, p: &Palette) {
    let window = ctx.content_rect();
    let left = window.right() - BUTTONS_WIDTH;
    for (i, button) in [Button::Minimize, Button::Maximize, Button::Close].into_iter().enumerate() {
        let at = pos2(left + i as f32 * BUTTON.x, window.top() + ((height - BUTTON.y) / 2.0).round());
        let rect = Rect::from_min_size(at, BUTTON);
        on_top(ctx, Id::unique(("window button", i)), rect, |ui| window_button(ui, rect, button, p));
    }
    if maximized(ctx) {
        return;
    }
    for (i, (rect, direction, cursor)) in edges(window).into_iter().enumerate() {
        on_top(ctx, Id::unique(("window edge", i)), rect, |ui| {
            let resp = ui.interact(rect, ui.scope_id().with("edge"), Sense::DRAG).on_hover_cursor(cursor);
            if resp.drag_started_by(PointerButton::Primary) {
                ctx.send_viewport_cmd(ViewportCommand::BeginResize(direction));
            }
        });
    }
}

fn on_top(ctx: &Context, id: Id, rect: Rect, add: impl FnOnce(&mut Ui)) {
    Area::new(id).order(Order::Tooltip).fixed_pos(rect.min).constrain(false).fade_in(false).show(ctx, |ui| {
        ui.allocate_exact_size(rect.size(), Sense::hover());
        add(ui);
    });
}

fn window_button(ui: &mut Ui, rect: Rect, button: Button, p: &Palette) {
    // As in Windows' own title bars, Tab passes them by.
    let resp = ui.interact(rect, ui.scope_id().with("button"), Sense::CLICK);
    let full = maximized(ui.ctx());
    let name = match button {
        Button::Minimize => "Minimize",
        Button::Maximize if full => "Restore",
        Button::Maximize => "Maximize",
        Button::Close => "Close",
    };
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
    let (fill, color) = match (resp.hovered(), button) {
        (false, _) => (Color32::TRANSPARENT, p.text_muted),
        (true, Button::Close) => (Color32::from_rgb(0xE8, 0x11, 0x23), Color32::WHITE),
        (true, _) => (if resp.is_pointer_button_down_on() { p.border } else { p.card_hover }, p.text),
    };
    ui.painter().rect_filled(rect, theme::BUTTON_RADIUS, fill);
    paint(ui.painter(), rect, button, full, color);
    if resp.clicked() {
        match button {
            Button::Minimize => ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true)),
            Button::Maximize => toggle_maximized(ui.ctx()),
            Button::Close => ui.ctx().send_viewport_cmd(ViewportCommand::Close),
        }
    }
}

fn paint(painter: &Painter, rect: Rect, button: Button, full: bool, color: Color32) {
    let stroke = Stroke::new(1.2, color);
    let sign = Rect::from_center_size(rect.center(), Vec2::splat(10.0));
    match button {
        Button::Minimize => drop(painter.hline(sign.x_range(), sign.center().y, stroke)),
        Button::Maximize if full => {
            let front = Rect::from_min_max(sign.left_top() + vec2(0.0, 2.5), sign.right_bottom() - vec2(2.5, 0.0));
            painter.rect_stroke(front, 1.5, stroke, StrokeKind::Middle);
            painter.line(vec![sign.left_top() + vec2(2.5, 0.0), sign.right_top(), sign.right_bottom() - vec2(0.0, 2.5)], stroke);
        }
        Button::Maximize => drop(painter.rect_stroke(sign, 2.0, stroke, StrokeKind::Middle)),
        Button::Close => {
            painter.line_segment([sign.left_top(), sign.right_bottom()], stroke);
            painter.line_segment([sign.right_top(), sign.left_bottom()], stroke);
        }
    }
}

/// Where the window can be taken to resize it. The corners come last, so they
/// are above the edges.
fn edges(w: Rect) -> [(Rect, ResizeDirection, CursorIcon); 8] {
    use CursorIcon as C;
    use ResizeDirection as D;
    let corner = |x: f32, y: f32| Rect::from_min_size(pos2(x, y), Vec2::splat(CORNER));
    let (right, bottom) = (w.right() - CORNER, w.bottom() - CORNER);
    [
        (w.with_max_y(w.top() + EDGE), D::North, C::ResizeNorth),
        (w.with_min_y(w.bottom() - EDGE), D::South, C::ResizeSouth),
        (w.with_max_x(w.left() + EDGE), D::West, C::ResizeWest),
        (w.with_min_x(w.right() - EDGE), D::East, C::ResizeEast),
        (corner(w.left(), w.top()), D::NorthWest, C::ResizeNorthWest),
        (corner(right, w.top()), D::NorthEast, C::ResizeNorthEast),
        (corner(w.left(), bottom), D::SouthWest, C::ResizeSouthWest),
        (corner(right, bottom), D::SouthEast, C::ResizeSouthEast),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::harness::{Harness, link, two_rules};
    use crate::ui::views::WINDOW_SIZE;
    use eframe::egui::{Event, Modifiers, Pos2};

    fn window() -> Harness {
        Harness::new(WINDOW_SIZE, vec![link(1, "Wi-Fi", true)], two_rules())
    }

    fn press(h: &mut Harness, pos: Pos2, pressed: bool) {
        h.frame(vec![
            Event::PointerMoved(pos),
            Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE },
        ]);
    }

    /// Clicks at `pos`, and returns what the window was told to do.
    fn click(h: &mut Harness, pos: Pos2) -> Vec<ViewportCommand> {
        h.frame(Vec::new());
        h.frame(vec![Event::PointerMoved(pos)]);
        h.commands.clear();
        press(h, pos, true);
        press(h, pos, false);
        std::mem::take(&mut h.commands)
    }

    fn center(h: &mut Harness, name: &str) -> Pos2 {
        h.nodes().into_iter().find(|(n, _)| n == name).expect(name).1.center()
    }

    #[test]
    fn the_buttons_work_also_while_a_panel_is_open() {
        for panel in [false, true] {
            let mut h = window();
            if panel {
                h.window.edit_rule(0, &h.config.rules);
            }
            for (name, command) in [
                ("Minimize", ViewportCommand::Minimized(true)),
                ("Maximize", ViewportCommand::Maximized(true)),
                ("Close", ViewportCommand::Close),
            ] {
                let at = center(&mut h, name);
                assert_eq!(click(&mut h, at), [command], "{name}, panel: {panel}");
            }
        }
    }

    #[test]
    fn the_header_moves_the_window_and_the_edges_resize_it() {
        let [w, height] = WINDOW_SIZE;
        for (from, command) in [
            (pos2(w / 2.0, 24.0), ViewportCommand::StartDrag),
            (pos2(w / 2.0, 1.0), ViewportCommand::BeginResize(ResizeDirection::North)),
            (pos2(w - 1.0, height / 2.0), ViewportCommand::BeginResize(ResizeDirection::East)),
            (pos2(w - 2.0, height - 2.0), ViewportCommand::BeginResize(ResizeDirection::SouthEast)),
        ] {
            let mut h = window();
            h.frame(Vec::new());
            h.frame(vec![Event::PointerMoved(from)]);
            h.commands.clear();
            press(&mut h, from, true);
            h.frame(vec![Event::PointerMoved(from + vec2(12.0, 12.0))]);
            assert_eq!(h.commands, [command], "{from}");
        }
    }

    /// Where people take a title bar: on the name, and the logo beside it.
    #[test]
    fn the_name_and_logo_in_the_header_move_the_window_too() {
        let mut h = window();
        h.frame(Vec::new());
        let name = center(&mut h, "LanControl");
        let logo = pos2(name.x - 60.0, name.y);
        for from in [name, logo, name + vec2(-20.0, 0.0)] {
            let mut h = window();
            h.frame(Vec::new());
            h.frame(vec![Event::PointerMoved(from)]);
            h.commands.clear();
            press(&mut h, from, true);
            h.frame(vec![Event::PointerMoved(from + vec2(12.0, 12.0))]);
            assert_eq!(h.commands, [ViewportCommand::StartDrag], "{from}");
        }
    }

    #[test]
    fn a_double_click_on_the_header_maximizes() {
        let mut h = window();
        let at = pos2(WINDOW_SIZE[0] / 2.0, 24.0);
        assert_eq!(click(&mut h, at), []);
        press(&mut h, at, true);
        press(&mut h, at, false);
        assert_eq!(h.commands, [ViewportCommand::Maximized(true)]);
    }
}
