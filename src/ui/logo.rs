//! LanControl's logo: a ring of two connections around a bolt. Drawn in the
//! window's header, and as pixels for the window's icon, the tray and
//! `lancontrol.ico`.
//!
//! `lancontrol.ico` is made by `ui_preview --icon lancontrol.ico`. Run that
//! again after any change here: a test compares the two.

use eframe::egui::{self, Color32, ColorImage, IconData, Rect, TextureHandle, Ui, Vec2, vec2};
use std::f32::consts::TAU;

/// The sizes in `lancontrol.ico`.
pub const ICO_SIZES: [usize; 6] = [16, 20, 24, 32, 48, 256];

type Rgb = [f32; 3];

/// Colours from the top left to the bottom right of the square.
const TILE: [Rgb; 2] = [[30.0, 32.0, 72.0], [11.0, 12.0, 30.0]];
const ONE: [Rgb; 2] = [[0.0, 224.0, 255.0], [64.0, 120.0, 255.0]];
const OTHER: [Rgb; 2] = [[255.0, 190.0, 40.0], [255.0, 84.0, 110.0]];
const BOLT: [Rgb; 2] = [[255.0; 3]; 2];

/// A point is in a shape if it is nearer than `radius` to its path, or inside
/// the path if that is closed. All in a square from 0 to 1.
struct Shape {
    colors: [Rgb; 2],
    radius: f32,
    path: Vec<Vec2>,
    closed: bool,
}

/// From back to front.
fn shapes() -> [Shape; 4] {
    let corners = |r: f32| vec![vec2(r, r), vec2(1.0 - r, r), vec2(1.0 - r, 1.0 - r), vec2(r, 1.0 - r)];
    // Degrees clockwise from the right.
    let arc = |from: f32, to: f32| {
        let at = |i| Vec2::splat(0.5) + 0.345 * Vec2::angled((from + (to - from) * i as f32 / 48.0) / 360.0 * TAU);
        (0..=48).map(at).collect()
    };
    let bolt = [(0.60, 0.10), (0.22, 0.57), (0.46, 0.57), (0.40, 0.90), (0.78, 0.43), (0.54, 0.43)];
    let bolt = bolt.map(|(x, y)| vec2(x, y) * 0.62 + Vec2::splat(0.19));
    [
        Shape { colors: TILE, radius: 0.225, path: corners(0.225), closed: true },
        Shape { colors: ONE, radius: 0.0525, path: arc(142.0, 290.0), closed: false },
        Shape { colors: OTHER, radius: 0.0525, path: arc(322.0, 470.0), closed: false },
        Shape { colors: BOLT, radius: 0.0175, path: bolt.to_vec(), closed: true },
    ]
}

impl Shape {
    /// How far `p` is outside, or inside if negative.
    fn distance(&self, p: Vec2) -> f32 {
        let last = if self.closed { self.path.len() } else { self.path.len() - 1 };
        let mut inside = false;
        let mut nearest = f32::MAX;
        for i in 0..last {
            let (a, b) = (self.path[i], self.path[(i + 1) % self.path.len()]);
            nearest = nearest.min(distance(p, a, b));
            if (a.y > p.y) != (b.y > p.y) && p.x < a.x + (b.x - a.x) * (p.y - a.y) / (b.y - a.y) {
                inside = !inside;
            }
        }
        if self.closed && inside { -nearest - self.radius } else { nearest - self.radius }
    }
}

/// Draws the logo in `rect`, sharp at any zoom.
pub(super) fn paint(ui: &Ui, rect: Rect) {
    let size = (rect.width() * ui.ctx().pixels_per_point()).round().max(1.0) as usize;
    let id = egui::Id::unique("logo");
    let kept = ui.ctx().data(|d| d.get_temp::<TextureHandle>(id)).filter(|t| t.resolution() == [size, size]);
    let texture = kept.unwrap_or_else(|| {
        let image = ColorImage::from_rgba_unmultiplied([size, size], &pixels(size));
        let made = ui.ctx().load_texture("logo", image, egui::TextureOptions::LINEAR);
        ui.ctx().data_mut(|d| d.insert_temp(id, made.clone()));
        made
    });
    let whole = Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
    ui.painter().image(texture.id(), rect, whole, Color32::WHITE);
}

/// The logo as RGBA pixels (not premultiplied), `size` wide and high.
pub fn pixels(size: usize) -> Vec<u8> {
    let shapes = shapes();
    let scale = size as f32;
    let mut out = Vec::with_capacity(4 * size * size);
    for y in 0..size {
        for x in 0..size {
            let p = vec2(x as f32 + 0.5, y as f32 + 0.5) / scale;
            let along = (p.x + p.y) / 2.0;
            let (mut rgb, mut alpha) = ([0.0; 3], 0.0); // premultiplied
            for shape in &shapes {
                // How much of the pixel is inside, near enough.
                let cover = (0.5 - shape.distance(p) * scale).clamp(0.0, 1.0);
                let [from, to] = shape.colors;
                for (i, have) in rgb.iter_mut().enumerate() {
                    *have = *have * (1.0 - cover) + (from[i] + (to[i] - from[i]) * along) * cover;
                }
                alpha = alpha * (1.0 - cover) + cover;
            }
            out.extend(rgb.map(|c: f32| if alpha > 0.0 { (c / alpha).round() as u8 } else { 0 }));
            out.push((alpha * 255.0).round() as u8);
        }
    }
    out
}

/// From `p` to the line from `a` to `b`.
fn distance(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    let along = b - a;
    let t = ((p - a).dot(along) / along.length_sq()).clamp(0.0, 1.0);
    (p - a - along * t).length()
}

/// For the taskbar; eframe makes their sizes.
pub fn window_icon() -> IconData {
    let size = 256;
    IconData { rgba: pixels(size), width: size as u32, height: size as u32 }
}

/// The contents of `lancontrol.ico`.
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
        let file = include_bytes!("../../lancontrol.ico");
        assert!(ico() == file, "run: ui_preview --icon lancontrol.ico");
    }

    #[test]
    fn the_icon_has_two_connections_a_bolt_and_clear_corners() {
        for size in ICO_SIZES {
            let px = pixels(size);
            let at = |x: f32, y: f32| {
                let i = 4 * ((y * size as f32) as usize * size + (x * size as f32) as usize);
                [px[i], px[i + 1], px[i + 2], px[i + 3]]
            };
            let ([r, _, b, _], [r2, _, b2, _]) = (at(0.155, 0.5), at(0.845, 0.5));
            assert!(b > 200 && r < 100, "{size}: blue on the left");
            assert!(r2 > 200 && b2 < 150, "{size}: orange on the right");
            assert!(at(0.5, 0.5)[..3].iter().all(|c| *c > 230), "{size}: {:?}", at(0.5, 0.5));
            assert_eq!(at(0.0, 0.0)[3], 0, "{size}");
        }
    }
}
