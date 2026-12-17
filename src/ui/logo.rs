//! Wirefork's logo: one path in, two ways out. Drawn in the window's header,
//! and as pixels for the window's icon and `wirefork.ico`.
//!
//! `wirefork.ico` is made by `ui_preview --icon wirefork.ico`. Run that again
//! after any change here: a test compares the two.

use crate::ui::theme;
use eframe::egui::epaint::CubicBezierShape;
use eframe::egui::{Color32, IconData, Painter, Rect, Stroke, Vec2, vec2};

/// The sizes in `wirefork.ico`.
pub const ICO_SIZES: [usize; 6] = [16, 20, 24, 32, 48, 256];

/// Where it goes, which also gives the colour.
#[derive(Clone, Copy)]
enum Way {
    Up,
    Down,
}

/// A part of the logo, in a square from 0 to 1.
enum Part {
    /// A Bézier curve.
    Line([Vec2; 4]),
    Dot(Vec2),
}

const LINE_WIDTH: f32 = 0.125;
const DOT_RADIUS: f32 = LINE_WIDTH * 1.15;

/// From back to front.
fn parts() -> [(Way, Part); 5] {
    let line = |end| Part::Line([vec2(0.1, 0.5), vec2(0.5, 0.5), vec2(0.42, end), vec2(0.8, end)]);
    let dot = |x, y| Part::Dot(vec2(x, y));
    [
        (Way::Down, line(0.8)),
        (Way::Down, dot(0.84, 0.8)),
        (Way::Up, line(0.2)),
        (Way::Up, dot(0.84, 0.2)),
        (Way::Up, dot(0.12, 0.5)),
    ]
}

fn color(way: Way, (up, down): (Color32, Color32)) -> Color32 {
    match way {
        Way::Up => up,
        Way::Down => down,
    }
}

pub(super) fn paint(painter: &Painter, rect: Rect, dark: bool) {
    let at = |p: Vec2| rect.lerp_inside(p);
    for (way, part) in parts() {
        let color = color(way, theme::logo_colors(dark));
        match part {
            Part::Line(points) => {
                let stroke = Stroke::new(rect.width() * LINE_WIDTH, color);
                painter.add(CubicBezierShape::from_points_stroke(points.map(at), false, Color32::TRANSPARENT, stroke));
            }
            Part::Dot(center) => drop(painter.circle_filled(at(center), rect.width() * DOT_RADIUS, color)),
        }
    }
}

/// The logo as RGBA pixels (not premultiplied), `size` wide and high. The
/// taskbar can be light or dark, so its colours are made for both.
fn pixels(size: usize) -> Vec<u8> {
    // The dots reach just beyond the square, which the header has room for.
    const FIT: f32 = 0.98;
    let scale = size as f32 * FIT;
    let place = |p: Vec2| (p - vec2(0.48, 0.5)) * scale + Vec2::splat(size as f32 / 2.0);
    let shapes: Vec<(Color32, f32, Vec<Vec2>)> = parts()
        .into_iter()
        .map(|(way, part)| {
            let (radius, path) = match part {
                Part::Line(points) => (LINE_WIDTH / 2.0, (0..=64).map(|i| bezier(points, i as f32 / 64.0)).collect()),
                Part::Dot(center) => (DOT_RADIUS, vec![center, center]),
            };
            (color(way, theme::ICON_COLORS), radius * scale, path.into_iter().map(place).collect())
        })
        .collect();
    let mut out = Vec::with_capacity(4 * size * size);
    for y in 0..size {
        for x in 0..size {
            let pixel = vec2(x as f32 + 0.5, y as f32 + 0.5);
            let (mut rgb, mut alpha) = ([0.0; 3], 0.0); // premultiplied
            for (color, radius, path) in &shapes {
                let distance = path.windows(2).map(|s| distance(pixel, s[0], s[1])).fold(f32::MAX, f32::min);
                // How much of the pixel is inside, near enough.
                let cover = (radius - distance + 0.5).clamp(0.0, 1.0);
                for (have, new) in rgb.iter_mut().zip(color.to_array()) {
                    *have = *have * (1.0 - cover) + f32::from(new) * cover;
                }
                alpha = alpha * (1.0 - cover) + cover;
            }
            out.extend(rgb.map(|c| if alpha > 0.0 { (c / alpha).round() as u8 } else { 0 }));
            out.push((alpha * 255.0).round() as u8);
        }
    }
    out
}

fn bezier([a, b, c, d]: [Vec2; 4], t: f32) -> Vec2 {
    let s = 1.0 - t;
    a * (s * s * s) + b * (3.0 * s * s * t) + c * (3.0 * s * t * t) + d * (t * t * t)
}

/// From `p` to the line from `a` to `b`.
fn distance(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    let along = b - a;
    let t = if along == Vec2::ZERO { 0.0 } else { ((p - a).dot(along) / along.length_sq()).clamp(0.0, 1.0) };
    (p - a - along * t).length()
}

/// For the window's title bar and the taskbar; eframe makes their sizes.
pub fn window_icon() -> IconData {
    let size = 256;
    IconData { rgba: pixels(size), width: size as u32, height: size as u32 }
}

/// The contents of `wirefork.ico`.
pub fn ico() -> Vec<u8> {
    let images = ICO_SIZES.map(|size| (size, dib(size)));
    let mut out = Vec::new();
    let mut word = |values: &[u16]| values.iter().for_each(|v| out.extend(v.to_le_bytes()));
    word(&[0, 1, images.len() as u16]);
    let mut offset = 6 + 16 * images.len();
    for (size, data) in &images {
        // 256 is written as 0.
        out.extend([*size as u8, *size as u8, 0, 0, 1, 0, 32, 0]);
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((offset as u32).to_le_bytes());
        offset += data.len();
    }
    out.extend(images.into_iter().flat_map(|(_, data)| data));
    out
}

/// One picture of an .ico file: a bitmap header, 32-bit rows from the bottom
/// up, and the mask for whoever cannot use the transparency.
fn dib(size: usize) -> Vec<u8> {
    let rgba = pixels(size);
    let mask_row = size.div_ceil(32) * 4;
    let mut out = Vec::new();
    // Twice as high, for the mask.
    for v in [40, size as u32, 2 * size as u32, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
        out.extend(v.to_le_bytes());
    }
    for row in rgba.chunks(4 * size).rev() {
        out.extend(row.as_chunks::<4>().0.iter().flat_map(|[r, g, b, a]| [*b, *g, *r, *a]));
    }
    for row in rgba.chunks(4 * size).rev() {
        let mut mask = vec![0u8; mask_row];
        for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
            if pixel[3] == 0 {
                mask[x / 8] |= 0x80 >> (x % 8);
            }
        }
        out.extend(mask);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_file_is_this_logo() {
        let file = include_bytes!("../../wirefork.ico");
        assert!(ico() == file, "run: ui_preview --icon wirefork.ico");
    }

    #[test]
    fn the_icon_has_both_ways_and_clear_corners() {
        for size in ICO_SIZES {
            let px = pixels(size);
            let at = |x: f32, y: f32| {
                let i = 4 * ((y * size as f32) as usize * size + (x * size as f32) as usize);
                Color32::from_rgba_unmultiplied(px[i], px[i + 1], px[i + 2], px[i + 3])
            };
            let (up, down) = theme::ICON_COLORS;
            assert_eq!((at(0.84, 0.2), at(0.84, 0.8), at(0.12, 0.5)), (up, down, up), "{size}");
            assert_eq!((at(0.0, 0.0), at(0.99, 0.5)), (Color32::TRANSPARENT, Color32::TRANSPARENT), "{size}");
        }
    }
}
