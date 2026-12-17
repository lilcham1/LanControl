//! Icons: vector glyphs painted with egui shapes, and the programs' own
//! icons, read from the shell and cached as textures.

use crate::com::Com;
use crate::links::LinkKind;
use crate::procs::normalize_path;
use crate::winupdate;
use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui::{self, Color32, Painter, Pos2, Rect, Shape, Stroke, TextureHandle, Vec2, pos2, vec2};
use std::collections::HashMap;
use std::f32::consts::{FRAC_PI_2, TAU};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::Duration;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits, HBITMAP, HDC, ReleaseDC,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::UI::Shell::{SHFILEINFOW, SHGFI_FLAGS, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_SMALLICON, SHGetFileInfoW};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
use windows::core::HSTRING;

/// An icon's pixels: width, height, RGBA rows top to bottom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

/// `path` in the only spelling `SHGetFileInfo` accepts: backslashes, and no
/// `\\?\` prefix. Routing accepts the others, so a config may hold them.
fn shell_path(path: &Path) -> PathBuf {
    let Some(s) = path.to_str() else { return path.into() };
    let s = s.replace('/', r"\");
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if rest.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(r"UNC\")) {
            return format!(r"\\{}", &rest[4..]).into();
        }
        if rest.as_bytes().get(1) == Some(&b':') {
            return rest.into();
        }
    }
    s.into()
}

/// How often, and how far apart, the shell is asked again after it reported
/// success without an icon.
const ICON_TRIES: u32 = 5;
const ICON_RETRY: Duration = Duration::from_millis(20);

/// The shell's icon for `exe`; the caller destroys it.
///
/// While another thread of this process is loading the same icon (a Browse
/// dialog has threads of its own), the shell can answer "success" with no
/// icon. Asking again shortly after works; giving up would leave the program
/// without its icon for the session.
fn shell_hicon(exe: &Path, which: SHGFI_FLAGS) -> Option<HICON> {
    let exe = HSTRING::from(shell_path(exe).as_os_str());
    for attempt in 0..ICON_TRIES {
        if attempt > 0 {
            std::thread::sleep(ICON_RETRY);
        }
        let mut info = SHFILEINFOW::default();
        let size = std::mem::size_of::<SHFILEINFOW>() as u32;
        // SAFETY: valid path string and out struct of the size passed.
        let ok = unsafe { SHGetFileInfoW(&exe, FILE_ATTRIBUTE_NORMAL, Some(&mut info), size, SHGFI_ICON | which) };
        if ok == 0 {
            return None;
        }
        if !info.hIcon.is_invalid() {
            return Some(info.hIcon);
        }
    }
    None
}

/// The shell's icon of `exe` as straight (not premultiplied) RGBA, or `None`
/// if there is none or it cannot be read.
///
/// The shell has two sizes: small for `size` up to 16, large above. They are
/// 16 and 32 px at 100% scaling, and more when the process is DPI aware and
/// the display is scaled, so use the size returned, not the one asked for.
///
/// This reads the disk and may wait on a slow or lost drive. On the UI
/// thread use [`IconCache`].
fn shell_icon(exe: &Path, size: u32) -> Option<Rgba> {
    let update = if winupdate::is_program(exe) { winupdate::icon_file() } else { None };
    let exe = update.as_deref().unwrap_or(exe);
    let _com = Com::init();
    let icon = shell_hicon(exe, if size <= 16 { SHGFI_SMALLICON } else { SHGFI_LARGEICON })?;
    let mut ii = ICONINFO::default();
    // SAFETY: a valid icon handle from the shell; destroyed once below.
    let got = unsafe { GetIconInfo(icon, &mut ii) }.is_ok();
    let out = got.then(|| {
        // SAFETY: the bitmaps GetIconInfo returned; deleted once below.
        let color = unsafe { bitmap_bgra(ii.hbmColor) };
        let mask = unsafe { bitmap_bgra(ii.hbmMask) };
        color.map(|(w, h, bgra)| Rgba { width: w, height: h, pixels: to_rgba(&bgra, mask.map(|m| m.2).as_deref()) })
    })
    .flatten();
    // SAFETY: handles owned here (GetIconInfo makes copies of the bitmaps).
    unsafe {
        if got {
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(ii.hbmColor.into());
            }
            if !ii.hbmMask.is_invalid() {
                let _ = DeleteObject(ii.hbmMask.into());
            }
        }
        let _ = DestroyIcon(icon);
    }
    out
}

/// A bitmap's pixels as 32-bit BGRA rows, top to bottom.
///
/// # Safety
/// `bm` is null or a valid bitmap handle.
unsafe fn bitmap_bgra(bm: HBITMAP) -> Option<(usize, usize, Vec<u8>)> {
    if bm.is_invalid() {
        return None;
    }
    struct Dc(HDC);
    impl Drop for Dc {
        fn drop(&mut self) {
            // SAFETY: the screen DC from GetDC(None), released once.
            unsafe {
                ReleaseDC(None, self.0);
            }
        }
    }
    // SAFETY: the screen DC; released by the guard.
    let dc = Dc(unsafe { GetDC(None) });
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    // SAFETY: first call fills in the header (size query).
    if unsafe { GetDIBits(dc.0, bm, 0, 0, None, &mut bmi, DIB_RGB_COLORS) } == 0 {
        return None;
    }
    let (w, h) = (bmi.bmiHeader.biWidth, bmi.bmiHeader.biHeight.unsigned_abs() as i32);
    if !(1..=256).contains(&w) || !(1..=256).contains(&h) {
        return None;
    }
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB.0;
    bmi.bmiHeader.biHeight = -h; // top-down
    bmi.bmiHeader.biSizeImage = 0;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    // SAFETY: `buf` holds h rows of w 32-bit pixels, as the header asks.
    let lines = unsafe { GetDIBits(dc.0, bm, 0, h as u32, Some(buf.as_mut_ptr().cast()), &mut bmi, DIB_RGB_COLORS) };
    (lines == h).then_some((w as usize, h as usize, buf))
}

/// BGRA (alpha possibly all 0, as in old icons) to RGBA. Without alpha the
/// AND mask decides: a set mask bit is transparent.
fn to_rgba(bgra: &[u8], mask: Option<&[u8]>) -> Vec<u8> {
    let has_alpha = bgra.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
    let mut out = Vec::with_capacity(bgra.len());
    for (i, p) in bgra.as_chunks::<4>().0.iter().enumerate() {
        let a = if has_alpha {
            p[3]
        } else {
            // The mask bitmap read as BGRA: white (set) = transparent.
            let masked = mask.and_then(|m| m.get(i * 4)).is_some_and(|&b| b != 0);
            if masked { 0 } else { 255 }
        };
        out.extend_from_slice(&[p[2], p[1], p[0], a]);
    }
    out
}

/// Size asked of the shell for a cached icon.
const ICON_SIZE: u32 = 32;

struct Job {
    key: String,
    path: PathBuf,
    ctx: egui::Context,
}

/// The cache is cut back to this many icons, as far as those on screen allow.
const MAX_ICONS: usize = 300;

enum Icon {
    Loading,
    Ready(TextureHandle),
    Missing,
}

struct Slot {
    icon: Icon,
    /// The last frame, by `IconCache::frame`, that asked for it.
    used: u64,
}

/// What the worker sends back: the key, the icon and the context to load it in.
type Done = (String, Option<Rgba>, egui::Context);

/// The programs' icons as textures, one per path however it is spelled,
/// failures included: a path is extracted once, not every frame. It is
/// extracted again only after [`retry_failed`](Self::retry_failed), or if it
/// was dropped, long out of sight, to keep the cache to a few hundred.
///
/// Extraction runs on one worker thread, not on the UI thread with a budget
/// per frame. A single call can take seconds (a sleeping disk, a lost network
/// drive, an antivirus scan), so a budget would still let one bad path freeze
/// the window, and Microsoft advises calling `SHGetFileInfo` from a
/// background thread for that reason. The worker asks for a repaint as each
/// icon arrives, so a long list fills in over the next few frames.
pub struct IconCache {
    slots: HashMap<String, Slot>,
    jobs: Sender<Job>,
    done: Receiver<Done>,
    /// Counts the frames that asked for icons.
    frame: u64,
    /// egui's number for the current one of those.
    pass: Option<u64>,
}

impl Default for IconCache {
    fn default() -> Self {
        Self::new()
    }
}

impl IconCache {
    pub fn new() -> Self {
        Self::with_extractor(|path| shell_icon(path, ICON_SIZE))
    }

    /// A cache that gets its icons from `extract`, called on the worker
    /// thread. For tests, and previews with made-up programs.
    pub fn with_extractor(mut extract: impl FnMut(&Path) -> Option<Rgba> + Send + 'static) -> Self {
        let (jobs, todo) = unbounded::<Job>();
        let (results, done) = unbounded();
        let worker = move || {
            // Held throughout, so it is not set up again for every icon.
            let _com = Com::init();
            // Ends when the cache, and with it `jobs`, is dropped.
            for job in todo {
                // A panic costs that one icon, not all the later ones.
                let icon = catch_unwind(AssertUnwindSafe(|| extract(&job.path))).unwrap_or_default();
                if results.send((job.key, icon, job.ctx.clone())).is_err() {
                    return;
                }
                job.ctx.request_repaint();
            }
        };
        // Without a thread both channels are closed, and every icon counts
        // as missing.
        let _ = std::thread::Builder::new().name("icons".into()).spawn(worker);
        IconCache { slots: HashMap::new(), jobs, done, frame: 0, pass: None }
    }

    /// The icon of the program at `path`. `None` while it loads and if it has
    /// none: paint [`Glyph::Program`] instead. Never waits; the first call
    /// for a path queues it, and `ctx` repaints once it is ready.
    pub fn get(&mut self, ctx: &egui::Context, path: &Path) -> Option<TextureHandle> {
        self.collect();
        let pass = Some(ctx.cumulative_pass_nr());
        if self.pass != pass {
            self.trim();
            self.pass = pass;
            self.frame += 1;
        }
        let used = self.frame;
        let key = normalize_path(&shell_path(path));
        if let Some(slot) = self.slots.get_mut(&key) {
            slot.used = used;
            return match &slot.icon {
                Icon::Ready(texture) => Some(texture.clone()),
                Icon::Loading | Icon::Missing => None,
            };
        }
        let job = Job { key: key.clone(), path: path.to_path_buf(), ctx: ctx.clone() };
        let icon = if self.jobs.send(job).is_ok() { Icon::Loading } else { Icon::Missing };
        self.slots.insert(key, Slot { icon, used });
        None
    }

    /// Forgets the failures, so that each is tried once more when next asked
    /// for: its drive may be back. Call it when a list of programs opens, not
    /// every frame.
    pub fn retry_failed(&mut self) {
        self.collect();
        self.slots.retain(|_, s| !matches!(s.icon, Icon::Missing));
    }

    /// Drops the icons longest out of use while there are more than
    /// [`MAX_ICONS`]. Runs between frames, and never drops one that the frame
    /// just drawn asked for: with more than that on screen they all stay,
    /// rather than being extracted in turn for ever. Only frames that ask for
    /// icons count, so a hidden window ages nothing.
    fn trim(&mut self) {
        let excess = self.slots.len().saturating_sub(MAX_ICONS);
        if excess == 0 {
            return;
        }
        let idle = self.slots.iter().filter(|(_, s)| s.used < self.frame && !matches!(s.icon, Icon::Loading));
        let mut idle: Vec<(u64, String)> = idle.map(|(key, s)| (s.used, key.clone())).collect();
        idle.sort_unstable();
        for (_, key) in idle.into_iter().take(excess) {
            self.slots.remove(&key);
        }
    }

    /// Whether any icon asked for has yet to arrive (a screenshot waits for
    /// this, with a time limit: a lost drive can hold an icon up for long).
    /// Icons that have arrived become textures in the next [`get`](Self::get).
    pub fn loading(&self) -> bool {
        let waiting = self.slots.values().filter(|s| matches!(s.icon, Icon::Loading)).count();
        waiting > self.done.len()
    }

    /// Takes in the icons that have arrived.
    fn collect(&mut self) {
        for (key, icon, ctx) in self.done.try_iter() {
            // Always there: a loading icon is never dropped.
            let Some(slot) = self.slots.get_mut(&key) else { continue };
            slot.icon = match icon {
                Some(i) => {
                    let image = egui::ColorImage::from_rgba_unmultiplied([i.width, i.height], &i.pixels);
                    Icon::Ready(ctx.load_texture(&key, image, egui::TextureOptions::LINEAR))
                }
                None => Icon::Missing,
            };
        }
    }
}

/// A small line icon in one colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    Ethernet,
    WiFi,
    Phone,
    /// Any other kind of connection.
    Other,
    /// A program without an icon of its own.
    Program,
    Plus,
    Edit,
    Trash,
    Folder,
    Warning,
    Check,
    ArrowRight,
    Search,
    Eye,
    /// An eye struck through.
    EyeOff,
    Pause,
    /// Goes on after [`Pause`](Self::Pause).
    Play,
    /// The settings.
    Gear,
}

impl Glyph {
    pub const ALL: [Glyph; 18] = [
        Glyph::Ethernet,
        Glyph::WiFi,
        Glyph::Phone,
        Glyph::Other,
        Glyph::Program,
        Glyph::Plus,
        Glyph::Edit,
        Glyph::Trash,
        Glyph::Folder,
        Glyph::Warning,
        Glyph::Check,
        Glyph::ArrowRight,
        Glyph::Search,
        Glyph::Eye,
        Glyph::EyeOff,
        Glyph::Pause,
        Glyph::Play,
        Glyph::Gear,
    ];
}

pub fn glyph_for(kind: LinkKind) -> Glyph {
    match kind {
        LinkKind::Ethernet => Glyph::Ethernet,
        LinkKind::WiFi => Glyph::WiFi,
        LinkKind::Tether => Glyph::Phone,
        LinkKind::Other => Glyph::Other,
    }
}

/// Paints `glyph` in the largest square centred in `rect`. Crisp at any size
/// and display scaling, as its straight lines are put on whole pixels.
pub fn paint_glyph(painter: &Painter, rect: Rect, glyph: Glyph, color: Color32) {
    painter.extend(glyph_shapes(rect, painter.pixels_per_point(), glyph, color));
}

/// The glyphs are drawn on a square this many units wide.
const GRID: f32 = 16.0;

/// Line width, in pixels, of every glyph in a square `side` pixels wide: 1 at
/// 16 and 20, 2 at 24 and 32. Always whole, or straight lines would blur.
fn stroke_px(side: f32) -> f32 {
    (side * 1.1 / GRID).round().max(1.0)
}

/// Draws in grid units from the centre of the square, x right and y down.
struct Pen {
    /// The centre in pixels, where a line of `width` covers whole pixels.
    centre: Pos2,
    /// Pixels per grid unit.
    unit: f32,
    /// Line width in pixels.
    width: f32,
    pixels_per_point: f32,
    color: Color32,
    shapes: Vec<Shape>,
}

impl Pen {
    /// A distance on the grid as whole pixels. Rounding distances from the
    /// centre, not positions, keeps both halves of a glyph equal.
    fn whole(&self, d: f32) -> f32 {
        (d * self.unit).round()
    }

    /// A point on whole pixels, for the ends of straight lines.
    fn at(&self, (x, y): (f32, f32)) -> Pos2 {
        self.centre + vec2(self.whole(x), self.whole(y))
    }

    /// A point exactly where asked, for slanted lines.
    fn free(&self, (x, y): (f32, f32)) -> Pos2 {
        self.centre + vec2(x, y) * self.unit
    }

    fn points(&self, px: Vec<Pos2>) -> Vec<Pos2> {
        px.into_iter().map(|p| (p.to_vec2() / self.pixels_per_point).to_pos2()).collect()
    }

    fn open(&mut self, px: Vec<Pos2>) {
        let stroke = Stroke::new(self.width / self.pixels_per_point, self.color);
        self.shapes.push(Shape::line(self.points(px), stroke));
    }

    fn closed(&mut self, px: Vec<Pos2>) {
        let stroke = Stroke::new(self.width / self.pixels_per_point, self.color);
        self.shapes.push(Shape::closed_line(self.points(px), stroke));
    }

    /// A horizontal or vertical line that covers the pixels of both ends.
    fn line(&mut self, from: (f32, f32), to: (f32, f32)) {
        let (a, b) = (self.at(from), self.at(to));
        let cap = (b - a).normalized() * self.width / 2.0;
        self.open(vec![a - cap, b + cap]);
    }

    /// A closed outline on whole pixels, its corners rounded by `r` units.
    fn outline(&mut self, corners: &[(f32, f32)], r: f32) {
        let corners: Vec<Pos2> = corners.iter().map(|&c| self.at(c)).collect();
        self.closed(round_corners(&corners, r * self.unit));
    }

    fn arc(&mut self, centre: Pos2, radius: Vec2, from: f32, to: f32) {
        const STEPS: usize = 24;
        let step = (to - from) / STEPS as f32;
        self.open((0..=STEPS).map(|i| centre + radius * Vec2::angled(from + step * i as f32)).collect());
    }

    fn ellipse(&mut self, centre: Pos2, radius: Vec2) {
        self.closed(circle(centre, radius));
    }

    /// A filled dot a little wider than a line.
    fn dot(&mut self, centre: Pos2, radius: f32) {
        let px = circle(centre, Vec2::splat(radius));
        self.shapes.push(Shape::convex_polygon(self.points(px), self.color, Stroke::NONE));
    }
}

fn circle(centre: Pos2, radius: Vec2) -> Vec<Pos2> {
    const STEPS: usize = 40;
    (0..STEPS).map(|i| centre + radius * Vec2::angled(TAU * i as f32 / STEPS as f32)).collect()
}

/// `corners` with each one replaced by a curve that starts `r` before it and
/// ends `r` after it (less on short sides). Sharp corners if `r` is 0.
fn round_corners(corners: &[Pos2], r: f32) -> Vec<Pos2> {
    const STEPS: usize = 5;
    if r <= 0.0 {
        return corners.to_vec(); // egui cannot join repeated points
    }
    let n = corners.len();
    let mut out = Vec::with_capacity(n * (STEPS + 1));
    for (i, &c) in corners.iter().enumerate() {
        let toward = |other: Pos2| {
            let d = other - c;
            c + d.normalized() * r.min(d.length() / 2.0)
        };
        let (a, b) = (toward(corners[(i + n - 1) % n]), toward(corners[(i + 1) % n]));
        out.extend((0..=STEPS).map(|s| {
            let t = s as f32 / STEPS as f32;
            a.lerp(c, t).lerp(c.lerp(b, t), t)
        }));
    }
    out
}

fn glyph_shapes(rect: Rect, pixels_per_point: f32, glyph: Glyph, color: Color32) -> Vec<Shape> {
    let side = (rect.width().min(rect.height()) * pixels_per_point).round();
    if !side.is_finite() || side < 1.0 {
        return Vec::new();
    }
    let width = stroke_px(side);
    let min = rect.center().to_vec2() * pixels_per_point - Vec2::splat(side / 2.0);
    // A line of odd width is sharp around the middle of a pixel, one of even
    // width around the border between two.
    let middle = if width % 2.0 == 1.0 { (side / 2.0).floor() + 0.5 } else { (side / 2.0).round() };
    let centre = pos2(min.x.round() + middle, min.y.round() + middle);
    let mut pen = Pen { centre, unit: side / GRID, width, pixels_per_point, color, shapes: Vec::new() };
    let p = &mut pen;
    match glyph {
        // A network socket: the notch of the plug's clip below, contacts above.
        Glyph::Ethernet => {
            let socket =
                [(-6.0, -5.0), (6.0, -5.0), (6.0, 3.0), (3.0, 3.0), (3.0, 5.0), (-3.0, 5.0), (-3.0, 3.0), (-6.0, 3.0)];
            p.outline(&socket, 0.0);
            for x in [-3.0, 0.0, 3.0] {
                p.line((x, -5.0), (x, -2.0));
            }
        }
        Glyph::WiFi => {
            let source = p.at((0.0, 4.5));
            for r in [3.5, 6.5, 9.5] {
                let radius = Vec2::splat(p.whole(r));
                p.arc(source, radius, -FRAC_PI_2 - 0.75, -FRAC_PI_2 + 0.75);
            }
            let r = p.unit * 1.1;
            p.dot(source, r);
        }
        Glyph::Phone => {
            p.outline(&[(-4.0, -6.0), (4.0, -6.0), (4.0, 6.0), (-4.0, 6.0)], 1.5);
            p.line((-1.0, 3.5), (1.0, 3.5));
        }
        // A globe.
        Glyph::Other => {
            let (c, r) = (p.centre, p.whole(6.0));
            p.ellipse(c, Vec2::splat(r));
            let rx = p.whole(2.6);
            p.ellipse(c, vec2(rx, r));
            p.line((-6.0, 0.0), (6.0, 0.0));
        }
        // A window with a title bar.
        Glyph::Program => {
            p.outline(&[(-6.0, -5.0), (6.0, -5.0), (6.0, 5.0), (-6.0, 5.0)], 1.5);
            p.line((-6.0, -2.0), (6.0, -2.0));
        }
        Glyph::Plus => {
            p.line((-5.0, 0.0), (5.0, 0.0));
            p.line((0.0, -5.0), (0.0, 5.0));
        }
        // A pencil, its tip at the lower left.
        Glyph::Edit => {
            let body = [(-5.5, 5.5), (-4.7, 2.2), (2.8, -5.3), (5.3, -2.8), (-2.2, 4.7)].map(|c| p.free(c));
            p.closed(round_corners(&body, p.unit * 0.6));
            let band = [(0.7, -3.2), (3.2, -0.7)].map(|c| p.free(c));
            p.open(band.to_vec());
        }
        Glyph::Trash => {
            p.line((-6.0, -4.0), (6.0, -4.0));
            let handle = [(-2.0, -4.0), (-2.0, -6.0), (2.0, -6.0), (2.0, -4.0)].map(|c| p.at(c));
            p.open(handle.to_vec());
            let can = [(-4.0, -4.0), (-4.0, 6.0), (4.0, 6.0), (4.0, -4.0)].map(|c| p.at(c));
            p.open(can.to_vec());
            for x in [-1.5, 1.5] {
                p.line((x, -1.0), (x, 3.0));
            }
        }
        Glyph::Folder => {
            let folder = [(-6.0, -5.0), (-1.5, -5.0), (0.5, -3.0), (6.0, -3.0), (6.0, 5.0), (-6.0, 5.0)];
            p.outline(&folder, 1.0);
        }
        Glyph::Warning => {
            p.outline(&[(0.0, -6.0), (6.5, 5.0), (-6.5, 5.0)], 1.5);
            p.line((0.0, -2.5), (0.0, 0.5));
            let (c, r) = (p.at((0.0, 3.0)), p.width * 0.6);
            p.dot(c, r);
        }
        Glyph::Check => {
            let tick = [(-5.5, 0.5), (-2.0, 4.0), (5.5, -4.0)].map(|c| p.free(c));
            p.open(tick.to_vec());
        }
        Glyph::ArrowRight => {
            p.line((-6.0, 0.0), (5.5, 0.0));
            let head = [(1.5, -4.5), (6.0, 0.0), (1.5, 4.5)].map(|c| p.free(c));
            p.open(head.to_vec());
        }
        Glyph::Search => {
            let (c, r) = (p.at((-1.0, -1.0)), p.whole(4.5));
            p.ellipse(c, Vec2::splat(r));
            let rim = c + Vec2::splat(r * std::f32::consts::FRAC_1_SQRT_2);
            let end = p.free((6.0, 6.0));
            p.open(vec![rim, end]);
        }
        Glyph::Pause => {
            for x in [-3.0, 3.0] {
                p.line((x, -5.0), (x, 5.0));
            }
        }
        // Eight teeth around a hole.
        Glyph::Gear => {
            const TEETH: usize = 8;
            let step = TAU / TEETH as f32;
            let outline: Vec<Pos2> = (0..TEETH)
                .flat_map(|i| {
                    let a = step * i as f32 - FRAC_PI_2;
                    [(a - 0.2, 6.6), (a + 0.2, 6.6), (a + step / 2.0 - 0.25, 4.9), (a + step / 2.0 + 0.25, 4.9)]
                })
                .map(|(angle, r)| p.free((r * angle.cos(), r * angle.sin())))
                .collect();
            p.closed(outline);
            let (c, r) = (p.centre, p.unit * 2.1);
            p.ellipse(c, Vec2::splat(r));
        }
        Glyph::Play => {
            let triangle = [(-3.5, -5.5), (5.5, 0.0), (-3.5, 5.5)].map(|c| p.free(c));
            p.closed(round_corners(&triangle, p.unit * 0.8));
        }
        Glyph::Eye | Glyph::EyeOff => {
            // Two arcs that meet in the corners of the eye.
            let lid = |side: f32| (0..=16).map(move |i| i as f32 / 16.0).map(move |t| (14.0 * t - 7.0, side * 4.4 * (TAU / 2.0 * t).sin()));
            let outline: Vec<Pos2> = lid(-1.0).chain(lid(1.0).rev().skip(1).take(15)).map(|c| p.free(c)).collect();
            p.closed(outline);
            let (c, r) = (p.centre, p.unit * 2.0);
            p.ellipse(c, Vec2::splat(r));
            if glyph == Glyph::EyeOff {
                let strike = [(-5.5, -5.5), (5.5, 5.5)].map(|c| p.free(c));
                p.open(strike.to_vec());
            }
        }
    }
    pen.shapes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    #[test]
    fn bgra_with_alpha_is_swapped_to_rgba() {
        assert_eq!(to_rgba(&[1, 2, 3, 200, 4, 5, 6, 0], None), vec![3, 2, 1, 200, 6, 5, 4, 0]);
    }

    #[test]
    fn without_alpha_the_mask_decides() {
        let bgra = [1, 2, 3, 0, 4, 5, 6, 0];
        let mask = [0, 0, 0, 0, 255, 255, 255, 0];
        assert_eq!(to_rgba(&bgra, Some(&mask)), vec![3, 2, 1, 255, 6, 5, 4, 0]);
        assert_eq!(to_rgba(&bgra, None), vec![3, 2, 1, 255, 6, 5, 4, 255], "no mask: opaque");
    }

    fn notepad() -> PathBuf {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\notepad.exe")
    }

    #[test]
    fn exe_icon_of_notepad_is_32x32_rgba() {
        let icon = shell_icon(&notepad(), 32).expect("icon");
        assert_eq!((icon.width, icon.height), (32, 32));
        assert_eq!(icon.pixels.len(), 32 * 32 * 4);
        assert!(icon.pixels.as_chunks::<4>().0.iter().any(|p| p[3] > 0), "not fully transparent");
    }

    #[test]
    fn a_small_size_gives_the_small_icon() {
        let icon = shell_icon(&notepad(), 16).expect("icon");
        assert_eq!((icon.width, icon.height), (16, 16));
        assert_eq!(icon.pixels.len(), 16 * 16 * 4);
    }

    #[test]
    fn every_spelling_of_a_path_has_the_icon() {
        let plain = notepad().to_str().unwrap().to_string();
        let want = shell_icon(&notepad(), 32);
        assert!(want.is_some());
        let slashes = plain.replace('\\', "/");
        let mixed = plain.replacen('\\', "/", 1);
        for path in [slashes.clone(), mixed, format!(r"\\?\{plain}"), format!("//?/{slashes}")] {
            assert_eq!(shell_icon(Path::new(&path), 32), want, "{path}");
        }
    }

    #[test]
    fn shell_paths_are_plain_windows_paths() {
        for (path, want) in [
            (r"C:\a\b.exe", r"C:\a\b.exe"),
            ("C:/a/b.exe", r"C:\a\b.exe"),
            (r"\\?\C:\a\b.exe", r"C:\a\b.exe"),
            (r"\\?\UNC\server\share\b.exe", r"\\server\share\b.exe"),
            ("//?/unc/server/share/b.exe", r"\\server\share\b.exe"),
            (r"\\server\share\b.exe", r"\\server\share\b.exe"),
            // No plain spelling: left alone.
            (r"\\?\Volume{1}\b.exe", r"\\?\Volume{1}\b.exe"),
        ] {
            assert_eq!(shell_path(Path::new(path)), Path::new(want), "{path}");
        }
    }

    #[test]
    fn exe_icon_of_missing_path_is_none() {
        assert_eq!(shell_icon(Path::new(r"C:\definitely\not\here.exe"), 32), None);
    }

    /// An extractor that counts its calls and answers once `go` is sent to.
    fn gated(icon: Option<Rgba>) -> (IconCache, Arc<AtomicUsize>, crossbeam_channel::Sender<()>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let (go, gate) = crossbeam_channel::unbounded();
        let counter = calls.clone();
        let cache = IconCache::with_extractor(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            let _ = gate.recv_timeout(Duration::from_secs(10));
            icon.clone()
        });
        (cache, calls, go)
    }

    fn settle(cache: &IconCache) {
        let end = Instant::now() + Duration::from_secs(10);
        while cache.loading() {
            assert!(Instant::now() < end, "the icons never arrived");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn icon_cache_remembers_failures() {
        let (mut cache, calls, go) = gated(None);
        let ctx = egui::Context::default();
        let path = Path::new(r"C:\gone\App.exe");
        assert!(cache.get(&ctx, path).is_none());
        assert!(cache.get(&ctx, path).is_none(), "asked again while loading");
        go.send(()).unwrap();
        settle(&cache);
        assert!(cache.get(&ctx, path).is_none());
        assert!(cache.get(&ctx, Path::new("c:/gone/app.EXE")).is_none(), "another spelling of the same path");
        assert!(!cache.loading());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn every_spelling_shares_one_entry() {
        let (mut cache, calls, go) = gated(None);
        let ctx = egui::Context::default();
        for path in [r"C:\a.exe", "c:/A.exe", r"\\?\C:\a.exe", r"\\s\d\a.exe", r"\\?\UNC\s\d\a.exe", "//S/d/a.exe"] {
            cache.get(&ctx, Path::new(path));
        }
        drop(go);
        settle(&cache);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn retry_failed_forgets_failures_only() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let mut cache = IconCache::with_extractor(move |path| {
            let first = counter.fetch_add(1, Ordering::SeqCst) < 2;
            (path.ends_with("good.exe") || !first).then(one_pixel)
        });
        let ctx = egui::Context::default();
        let (good, bad) = (Path::new(r"C:\good.exe"), Path::new(r"C:\bad.exe"));
        cache.get(&ctx, good);
        cache.get(&ctx, bad);
        settle(&cache);
        // The failure has arrived, but no `get` has seen it yet.
        cache.retry_failed();
        assert!(cache.get(&ctx, good).is_some());
        assert!(cache.get(&ctx, bad).is_none());
        settle(&cache);
        assert!(cache.get(&ctx, bad).is_some(), "asked again, and there now");
        cache.retry_failed();
        assert!(cache.get(&ctx, good).is_some() && cache.get(&ctx, bad).is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn retry_failed_leaves_loading_icons_alone() {
        let (mut cache, calls, go) = gated(None);
        let ctx = egui::Context::default();
        cache.get(&ctx, Path::new(r"C:\a.exe"));
        cache.retry_failed();
        cache.get(&ctx, Path::new(r"C:\a.exe"));
        drop(go);
        settle(&cache);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    fn one_pixel() -> Rgba {
        Rgba { width: 1, height: 1, pixels: vec![255; 4] }
    }

    /// A cache whose icons come at once, and the count of extractions.
    fn counting() -> (IconCache, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let cache = IconCache::with_extractor(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Some(one_pixel())
        });
        (cache, calls)
    }

    /// Draws one frame with the icons of these programs; how many it had.
    fn draw(cache: &mut IconCache, ctx: &egui::Context, programs: impl IntoIterator<Item = usize>) -> usize {
        ctx.begin_pass(egui::RawInput::default());
        let ready = programs.into_iter().filter(|i| cache.get(ctx, Path::new(&format!(r"C:\{i}.exe"))).is_some()).count();
        ctx.end_pass().textures_delta.clear();
        ready
    }

    #[test]
    fn the_cache_drops_the_icons_longest_out_of_sight() {
        let (mut cache, calls) = counting();
        let ctx = egui::Context::default();
        draw(&mut cache, &ctx, 0..MAX_ICONS);
        settle(&cache);
        assert_eq!(draw(&mut cache, &ctx, 0..100), 100);
        // Ten new ones push out ten of those not drawn since the first frame.
        draw(&mut cache, &ctx, (0..10).chain(MAX_ICONS..MAX_ICONS + 10));
        settle(&cache);
        assert_eq!(draw(&mut cache, &ctx, 0..10), 10);
        assert_eq!(cache.slots.len(), MAX_ICONS);
        assert_eq!(draw(&mut cache, &ctx, (0..100).chain(MAX_ICONS..MAX_ICONS + 10)), 110);
        assert_eq!(calls.load(Ordering::SeqCst), MAX_ICONS + 10);
    }

    #[test]
    fn more_icons_on_screen_than_the_limit_all_stay() {
        let (mut cache, calls) = counting();
        let ctx = egui::Context::default();
        let many = MAX_ICONS + 50;
        draw(&mut cache, &ctx, 0..many);
        settle(&cache);
        for _ in 0..5 {
            assert_eq!(draw(&mut cache, &ctx, 0..many), many);
        }
        // Frames that draw no icons (the window is hidden) do not age them,
        // and neither does a new one at the top of the list.
        for _ in 0..5 {
            draw(&mut cache, &ctx, []);
        }
        assert_eq!(draw(&mut cache, &ctx, [many].into_iter().chain(0..many)), many);
        settle(&cache);
        assert_eq!(draw(&mut cache, &ctx, 0..=many), many + 1);
        assert_eq!(calls.load(Ordering::SeqCst), many + 1);
    }

    #[test]
    fn icon_cache_keeps_one_texture_per_path() {
        let (mut cache, calls, go) = gated(Some(Rgba { width: 2, height: 1, pixels: vec![255; 8] }));
        let ctx = egui::Context::default();
        let path = Path::new(r"C:\a.exe");
        assert!(cache.get(&ctx, path).is_none(), "not ready on the first frame");
        go.send(()).unwrap();
        settle(&cache);
        let first = cache.get(&ctx, path).expect("texture");
        assert_eq!(first.resolution(), [2, 1]);
        assert_eq!(cache.get(&ctx, path).expect("texture").id(), first.id());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_long_list_does_not_wait_for_a_stuck_icon() {
        // The gate stays shut: were `get` to extract, this would take minutes.
        let (mut cache, _, go) = gated(None);
        let ctx = egui::Context::default();
        let start = Instant::now();
        for i in 0..200 {
            assert!(cache.get(&ctx, Path::new(&format!(r"C:\p{i}.exe"))).is_none());
        }
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
        assert!(cache.loading());
        drop(go);
    }

    #[test]
    fn a_panic_costs_one_icon_only() {
        let mut cache = IconCache::with_extractor(|path| {
            if path.ends_with("bad.exe") {
                std::panic::resume_unwind(Box::new("test"));
            }
            Some(Rgba { width: 1, height: 1, pixels: vec![255; 4] })
        });
        let ctx = egui::Context::default();
        let (bad, good) = (Path::new(r"C:\bad.exe"), Path::new(r"C:\good.exe"));
        assert!(cache.get(&ctx, bad).is_none() && cache.get(&ctx, good).is_none());
        settle(&cache);
        assert!(cache.get(&ctx, bad).is_none());
        assert!(cache.get(&ctx, good).is_some());
    }

    #[test]
    fn icons_can_be_read_on_several_threads_at_once() {
        let threads: Vec<_> = (0..8).map(|i| std::thread::spawn(move || shell_icon(&notepad(), 16 + 16 * (i % 2)))).collect();
        for t in threads {
            assert!(t.join().unwrap().is_some());
        }
    }

    #[test]
    fn glyph_for_maps_every_link_kind() {
        assert_eq!(glyph_for(LinkKind::Ethernet), Glyph::Ethernet);
        assert_eq!(glyph_for(LinkKind::WiFi), Glyph::WiFi);
        assert_eq!(glyph_for(LinkKind::Tether), Glyph::Phone);
        assert_eq!(glyph_for(LinkKind::Other), Glyph::Other);
    }

    #[test]
    fn glyphs_share_a_stroke_and_fill_the_same_area() {
        for ppp in [1.0, 1.25, 1.5, 2.0] {
            for size in [16.0, 24.0, 32.0] {
                let rect = Rect::from_min_size(pos2(10.3, 20.7), vec2(size, size));
                let width = stroke_px((size * ppp).round()) / ppp;
                for glyph in Glyph::ALL {
                    let shapes = glyph_shapes(rect, ppp, glyph, Color32::WHITE);
                    let mut ink = Rect::NOTHING;
                    for s in &shapes {
                        let Shape::Path(p) = s else { panic!("{glyph:?}: {s:?}") };
                        if p.fill == Color32::TRANSPARENT {
                            assert_eq!(p.stroke.width, width, "{glyph:?} at {size} x{ppp}");
                        }
                        // egui gives a side without length no direction,
                        // and paints the corners there in the wrong place.
                        let sides = p.points.windows(2).map(|w| w[0].distance(w[1]));
                        assert!(sides.into_iter().all(|d| d > 0.01), "{glyph:?} at {size} x{ppp} repeats a point");
                        ink |= Rect::from_points(&p.points);
                    }
                    // Half a pixel of snapping; the stroke's own half width.
                    let slack = 1.0 / ppp + width / 2.0;
                    assert!(rect.expand(0.5 / ppp).contains_rect(ink), "{glyph:?} at {size} x{ppp}: {ink:?}");
                    let longest = ink.width().max(ink.height());
                    assert!(longest >= size * 0.62 - slack, "{glyph:?} at {size} x{ppp} is small: {longest}");
                }
            }
        }
    }

    #[test]
    fn a_rect_without_area_paints_nothing() {
        for rect in [Rect::NOTHING, Rect::from_min_size(pos2(5.0, 5.0), vec2(0.0, 9.0)), Rect::EVERYTHING] {
            assert!(glyph_shapes(rect, 1.0, Glyph::Plus, Color32::WHITE).is_empty(), "{rect:?}");
        }
    }
}
