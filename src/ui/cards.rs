//! The connection cards: one per network adapter, with its live speed.

use crate::links::{Link, LinkKind, Throughput};
use crate::ui::address::{self, Addresses};
use crate::ui::icons::{glyph_for, paint_glyph};
use crate::ui::model;
use crate::ui::theme::{self, Palette};
use crate::ui::views::{UiAction, ViewState};
use crate::ui::widgets::{badge_label, card, follow_focus, in_rect, name_text};
use eframe::egui::text::{LayoutJob, TextFormat};
use eframe::egui::{
    self, Align, Button, CollapsingHeader, Color32, Galley, Label, Layout, Mesh, Painter, Pos2, Rect, Response, RichText, Role,
    Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2, WidgetInfo, pos2, vec2,
};
use std::sync::Arc;

/// Cards are at least this wide and share what is left of a row equally.
const CARD_MIN_WIDTH: f32 = 220.0;
const CARD_GAP: f32 = 10.0;
/// Space above and below a connection card's content.
const CARD_PADDING_Y: f32 = 12.0;
const GLYPH_SIZE: f32 = 22.0;
const SPARKLINE_HEIGHT: f32 = 36.0;
/// The lines of a connection card: their heights, and the gap below each.
const NAME_LINE: (f32, f32) = (24.0, 4.0);
const ADDRESS_LINE: (f32, f32) = (20.0, 8.0);
const SPEED_LINE: (f32, f32) = (20.0, 6.0);
const CARD_HEIGHT: f32 = 2.0 * CARD_PADDING_Y
    + NAME_LINE.0
    + NAME_LINE.1
    + ADDRESS_LINE.0
    + ADDRESS_LINE.1
    + SPEED_LINE.0
    + SPEED_LINE.1
    + SPARKLINE_HEIGHT;

/// Cards per row for `n` cards: as few rows as the minimum width allows, and
/// then no more columns than those rows need (4 cards are 2 + 2, not 3 + 1).
fn card_columns(width: f32, n: usize) -> usize {
    let fit = (((width + CARD_GAP) / (CARD_MIN_WIDTH + CARD_GAP)) as usize).max(1);
    let rows = n.div_ceil(fit).max(1);
    n.div_ceil(rows).max(1)
}

/// The places of `n` cards on a grid as wide as `area`, from its top down.
fn card_rects(area: Rect, n: usize) -> Vec<Rect> {
    let columns = card_columns(area.width(), n);
    let pitch = (area.width() + CARD_GAP) / columns as f32;
    (0..n)
        .map(|i| {
            let (row, column) = ((i / columns) as f32, (i % columns) as f32);
            // Whole points, so that all borders are equally sharp.
            let (left, right) = ((column * pitch).round(), ((column + 1.0) * pitch).round() - CARD_GAP);
            let top = area.top() + row * (CARD_HEIGHT + CARD_GAP);
            Rect::from_min_max(pos2(area.left() + left, top), pos2(area.left() + right, top + CARD_HEIGHT))
        })
        .collect()
}

pub(super) fn connections(ui: &mut Ui, s: &ViewState, addresses: Addresses, p: &Palette, out: &mut Vec<UiAction>) {
    let (shown, other) = model::partition_links(s.links, s.config);
    if shown.is_empty() {
        let text = if other.is_empty() { "Looking for network connections…" } else { "No network connection" };
        card(p).show(ui, |ui| {
            let size = vec2(ui.available_width(), 36.0);
            ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
                ui.set_min_size(size);
                ui.label(RichText::new(text).color(p.text_muted));
            });
        });
    } else {
        let rects = card_rects(ui.available_rect_before_wrap(), shown.len());
        let all = rects.iter().fold(Rect::NOTHING, |a, r| a.union(*r));
        // The cards are drawn in place: a scope would move the cursor back up.
        ui.allocate_rect(all, Sense::hover());
        for (l, rect) in shown.into_iter().zip(rects) {
            let color = s.hues.color(&l.id, ui.visuals().dark_mode);
            let mut cell = ui.new_child(UiBuilder::new().id_salt(&l.id.0).max_rect(rect));
            out.extend(connection_card(&mut cell, l, s, addresses, color, p));
        }
    }
    if !other.is_empty() {
        let title = RichText::new(format!("Other adapters ({})", other.len())).color(p.text_muted);
        let muted = p.text_muted;
        let icon = move |ui: &mut Ui, openness: f32, r: &Response| chevron(ui.painter(), r.rect.center(), openness, muted);
        ui.scope(|ui| {
            // Framed only when pointed at, like the other quiet buttons.
            ui.visuals_mut().collapsing_header_frame = true;
            let rest = &mut ui.visuals_mut().widgets.inactive;
            (rest.weak_bg_fill, rest.bg_stroke) = (Color32::TRANSPARENT, Stroke::NONE);
            let list = CollapsingHeader::new(title).id_salt("other adapters").icon(icon).show_unindented(ui, |ui| {
                for l in other {
                    let text = format!("{}  ·  {}", l.name, addresses.of(l));
                    ui.add(Label::new(RichText::new(text).color(p.text_muted)).truncate());
                }
            });
            follow_focus(&list.header_response);
        });
    }
}

/// Points right when closed, down when open.
fn chevron(painter: &Painter, center: Pos2, openness: f32, color: Color32) {
    let turn = egui::emath::Rot2::from_angle(openness * std::f32::consts::FRAC_PI_2);
    let points = [vec2(-2.0, -4.0), vec2(2.0, 0.0), vec2(-2.0, 4.0)].map(|v| center + turn * v);
    painter.line(points.to_vec(), Stroke::new(1.5, color));
}

/// Fills `ui`'s rectangle with the card of one connection. `color` is its
/// own colour; a connection that cannot be used now is drawn grey.
fn connection_card(
    ui: &mut Ui,
    link: &Link,
    s: &ViewState,
    addresses: Addresses,
    color: Color32,
    pal: &Palette,
) -> Option<UiAction> {
    let mut action = None;
    let history = s.history.series(&link.id);
    let rect = ui.max_rect();
    let fill = if ui.rect_contains_pointer(rect) { pal.card_hover } else { pal.card };
    ui.painter().rect(rect, theme::CARD_RADIUS, fill, Stroke::new(1.0, pal.border), StrokeKind::Inside);
    let (color, text) = if link.usable() { (color, pal.text) } else { (pal.text_muted, pal.text_muted) };

    let inner = rect.shrink2(vec2(f32::from(theme::CARD_PADDING), CARD_PADDING_Y));
    let mut top = inner.top();
    let mut line = |(height, gap): (f32, f32)| {
        let r = Rect::from_min_size(pos2(inner.left(), top), vec2(inner.width(), height));
        top += height + gap;
        r
    };

    in_rect(ui, line(NAME_LINE), Layout::left_to_right(Align::Center), |ui| {
        let (glyph, _) = ui.allocate_exact_size(Vec2::splat(GLYPH_SIZE), Sense::hover());
        link_glyph(ui.painter(), glyph, link.kind, color);
        ui.add(Label::new(name_text(&link.name).size(15.0).color(text)).truncate());
    });
    in_rect(ui, line(ADDRESS_LINE), Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (state, state_color) = if link.usable() {
            ("Up", pal.ok)
        } else if link.up {
            ("No internet", pal.text_muted)
        } else {
            ("Down", pal.text_muted)
        };
        badge_label(ui, state, state_color, pal);
        action = default_control(ui, link, s, pal);
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            // The badge already says that it is down.
            let address = if link.up { addresses.of(link) } else { "No address".into() };
            address_label(ui, &address, pal);
        });
    });
    speeds(ui, line(SPEED_LINE), s.throughput.get(&link.id), text, pal);

    let graph = line((SPARKLINE_HEIGHT, 0.0));
    sparkline(ui.painter(), graph, &history, color);
    let peak = history.iter().copied().max().unwrap_or(0);
    ui.interact(graph, ui.scope_id().with("graph"), Sense::hover())
        .on_hover_text(format!("Download in the last {} seconds, up to {} Mbps", model::HISTORY, model::fmt_mbps(peak)));
    action
}

const MAKE_DEFAULT: &str = "Make default";
const IS_DEFAULT: &str = "Every program without a rule uses this connection.";
const LET_WINDOWS: &str = "You chose this connection for every program without a rule. Click to let Windows choose again.";

/// Says that `link` is the default connection, or makes it that.
fn default_control(ui: &mut Ui, link: &Link, s: &ViewState, p: &Palette) -> Option<UiAction> {
    let chosen = s.config.main_link.as_ref() == Some(&link.id);
    if link.is_default && !chosen {
        badge_label(ui, "Default", p.accent, p).on_hover_text(IS_DEFAULT);
        return None;
    }
    if !link.usable() {
        return None;
    }
    let small = |text: &str, color| Button::new(RichText::new(text).small().color(color)).small();
    if link.is_default {
        let resp = ui.add(small("Default  ×", p.accent).fill(theme::tint(p.accent, p.card))).on_hover_text(LET_WINDOWS);
        resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Let Windows choose the default connection"));
        follow_focus(&resp);
        return resp.clicked().then_some(UiAction::ClearMainLink);
    }
    let phone = if crate::usage::is_phone(link) { " This uses your phone's data." } else { "" };
    let hint = format!("Use {} for every program without a rule, also those that run now.{phone}", link.name);
    let resp = ui.add(small(MAKE_DEFAULT, p.text_muted)).on_hover_text(hint);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("Make {} the default connection", link.name)));
    follow_focus(&resp);
    let index = s.links.iter().position(|l| l.id == link.id)?;
    resp.clicked().then_some(UiAction::SetMainLink(index))
}

/// An address as [`Addresses::of`] gives it.
fn address_label(ui: &mut Ui, address: &str, p: &Palette) {
    let resp = ui.add(Label::new(RichText::new(address).small().color(p.text_muted)).truncate());
    if address == address::MASK {
        resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, "Address hidden"));
    }
}

/// The icon of a connection's type, in its colour.
fn link_glyph(painter: &Painter, rect: Rect, kind: LinkKind, color: Color32) {
    paint_glyph(painter, rect, glyph_for(kind), color);
}

/// Between an arrow and its number, and between the two pairs.
const ARROW_GAP: f32 = 4.0;
const PAIR_GAP: f32 = 22.0;
/// How far a long number may push its arrow into the space on its left.
const OVERHANG: f32 = 10.0;

/// "↓ 41.4   ↑ 2.8 Mbps", or dashes without a measurement. Each arrow stands
/// by its number, and the numbers end at fixed places up to 9999.9.
fn speeds(ui: &mut Ui, rect: Rect, tp: Option<&Throughput>, color: Color32, p: &Palette) {
    let text = |bps: fn(&Throughput) -> u64| tp.map_or("–".to_string(), |t| model::fmt_mbps(bps(t)));
    let (down, up) = (text(|t| t.down_bps), text(|t| t.up_bps));
    let painter = ui.painter();
    let muted = |text: &str, size| painter.layout_no_wrap(text.into(), egui::FontId::proportional(size), p.text_muted);
    let put = |galley: Arc<Galley>, left: f32| {
        painter.galley(pos2(left, rect.center().y - galley.size().y / 2.0), galley, color);
    };
    let room = tabular(painter, "999.9", color).size().x;
    let mut left = rect.left();
    for (arrow, bps) in [("↓", &down), ("↑", &up)] {
        let arrow = muted(arrow, 14.0);
        let number = tabular(painter, bps, color);
        let (arrow_width, width) = (arrow.size().x + ARROW_GAP, number.size().x);
        let right = left + arrow_width + room.max(width - OVERHANG);
        put(arrow, right - width - arrow_width);
        put(number, right - width);
        left = right + PAIR_GAP;
    }
    put(muted("Mbps", 12.0), left - PAIR_GAP + 6.0);
    let label = match tp {
        Some(_) => format!("Download {down}, upload {up} Mbps"),
        None => "Speed unknown".into(),
    };
    ui.interact(rect, ui.scope_id().with("speeds"), Sense::hover())
        .widget_info(|| WidgetInfo::labeled(Role::Label, true, &label));
}

/// `text` with all digits equally wide. Segoe UI's "1" is narrower than the
/// rest, which would make a changing number wobble.
fn tabular(painter: &Painter, text: &str, color: Color32) -> Arc<Galley> {
    let font = egui::FontId::new(14.0, theme::semibold());
    let width = |c: char| {
        let galley = painter.layout_no_wrap(c.into(), font.clone(), color);
        galley.rows.iter().flat_map(|r| &r.glyphs).map(|g| g.advance_width).sum::<f32>()
    };
    let digit = width('0');
    let mut job = LayoutJob::default();
    for c in text.chars() {
        let pad = if c.is_ascii_digit() { (digit - width(c)).max(0.0) } else { 0.0 };
        job.append(c.encode_utf8(&mut [0; 4]), pad, TextFormat::simple(font.clone(), color));
    }
    painter.layout_job(job)
}

/// A filled line of the last [`model::HISTORY`] seconds, newest at the right
/// edge, scaled by [`model::sparkline_max`].
fn sparkline(painter: &Painter, rect: Rect, series: &[u64], color: Color32) {
    painter.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, color.gamma_multiply(0.3)));
    if series.len() < 2 {
        return;
    }
    let max = model::sparkline_max(series) as f32;
    let step = rect.width() / (model::HISTORY - 1) as f32;
    let mut fill = Mesh::default();
    let mut points = Vec::with_capacity(series.len());
    for (i, v) in (0u32..).zip(series) {
        let level = *v as f32 / max;
        let x = rect.right() - (series.len() as u32 - 1 - i) as f32 * step;
        let y = egui::lerp(rect.bottom() - 1.0..=rect.top() + 1.0, level);
        points.push(pos2(x, y));
        fill.colored_vertex(pos2(x, y), color.gamma_multiply(0.06 + 0.3 * level));
        fill.colored_vertex(pos2(x, rect.bottom()), color.gamma_multiply(0.06));
        if i > 0 {
            let n = 2 * i;
            fill.add_triangle(n - 2, n - 1, n);
            fill.add_triangle(n - 1, n, n + 1);
        }
    }
    painter.add(fill);
    painter.line(points, Stroke::new(1.5, color));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Target;
    use crate::links::LinkId;
    use crate::ui::harness::{Harness, link, rule};
    use crate::ui::views::{WINDOW_MIN_SIZE, WINDOW_SIZE};
    use eframe::egui::{Event, RawInput, Shape};
    use std::time::Duration;

    #[test]
    fn cards_fill_the_width_in_as_few_rows_as_fit() {
        // At the default and the smallest window size.
        let (wide, narrow) = (720.0, 520.0);
        for (width, n, columns) in [
            (wide, 1, 1),
            (wide, 2, 2),
            (wide, 3, 3),
            (wide, 4, 2), // two full rows, not three and a straggler
            (wide, 5, 3),
            (wide, 9, 3),
            (narrow, 3, 2),
            (narrow, 8, 2),
            (100.0, 3, 1),
        ] {
            assert_eq!(card_columns(width, n), columns, "{n} cards in {width}");
        }
        for width in [520.0, 720.0, 721.0, 1000.0] {
            for n in 1..=12 {
                let area = Rect::from_min_size(pos2(20.0, 50.0), vec2(width, 0.0));
                let rects = card_rects(area, n);
                assert_eq!(rects.len(), n);
                assert_eq!(rects[0].min, area.min);
                assert_eq!(rects[card_columns(width, n) - 1].right(), area.right(), "{n} in {width}");
                for (i, a) in rects.iter().enumerate() {
                    assert!(a.width() >= CARD_MIN_WIDTH && area.x_range().contains(a.right()), "{a:?}");
                    assert!(rects[..i].iter().all(|b| !a.intersects(*b)), "{n} in {width}");
                }
            }
        }
    }

    /// Ten adapters, of which 1 to 6 are up; a rule uses number 7.
    fn many() -> Harness {
        let links = (1..=10).map(|n| link(n, &format!("Adapter {n}"), n <= 6)).collect();
        Harness::new([WINDOW_MIN_SIZE[0], 2000.0], links, vec![rule("a.exe", Target::Link(LinkId("{7}".into())))])
    }

    #[test]
    fn many_adapters_wrap_on_a_grid_and_unused_down_ones_collapse() {
        let mut h = many();
        let arrows = h.places("↓");
        assert_eq!(arrows.len(), 7, "a card each");
        let distinct = |f: fn(&Rect) -> f32| {
            arrows.iter().map(|r| f(r).round() as i32).collect::<std::collections::HashSet<_>>().len()
        };
        assert_eq!((distinct(Rect::left), distinct(Rect::top)), (2, 4));
        assert_eq!(h.places("Other adapters (3)").len(), 1);
        assert!(h.places("Adapter 8").is_empty());
        h.click("Other adapters (3)", 0);
        for _ in 0..30 {
            h.frame(Vec::new());
        }
        for n in 8..=10 {
            assert_eq!(h.places(&format!("Adapter {n}  ·  Not connected")).len(), 1);
        }
    }

    #[test]
    fn what_follows_the_cards_starts_below_them() {
        let mut h = many();
        let last = h.places("Mbps").iter().map(|r| r.bottom()).fold(0.0, f32::max);
        let cards_end = last + SPARKLINE_HEIGHT + CARD_PADDING_Y;
        let other = h.places("Other adapters (3)")[0];
        assert!(other.top() > cards_end, "{other:?}, cards end at {cards_end}");
        assert!(h.places("APPS")[0].top() > other.bottom());
    }

    #[test]
    fn a_down_connection_that_a_rule_uses_gets_a_card() {
        let rules = vec![rule("a.exe", Target::Link(LinkId("{2}".into())))];
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Ethernet", true), link(2, "Wi-Fi", false)], rules);
        let count = |h: &mut Harness, t: &str| h.places(t).len();
        assert_eq!(count(&mut h, "Wi-Fi"), 2, "on its card and in the rule");
        assert_eq!((count(&mut h, "Up"), count(&mut h, "Down"), count(&mut h, "Default")), (1, 1, 1));
        assert_eq!(count(&mut h, "Other adapters (1)"), 0);
        h.config.rules.clear();
        assert_eq!((count(&mut h, "Wi-Fi"), count(&mut h, "Down")), (0, 0));
        assert_eq!(count(&mut h, "Other adapters (1)"), 1);
    }

    #[test]
    fn a_card_makes_its_connection_the_default_and_gives_the_choice_back() {
        let down = Link { is_default: false, ..link(3, "Cable", false) };
        for size in [WINDOW_SIZE, WINDOW_MIN_SIZE] {
            let mut h = Harness::new(size, vec![link(1, "Ethernet", true), link(2, "iPhone", true), down.clone()], Vec::new());
            assert_eq!((h.places("Default").len(), h.places(MAKE_DEFAULT).len()), (1, 1), "none for one that is down");
            let at = h.places(MAKE_DEFAULT)[0].center();
            assert_eq!(h.click_at(at), [UiAction::SetMainLink(1)]);
            h.react(vec![UiAction::SetMainLink(1)]);
            (h.links[0].is_default, h.links[1].is_default) = (false, true);
            assert_eq!((h.places("Default").len(), h.places(MAKE_DEFAULT).len()), (0, 1));
            let at = h.places("Default  ×")[0].center();
            assert_eq!(h.click_at(at), [UiAction::ClearMainLink]);
            h.react(vec![UiAction::ClearMainLink]);
            assert_eq!(h.config.main_link, None);
        }
    }

    #[test]
    fn a_long_name_is_cut_and_shown_in_full_on_hover() {
        let name = "vEthernet (Default Switch) on an adapter whose name goes on and on";
        let links = vec![link(1, name, true), link(2, "Wi-Fi", true), link(3, "iPhone", true)];
        let mut h = Harness::new(WINDOW_SIZE, links, Vec::new());
        let cut = h.places(name);
        assert_eq!(cut.len(), 1);
        assert!(cut[0].width() < CARD_MIN_WIDTH, "{cut:?}");
        h.frame(vec![Event::PointerMoved(cut[0].center())]);
        for _ in 0..60 {
            h.frame(Vec::new()); // the tooltip's delay
        }
        let full = h.places(name);
        assert!(full.iter().any(|r| r.width() > 1.5 * cut[0].width()), "{full:?}");
    }

    #[test]
    fn an_up_connection_without_a_gateway_is_not_called_up() {
        let links = vec![link(1, "Ethernet", true), Link { has_gateway: false, ..link(2, "Wi-Fi", true) }];
        let mut h = Harness::new(WINDOW_SIZE, links, Vec::new());
        assert_eq!((h.places("Up").len(), h.places("No internet").len(), h.places("Down").len()), (1, 1, 0));
        assert_eq!(h.places(address::MASK).len(), 2, "it still has its address");
    }

    #[test]
    fn without_a_measurement_no_speed_is_claimed() {
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Ethernet", true)], Vec::new());
        assert_eq!((h.places("–").len(), h.places("0.0").len()), (2, 0));
        h.speeds(0, 0);
        assert_eq!((h.places("–").len(), h.places("0.0").len()), (0, 2));
    }

    #[test]
    fn an_arrow_stands_by_its_own_number() {
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Ethernet", true)], Vec::new());
        for (down, up, texts) in [(1_800_000, 200_000, ["1.8", "0.2"]), (2_345_600_000, 999_900_000, ["2345.6", "999.9"])] {
            h.speeds(down, up);
            let [down, up] = texts.map(|t| h.places(t)[0]);
            let (down_arrow, up_arrow) = (h.places("↓")[0], h.places("↑")[0]);
            for (arrow, number) in [(down_arrow, down), (up_arrow, up)] {
                let gap = number.left() - arrow.right();
                assert!((2.0..=8.0).contains(&gap), "{texts:?}: {gap}");
            }
            assert!(up_arrow.left() - down.right() >= 12.0, "{texts:?}");
        }
    }

    #[test]
    fn figures_keep_their_place_as_they_change() {
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Ethernet", true)], Vec::new());
        let mut seen = Vec::new();
        for (bps, text) in [(0, "0.0"), (9_900_000, "9.9"), (11_100_000, "11.1"), (2_345_600_000, "2345.6")] {
            h.speeds(bps, bps);
            let ends: Vec<f32> = h.places(text).iter().map(|r| r.right()).collect();
            assert_eq!(ends.len(), 2, "{text}");
            seen.push((ends, h.places("Mbps")));
        }
        for (ends, unit) in &seen {
            assert_eq!(unit, &seen[0].1);
            // These are the edges of the ink: a "1" is thinner than a "0".
            assert!(ends.iter().zip(&seen[0].0).all(|(a, b)| (a - b).abs() < 2.0), "{seen:?}");
        }
    }

    #[test]
    fn every_digit_is_equally_wide() {
        let mut h = Harness::new(WINDOW_SIZE, Vec::new(), Vec::new());
        h.frame(Vec::new()); // the fonts are ready after a frame
        let painter = h.ctx.debug_painter();
        let width = |text: &str| tabular(&painter, text, Color32::RED).size().x;
        for text in ["11.1", "47.1", "88.8"] {
            assert!((width(text) - width("00.0")).abs() <= 0.5, "{text}: {} and {}", width(text), width("00.0"));
        }
    }

    #[test]
    fn cards_do_not_keep_the_window_repainting() {
        let mut h = many();
        for n in 0..40 {
            h.speeds(n * 1_000_000, 0);
            h.frame(Vec::new());
        }
        for _ in 0..30 {
            h.frame(Vec::new());
        }
        assert_eq!(h.repaint_after, Duration::MAX);
    }

    #[test]
    fn sparkline_is_flat_when_idle_and_rises_to_the_top_at_the_peak() {
        let rect = Rect::from_min_size(pos2(10.0, 10.0), vec2(200.0, 36.0));
        let line = |series: &[u64]| {
            let ctx = egui::Context::default();
            let out = ctx.run_ui(RawInput::default(), |ui| sparkline(ui.painter(), rect, series, Color32::RED));
            let shapes = out.shapes.clone();
            out.drop_without_applying_deltas();
            shapes.into_iter().find_map(|s| if let Shape::Path(p) = s.shape { Some(p.points) } else { None })
        };
        let idle = line(&[20_000; 30]).unwrap();
        assert!(idle.iter().all(|p| p.y > rect.bottom() - 3.0), "noise on an idle link: {idle:?}");
        assert_eq!((idle[0].x, idle[29].x), (rect.left(), rect.right()));
        let busy = line(&[0, 40_000_000, 20_000_000]).unwrap();
        assert!(busy[1].y < rect.top() + 3.0 && busy[0].y > rect.bottom() - 3.0, "{busy:?}");
        // Three seconds of data sit at the right, where "now" is.
        assert!(busy[0].x > rect.center().x && busy[2].x == rect.right(), "{busy:?}");
        assert_eq!(line(&[]), None);
    }
}
