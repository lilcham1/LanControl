//! Colours, fonts and egui styles of the window, for Windows' light and dark
//! mode. Views take every colour from [`Palette`] or, for connections,
//! from [`LinkHues`](crate::ui::hues::LinkHues).

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Shadow, Stroke, TextStyle,
    Theme, Visuals, epaint::text::VariationCoords, style::WidgetVisuals, vec2,
};
use std::sync::Arc;

/// Corner rounding of cards.
pub const CARD_RADIUS: u8 = 10;
/// Corner rounding of buttons, inputs and other small controls.
pub const BUTTON_RADIUS: u8 = 6;
/// Space between the window edge and the content.
pub const PAGE_MARGIN: i8 = 16;
/// Space between a card's edge and its content.
pub const CARD_PADDING: i8 = 14;

/// The colours of one mode. Every text colour has at least WCAG AA contrast
/// (4.5:1) on every surface here, and on a [`tint`] of itself (tested).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    /// The page behind the cards.
    pub bg: Color32,
    /// Header, footer and dialogs.
    pub panel: Color32,
    pub card: Color32,
    pub card_hover: Color32,
    pub text: Color32,
    pub text_muted: Color32,
    /// The one highlight colour: primary buttons, links, selection, focus.
    pub accent: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub error: Color32,
    /// Hairlines between and around surfaces.
    pub border: Color32,
}

impl Palette {
    /// Text on an `accent` fill.
    pub fn on_accent(&self) -> Color32 {
        if self.is_dark() { Color32::from_rgb(0x08, 0x1C, 0x33) } else { Color32::WHITE }
    }

    /// An `accent` fill under the pointer.
    pub fn accent_hover(&self) -> Color32 {
        self.accent.lerp_to_gamma(self.card, 0.12)
    }

    /// An `accent` fill while it is pressed.
    pub fn accent_pressed(&self) -> Color32 {
        self.accent.lerp_to_gamma(self.text, 0.2)
    }

    /// Outline of controls (switches, checkboxes), which must stand out more
    /// than a hairline.
    pub fn outline(&self) -> Color32 {
        self.text_muted
    }

    fn is_dark(&self) -> bool {
        *self == DARK
    }
}

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

const DARK: Palette = Palette {
    bg: rgb(0x1B1C20),
    panel: rgb(0x212227),
    card: rgb(0x292A30),
    card_hover: rgb(0x31333A),
    text: rgb(0xF2F3F5),
    text_muted: rgb(0xABB0BB),
    accent: rgb(0x74B7FF),
    ok: rgb(0x6FD195),
    warn: rgb(0xF3BC55),
    error: rgb(0xFF9C94),
    border: rgb(0x393B43),
};

const LIGHT: Palette = Palette {
    bg: rgb(0xF3F4F7),
    panel: rgb(0xFBFBFD),
    card: rgb(0xFFFFFF),
    card_hover: rgb(0xF1F3F6),
    text: rgb(0x1A1C21),
    text_muted: rgb(0x596070),
    accent: rgb(0x0A57BD),
    ok: rgb(0x146534),
    warn: rgb(0x7F4C00),
    error: rgb(0xAE1F19),
    border: rgb(0xDDE0E7),
};

pub fn palette(dark: bool) -> Palette {
    if dark { DARK } else { LIGHT }
}

/// How many connection colours there are.
pub const HUE_COUNT: usize = 8;
/// The first ones are calm and furthest apart. They are handed out first (see
/// [`LinkHues`](crate::ui::hues::LinkHues)), and few people have more
/// connections than that. The one after them is calm too.
pub const FIRST_HUES: usize = 3;

/// The connection colours, as text and line colours: the same eight places in
/// both modes, all from the cool side, as green, amber and red mean a state.
/// None comes near the accent colour or the grey of what is down. Hues that
/// are close also differ in lightness, which red-green colour blindness
/// leaves intact. Found by a search against the limits in the tests below.
const HUES_DARK: [Color32; HUE_COUNT] = [
    rgb(0x18BEE6), // cyan
    rgb(0xD997DA), // orchid
    rgb(0xCFC2FF), // lavender
    rgb(0xA1CADB), // steel
    rgb(0x65F0F3), // aqua
    rgb(0xEFD2DC), // blush
    rgb(0xFD89FE), // magenta
    rgb(0xBDFDF4), // ice
];
const HUES_LIGHT: [Color32; HUE_COUNT] = [
    rgb(0x036B93), // cerulean
    rgb(0x97458A), // orchid
    rgb(0x5D4DAB), // indigo
    rgb(0x67466F), // plum
    rgb(0x691E6B), // purple
    rgb(0x2B434E), // slate
    rgb(0x373A80), // navy
    rgb(0x5D249F), // violet
];

/// Connection colour number `index`, in the shade that suits the mode.
pub fn link_hue(index: usize, dark: bool) -> Color32 {
    (if dark { HUES_DARK } else { HUES_LIGHT })[index % HUE_COUNT]
}

/// The two strands of the logo: the upper one (and the stem), and the lower.
/// The logo's colours in an icon, which is seen on light and on dark.
pub const ICON_COLORS: (Color32, Color32) = (rgb(0x3D7FEA), rgb(0xE08E0B));

pub fn logo_colors(dark: bool) -> (Color32, Color32) {
    if dark { (rgb(0x82B4FF), rgb(0xF0BE5A)) } else { (rgb(0x1D57C7), rgb(0xC97A00)) }
}

/// A faint wash of `color` over `surface`, for the fill of pills and chips.
pub fn tint(color: Color32, surface: Color32) -> Color32 {
    surface.lerp_to_gamma(color, 0.12)
}

/// Small section headings. Draw them with letter spacing (`views::section`).
pub fn section_style() -> TextStyle {
    TextStyle::Name("Section".into())
}

/// The heavier weight, for headings and names. Registered by [`apply`].
pub fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

/// Sets the look of the light or the dark mode. egui switches between the two
/// with Windows (or `Context::set_theme`), so call it for both at startup;
/// nothing is left to do when the mode changes.
pub fn apply(ctx: &egui::Context, dark: bool) {
    install_fonts(ctx);
    let p = palette(dark);
    let theme = if dark { Theme::Dark } else { Theme::Light };
    ctx.style_mut_of(theme, |s| {
        s.visuals = visuals(&p, dark);

        s.text_styles = [
            (TextStyle::Heading, FontId::new(20.0, semibold())),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
            (TextStyle::Small, FontId::proportional(12.0)),
            (section_style(), FontId::new(11.0, semibold())),
        ]
        .into();

        let sp = &mut s.spacing;
        sp.item_spacing = vec2(8.0, 8.0);
        sp.button_padding = vec2(12.0, 5.0);
        sp.interact_size = vec2(40.0, 28.0);
        sp.window_margin = Margin::same(18);
        sp.menu_margin = Margin::same(8);
        sp.icon_width = 18.0;
        sp.icon_width_inner = 10.0;
        sp.icon_spacing = 8.0;
        sp.tooltip_width = 360.0;
        s.animation_time = 0.12;
    });
}

fn visuals(p: &Palette, dark: bool) -> Visuals {
    let mut v = if dark { Visuals::dark() } else { Visuals::light() };
    let radius = CornerRadius::same(BUTTON_RADIUS);
    let widget = |fill: Color32, border: Color32, text: Color32| WidgetVisuals {
        bg_fill: fill,
        weak_bg_fill: fill,
        bg_stroke: Stroke::new(1.0, border),
        fg_stroke: Stroke::new(1.0, text),
        corner_radius: radius,
        expansion: 0.0,
    };
    let button = if dark { p.card_hover } else { p.card };
    let hover = if dark { rgb(0x3B3D46) } else { rgb(0xE9ECF1) };
    let pressed = if dark { p.card } else { rgb(0xE1E5EC) };
    v.widgets.noninteractive = widget(p.card, p.border, p.text);
    v.widgets.inactive = widget(button, if dark { rgb(0x444751) } else { rgb(0xCBD0DA) }, p.text);
    v.widgets.hovered = widget(hover, if dark { rgb(0x555965) } else { rgb(0xB4BBC8) }, p.text);
    // Also the look of a control with keyboard focus.
    v.widgets.active = widget(pressed, p.accent, p.text);
    v.widgets.open = v.widgets.hovered;

    v.selection.bg_fill = p.card.lerp_to_gamma(p.accent, 0.2);
    v.selection.stroke = Stroke::new(1.0, p.text);
    v.weak_text_color = Some(p.text_muted);
    v.hyperlink_color = p.accent;
    v.warn_fg_color = p.warn;
    v.error_fg_color = p.error;
    v.faint_bg_color = p.card_hover;
    v.extreme_bg_color = p.bg;
    v.text_edit_bg_color = Some(if dark { p.bg } else { p.card });
    v.text_cursor.stroke = Stroke::new(1.5, p.accent);

    v.panel_fill = p.bg;
    v.window_fill = p.panel;
    v.window_stroke = Stroke::new(1.0, p.border);
    v.window_corner_radius = CornerRadius::same(CARD_RADIUS);
    v.menu_corner_radius = CornerRadius::same(BUTTON_RADIUS);
    let shadow = |y: i8, blur: u8| Shadow {
        offset: [0, y],
        blur,
        spread: 0,
        color: Color32::from_black_alpha(if dark { 110 } else { 36 }),
    };
    v.window_shadow = shadow(10, 32);
    v.popup_shadow = shadow(4, 14);
    v.interact_cursor = Some(egui::CursorIcon::PointingHand);
    v
}

/// Uses the fonts Windows itself uses: Segoe UI Variable (Windows 11), else
/// Segoe UI. They are read from the Windows folder, not shipped. Without
/// either the window falls back to egui's built-in font. Once per context.
fn install_fonts(ctx: &egui::Context) {
    let done = egui::Id::unique("wirefork fonts");
    if ctx.data_mut(|d| std::mem::replace(d.get_temp_mut_or_default::<bool>(done), true)) {
        return;
    }
    let mut fonts = FontDefinitions::default();
    let fallback = fonts.families[&FontFamily::Proportional].clone();
    let mut heavy = fallback.clone();
    if let Some((regular, bold)) = system_fonts() {
        for (name, data) in [("ui", regular), ("ui-semibold", bold)] {
            fonts.font_data.insert(name.into(), Arc::new(data));
        }
        fonts.families.get_mut(&FontFamily::Proportional).expect("built in").insert(0, "ui".into());
        heavy.insert(0, "ui-semibold".into());
    }
    fonts.families.insert(semibold(), heavy);
    ctx.set_fonts(fonts);
}

fn system_fonts() -> Option<(FontData, FontData)> {
    let dir = crate::autostart::windows_dir().ok()?.join("Fonts");
    let read = |file: &str| {
        // A TrueType header: egui panics on a file it cannot parse.
        std::fs::read(dir.join(file)).ok().filter(|b| b.starts_with(&[0, 1, 0, 0]))
    };
    if let Some(bytes) = read("SegUIVar.ttf") {
        let font = FontData::from_owned(bytes);
        if font.variation_axes().iter().any(|a| a.tag == "wght") {
            let weight = |w: f32| {
                let mut f = font.clone();
                // Its tall ascent makes text look low in buttons and rows.
                f.tweak.y_offset_factor = -0.05;
                f.tweak.coords = VariationCoords::new([(b"wght", w)]);
                f
            };
            return Some((weight(400.0), weight(600.0)));
        }
    }
    Some((FontData::from_owned(read("segoeui.ttf")?), FontData::from_owned(read("seguisb.ttf")?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG relative luminance of an opaque colour.
    fn luminance(c: Color32) -> f32 {
        let [r, g, b, _] = egui::Rgba::from(c).to_array();
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    fn contrast(a: Color32, b: Color32) -> f32 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn all_text_colours_meet_wcag_aa() {
        for dark in [true, false] {
            let p = palette(dark);
            let hues = if dark { HUES_DARK } else { HUES_LIGHT };
            let surfaces = [("bg", p.bg), ("panel", p.panel), ("card", p.card), ("card_hover", p.card_hover)];
            let texts = [
                ("text", p.text),
                ("text_muted", p.text_muted),
                ("accent", p.accent),
                ("ok", p.ok),
                ("warn", p.warn),
                ("error", p.error),
            ];
            let texts = texts.into_iter().chain(hues.iter().map(|h| ("link hue", *h)));
            for (name, fg) in texts {
                for (surface, bg) in surfaces {
                    let c = contrast(fg, bg);
                    assert!(c >= 4.5, "dark={dark}: {name} {fg:?} on {surface}: {c:.2}");
                    // Pills and chips: coloured text on a tint of itself.
                    let c = contrast(fg, tint(fg, bg));
                    // Muted text ("Down") has one on cards only.
                    let used = name != "text_muted" || surface == "card";
                    assert!(c >= 4.5 || !used, "dark={dark}: {name} {fg:?} on its tint over {surface}: {c:.2}");
                }
            }
            for fill in [p.accent, p.accent_hover(), p.accent_pressed()] {
                let c = contrast(p.on_accent(), fill);
                assert!(c >= 4.5, "dark={dark}: on_accent on {fill:?}: {c:.2}");
            }
        }
    }

    /// OKLab coordinates, times 100: distances of about 2 are just visible.
    fn oklab([r, g, b]: [f32; 3]) -> [f32; 3] {
        let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
        let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
        let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
        [
            100.0 * (0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s),
            100.0 * (1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s),
            100.0 * (0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s),
        ]
    }

    /// How a colour looks with normal sight, deuteranopia and protanopia
    /// (Machado et al. 2009, full severity), as OKLab.
    fn seen(c: Color32) -> [[f32; 3]; 3] {
        let [r, g, b, _] = egui::Rgba::from(c).to_array();
        let mix = |m: [[f32; 3]; 3]| m.map(|w| (w[0] * r + w[1] * g + w[2] * b).clamp(0.0, 1.0));
        [
            oklab([r, g, b]),
            oklab(mix([[0.367, 0.861, -0.228], [0.280, 0.673, 0.047], [-0.012, 0.043, 0.969]])),
            oklab(mix([[0.152, 1.053, -0.205], [0.115, 0.786, 0.099], [-0.004, -0.048, 1.052]])),
        ]
    }

    /// The distance of two colours with normal sight, and the smaller one of
    /// the two kinds of red-green colour blindness.
    fn distance(a: Color32, b: Color32) -> (f32, f32) {
        let (a, b) = (seen(a), seen(b));
        let d = |i: usize| (0..3).map(|k| (a[i][k] - b[i][k]).powi(2)).sum::<f32>().sqrt();
        (d(0), d(1).min(d(2)))
    }

    /// Nor for what is down or missing (muted), nor for a control (accent).
    #[test]
    fn link_hues_are_not_mistaken_for_other_colours() {
        for dark in [true, false] {
            let p = palette(dark);
            let others = [
                ("ok", p.ok, 12.0, 8.0),
                ("warn", p.warn, 12.0, 8.0),
                ("error", p.error, 12.0, 8.0),
                ("text_muted", p.text_muted, 7.0, 4.0),
                ("accent", p.accent, 7.0, 3.0),
            ];
            for h in if dark { HUES_DARK } else { HUES_LIGHT } {
                for (name, other, min_normal, min_blind) in others {
                    let (normal, blind) = distance(h, other);
                    let apart = normal >= min_normal && blind >= min_blind;
                    assert!(apart, "dark={dark}: {h:?} and {name}: {normal:.1}, {blind:.1}");
                }
            }
        }
    }

    #[test]
    fn link_hues_differ_from_each_other_the_first_ones_most() {
        for dark in [true, false] {
            let hues = if dark { HUES_DARK } else { HUES_LIGHT };
            for (i, a) in hues.iter().enumerate() {
                for b in &hues[..i] {
                    let (normal, blind) = distance(*a, *b);
                    let (min_normal, min_blind) = if i < FIRST_HUES { (10.0, 4.6) } else { (8.5, 4.2) };
                    let apart = normal >= min_normal && blind >= min_blind;
                    assert!(apart, "dark={dark}: {a:?} and {b:?}: {normal:.1}, {blind:.1}");
                }
            }
        }
    }

    /// Mid-tone and not garish: neither near black nor a pure blue.
    #[test]
    fn the_first_hues_are_calm_in_the_light_mode() {
        for h in &HUES_LIGHT[..=FIRST_HUES] {
            let [lightness, a, b] = seen(*h)[0];
            assert!((44.0..=56.0).contains(&lightness) && a.hypot(b) <= 15.0, "{h:?}: {lightness:.0}, {:.0}", a.hypot(b));
        }
    }

    #[test]
    fn apply_styles_the_given_mode_with_all_text_styles() {
        let ctx = egui::Context::default();
        for (dark, theme) in [(true, egui::Theme::Dark), (false, egui::Theme::Light)] {
            apply(&ctx, dark);
            let s = ctx.style_of(theme);
            assert_eq!(s.visuals.dark_mode, dark);
            assert_eq!(s.visuals.panel_fill, palette(dark).bg);
            let size = |t: egui::TextStyle| s.text_styles[&t].size;
            assert_eq!(size(egui::TextStyle::Heading), 20.0);
            assert_eq!(size(egui::TextStyle::Body), 14.0);
            assert_eq!(size(egui::TextStyle::Small), 12.0);
            assert_eq!(size(section_style()), 11.0);
        }
    }
}
