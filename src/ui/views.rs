//! The window's content, drawn from a [`ViewState`]. Nothing here owns state
//! or talks to the engine: what the user does comes back as [`UiAction`]s.

use crate::apps::App;
use crate::config::{Config, Rule, Target};
use crate::links::{Link, LinkId, Throughput};
use crate::ui::address::Addresses;
use crate::ui::anticheat::mode_card;
use crate::ui::settings::settings_button;
use crate::ui::cards::connections;
use crate::ui::frame;
use crate::ui::hues::LinkHues;
use crate::ui::icons::{Glyph, IconCache};
use crate::ui::input::{InputGuard, Scene};
use crate::ui::logo;
use crate::ui::model::{RemoveQuestion, SpeedHistory, Status};
use crate::ui::notices::{NoticeId, Notices, banner};
use crate::ui::phone::{PhoneDraft, phone_data};
use crate::update::Version;
use crate::usage::AppUse;
use crate::ui::panel::{EditorPanel, PanelAction, editor_panel};
use crate::ui::rules::rules;
use crate::ui::theme::{self, Palette};
use crate::ui::widgets::{icon_button, IconButton, key_pressed, note_focus};
use eframe::egui::{
    self, Align, CentralPanel, Color32, Frame, Key, Layout, Margin, Modifiers, Panel, RawInput, RichText,
    Role, ScrollArea, Sense, Ui, Vec2, WidgetInfo, pos2, vec2,
};
use std::collections::HashMap;

/// Everything the window shows.
pub struct ViewState<'a> {
    pub links: &'a [Link],
    pub throughput: &'a HashMap<LinkId, Throughput>,
    pub history: &'a SpeedHistory,
    pub config: &'a Config,
    /// Up to date with `links` and `config` (see [`LinkHues::assign`]).
    pub hues: &'a LinkHues,
    pub notices: &'a Notices,
    pub status: Status,
    /// Bytes of phone data used this month, if that is of interest.
    pub phone_used: Option<u64>,
    /// What used it, most first. Only needed while [`WindowState::phone_apps`].
    pub phone_apps: &'a [AppUse],
    /// A "Browse…" dialog is open, perhaps from a panel that was closed.
    pub file_dialog: bool,
    pub version: &'a str,
    /// A newer version that is out.
    pub newer: Option<Version>,
}

/// What the window itself remembers between frames. None of it is saved.
#[derive(Debug, Default)]
pub struct WindowState {
    /// The apps to offer that run now, those with a rule too. `None` until
    /// they have been looked for.
    pub running: Option<Vec<App>>,
    /// The open panel that adds or edits a rule. Nothing else in the window
    /// can be used meanwhile.
    pub editor: Option<EditorPanel>,
    /// The rule whose "Remove?" question is open.
    pub confirm_delete: RemoveQuestion,
    /// The question whether to switch Anti-cheat mode is open.
    pub asks_mode: bool,
    /// Open the settings menu at the next frame (for pictures of it).
    pub open_settings: bool,
    /// The open settings for phone data.
    pub phone: Option<PhoneDraft>,
    /// The list of programs that used phone data is open.
    pub phone_apps: bool,
    /// Sees the input before egui does: see [`filter_input`](Self::filter_input).
    pub(super) input: InputGuard,
    open: bool,
    /// Whether IP addresses are shown.
    pub addresses: Addresses,
    /// The button that gets the keyboard focus when it is next drawn.
    pub(super) focus: Option<FocusOn>,
}

/// A button of the main window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FocusOn {
    /// The buttons of the rule with this index, or [`Settings`](Self::Settings)
    /// if there is no such rule.
    Edit(usize),
    Bin(usize),
    /// The gear.
    Settings,
    ModeQuestion,
    PhoneButton,
    PhoneLimit,
}

impl WindowState {
    /// Takes out of `input` what must not act: repeats of a held key, and
    /// clicks meant for what was there before. Call it in `raw_input_hook`
    /// with what is drawn by [`main_window`].
    pub fn filter_input(&mut self, config: &Config, notices: &Notices, input: &mut RawInput) {
        let scene = self.scene(config, notices);
        self.input.filter(&scene, input);
    }

    fn scene(&self, config: &Config, notices: &Notices) -> Scene {
        Scene {
            panel: self.editor.as_ref().map(|p| (p.editor.editing, p.editor.step)),
            list: self.editor.as_ref().map_or(0, |p| p.list),
            question: self.confirm_delete.at(),
            mode: (config.anticheat_mode, self.asks_mode),
            phone: self.phone.is_some(),
            phone_apps: self.phone_apps,
            rules: config.rules.len(),
            running: self.running.iter().flatten().map(|a| a.program.clone()).collect(),
            notices: notices.items().iter().map(|n| n.id()).collect(),
        }
    }

    /// Call it whenever the window is shown, or hidden to the tray: whoever
    /// opens it next finds the addresses hidden again.
    pub fn set_open(&mut self, open: bool) {
        self.open = open;
        if !open {
            self.addresses = Addresses::Hidden;
        }
    }

    /// Whether the window is there, if perhaps minimized, and not only the
    /// tray icon. egui does not know: it calls a hidden window not minimized.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Opens the panel for a new rule, to pick one of `apps` or another.
    pub fn add_rule(&mut self, apps: Vec<App>, icons: &mut IconCache) {
        self.confirm_delete.close();
        // A program's drive may be back since its icon was last asked for.
        icons.retry_failed();
        self.editor = Some(EditorPanel::new_rule(apps));
    }

    /// Opens the panel to pick connections for the running app number `index`.
    pub fn add_rule_for(&mut self, index: usize) {
        self.confirm_delete.close();
        if let Some(app) = self.running.iter().flatten().nth(index) {
            let mut panel = EditorPanel::new_rule(vec![app.clone()]);
            panel.editor.choose_app(app);
            self.editor = Some(panel);
        }
    }

    /// Makes a rule in `config` for the running app number `index`, to use
    /// only `link`.
    pub fn use_link(&self, index: usize, link: &Link, config: &mut Config) {
        let Some(app) = self.running.iter().flatten().nth(index) else { return };
        if app.strict_anticheat && !config.anticheat_mode {
            return;
        }
        crate::ui::model::upsert_rule(config, app.rule(Target::Link(link.id.clone())));
    }

    /// Opens the panel for rule number `index`, if there is one.
    pub fn edit_rule(&mut self, index: usize, rules: &[Rule]) {
        self.confirm_delete.close();
        self.editor = rules.get(index).map(|rule| EditorPanel::edit(index, rule));
    }

    /// Closes the panel and puts its rule into `config`. An error is for the
    /// user to see; nothing has changed then.
    pub fn save_rule(&mut self, config: &mut Config, links: &[Link]) -> Result<(), String> {
        let saved = self.editor.as_ref().map_or(Ok(()), |panel| panel.save(config, links));
        self.close_editor();
        saved
    }

    /// Closes the panel; the focus goes back to the button that opened it.
    fn close_editor(&mut self) {
        if let Some(panel) = self.editor.take() {
            self.focus = Some(panel.editor.editing.map_or(FocusOn::Settings, FocusOn::Edit));
        }
    }
}

/// What the user asked for. Indexes are into the `config.rules` that were
/// drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiAction {
    AddRule,
    EditRule(usize),
    /// Save the rule in the open panel: call [`WindowState::save_rule`].
    SaveRule,
    /// Open a file dialog for a program, then call [`EditorPanel::browsed`].
    BrowseProgram,
    DeleteRule(usize),
    /// Pause the rule, or (`false`) let it work again.
    PauseRule(usize, bool),
    /// Let the rule use the link with this index (the second one) from now
    /// on, also for what runs.
    SwitchRule(usize, usize),
    /// Make a rule for the app with this index in [`WindowState::running`],
    /// to use the link with the second one: call [`WindowState::use_link`].
    UseLink(usize, usize),
    /// Pick several connections for that app: call
    /// [`WindowState::add_rule_for`].
    AddRuleFor(usize),
    DismissNotice(NoticeId),
    SetAutostart(bool),
    SetAntiCheat(bool),
    /// Make the link with this index the default connection.
    SetMainLink(usize),
    /// Let Windows choose the default connection.
    ClearMainLink,
    /// `used` in bytes, if the user corrected it.
    SetPhoneData { limit_gb: Option<u32>, start_day: u8, used: Option<u64> },
    OpenLogFolder,
    /// Open the page where the latest version can be downloaded.
    OpenDownload,
    /// Whether to look for a newer version.
    SetUpdateCheck(bool),
}

/// The window's default and smallest size.
pub const WINDOW_SIZE: [f32; 2] = [760.0, 520.0];
pub const WINDOW_MIN_SIZE: [f32; 2] = [560.0, 400.0];

/// The header's height, and the space above and below what is in it.
const HEADER: f32 = 50.0;
const HEADER_MARGIN: i8 = 10;

/// Space between two sections.
const SECTION_GAP: f32 = 12.0;

/// Draws the whole window. `icons` are the programs' own icons.
pub fn main_window(ui: &mut Ui, s: &ViewState, icons: &mut IconCache, w: &mut WindowState) -> Vec<UiAction> {
    let p = theme::palette(ui.visuals().dark_mode);
    let mut out = Vec::new();
    w.input.drawing(w.scene(s.config, s.notices));
    if let Some(FocusOn::Edit(i) | FocusOn::Bin(i)) = w.focus
        && i >= s.config.rules.len()
    {
        w.focus = Some(FocusOn::Settings);
    }
    // With the panel open its keys are its own.
    if w.editor.is_none() && !ui.ctx().text_edit_focused() && key_pressed(ui, Modifiers::CTRL, Key::N) {
        out.push(UiAction::AddRule);
    }
    if w.editor.is_some() {
        // Not faded: the panel's backdrop dims the window already.
        ui.visuals_mut().disabled_alpha = 1.0;
        ui.disable();
    }
    let bar = |y| Frame::new().fill(p.panel).inner_margin(Margin::symmetric(theme::PAGE_MARGIN, y));
    Panel::top("header").resizable(false).frame(bar(HEADER_MARGIN)).show(ui, |ui| header(ui, s, w, &p, &mut out));
    CentralPanel::default().frame(Frame::new().fill(p.bg)).show(ui, |ui| {
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            Frame::new().inner_margin(Margin::same(theme::PAGE_MARGIN)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let dismissed = banner(ui, s.notices, &p, |text| w.addresses.in_text(text));
                out.extend(dismissed.map(UiAction::DismissNotice));
                mode_card(ui, s, w, &p, &mut out);
                section(ui, "CONNECTIONS", &p, |ui| address_button(ui, &mut w.addresses, &p));
                connections(ui, s, w.addresses, &p, &mut out);
                phone_data(ui, s, icons, w, &p, &mut out);
                ui.add_space(SECTION_GAP - ui.spacing().item_spacing.y);
                section(ui, "APPS", &p, |_| {});
                rules(ui, s, icons, w, &p, &mut out);
            });
        });
    });
    if let Some(panel) = &mut w.editor {
        match editor_panel(ui.ctx(), s, icons, panel, w.addresses, &p) {
            Some(PanelAction::Browse) => out.push(UiAction::BrowseProgram),
            Some(PanelAction::Cancel) => w.close_editor(),
            Some(PanelAction::Save) => out.push(UiAction::SaveRule),
            None => {}
        }
    }
    frame::window_frame(ui.ctx(), HEADER, &p);
    note_focus(ui.ctx());
    out
}

fn header(ui: &mut Ui, s: &ViewState, w: &mut WindowState, p: &Palette, out: &mut Vec<UiAction>) {
    // First, so that what is in the header is above it.
    let bar = ui.max_rect().expand2(vec2(f32::from(theme::PAGE_MARGIN), f32::from(HEADER_MARGIN)));
    frame::title_bar(ui, bar.with_max_y(bar.top() + HEADER));
    ui.horizontal(|ui| {
        ui.set_min_height(HEADER - 2.0 * f32::from(HEADER_MARGIN));
        ui.spacing_mut().item_spacing.x = 10.0;
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::hover());
        logo::paint(ui, rect);
        // Not selectable: as in a title bar, a drag on the name moves the window.
        ui.add(egui::Label::new(RichText::new("LanControl").heading()).selectable(false));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_space(frame::BUTTONS_WIDTH - f32::from(theme::PAGE_MARGIN) + 10.0);
            settings_button(ui, s, w, p, out);
            status_pill(ui, s.status, p);
        });
    });
}

/// The pill's text colour, fill, text and explanation.
fn pill(status: Status, p: &Palette) -> (Color32, Color32, &'static str, &'static str) {
    match status {
        Status::Starting => (p.text_muted, p.card_hover, "Starting…", "LanControl is getting ready to route."),
        Status::RoutingOn => (
            p.ok,
            theme::tint(p.ok, p.panel),
            "Routing on",
            "The programs below use the connections you chose, also those that already run.",
        ),
        Status::NoRules => (
            p.text_muted,
            p.card_hover,
            "No rules",
            "Every program uses Windows' default connection. Add a rule to start routing.",
        ),
        Status::AllPaused => (
            p.text_muted,
            p.card_hover,
            "Rules paused",
            "Every rule is paused, so every program uses Windows' default connection.",
        ),
        Status::SteppedAside => (
            p.warn,
            theme::tint(p.warn, p.panel),
            "Stepped aside",
            "LanControl is not routing, so every program uses Windows' default connection. \
             The log says why. Restart LanControl to try again.",
        ),
        Status::AntiCheat => (
            p.ok,
            theme::tint(p.ok, p.panel),
            "Anti-cheat mode",
            "LanControl routes without its network driver, and the driver is not loaded.",
        ),
        Status::RestartNeeded => (
            p.warn,
            theme::tint(p.warn, p.panel),
            "Restart needed",
            "The network driver is still loaded, by LanControl before or by another program. \
             Restart your PC before you play a game with strict anti-cheat.",
        ),
    }
}

fn status_pill(ui: &mut Ui, status: Status, p: &Palette) {
    let (color, fill, text, hint) = pill(status, p);
    let font = egui::FontId::new(13.0, theme::semibold());
    let galley = ui.painter().layout_no_wrap(text.into(), font, color);
    let size = vec2(galley.size().x + 39.0, 28.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, rect.height() / 2.0, fill);
    ui.painter().circle_filled(pos2(rect.left() + 16.0, rect.center().y), 4.0, color);
    ui.painter().galley(pos2(rect.left() + 26.0, rect.center().y - galley.size().y / 2.0), galley, color);
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, text));
    resp.on_hover_text(hint);
}

/// A section's heading, with room for controls on the right.
fn section(ui: &mut Ui, title: &str, p: &Palette, right: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.set_min_height(28.0);
        ui.label(RichText::new(title).text_style(theme::section_style()).extra_letter_spacing(1.1).color(p.text_muted));
        ui.with_layout(Layout::right_to_left(Align::Center), right);
    });
}

/// Shows or hides all IP addresses. The icon is the state: an eye struck
/// through while they are hidden.
fn address_button(ui: &mut Ui, addresses: &mut Addresses, p: &Palette) {
    let (glyph, tip) = match addresses {
        Addresses::Hidden => (Glyph::EyeOff, "Show IP addresses"),
        Addresses::Shown => (Glyph::Eye, "Hide IP addresses"),
    };
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
    // Its id stays the same, so it keeps the focus when its name changes.
    let id = ui.scope_id().with("addresses");
    if icon_button(ui, id, rect, &IconButton { glyph, tip, label: tip, hover: p.text }, p).clicked() {
        addresses.toggle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::address::MASK;
    use crate::ui::harness::{Harness, link, rule, two_rules};
    use crate::ui::model::Severity;
    use eframe::egui::Key;

    #[test]
    fn controls_report_their_actions() {
        let mut h = Harness::new(WINDOW_SIZE, vec![link(1, "Wi-Fi", true)], two_rules());
        h.invoke("Settings");
        assert_eq!(h.click("+  Add rule", 0), [UiAction::AddRule]);
    }

    #[test]
    fn the_pill_names_the_state_and_only_what_needs_the_user_is_a_warning() {
        let mut h = Harness::new(WINDOW_SIZE, Vec::new(), Vec::new());
        for (status, text) in [
            (Status::Starting, "Starting…"),
            (Status::RoutingOn, "Routing on"),
            (Status::NoRules, "No rules"),
            (Status::AllPaused, "Rules paused"),
            (Status::SteppedAside, "Stepped aside"),
            (Status::AntiCheat, "Anti-cheat mode"),
            (Status::RestartNeeded, "Restart needed"),
        ] {
            h.status = status;
            assert!(h.texts().iter().any(|(t, _)| t == text), "{text}");
            let warns = pill(status, &theme::palette(true)).0 == theme::palette(true).warn;
            assert_eq!(warns, [Status::SteppedAside, Status::RestartNeeded].contains(&status), "{text}");
        }
    }

    const SHOW: &str = "Show IP addresses";
    const HIDE: &str = "Hide IP addresses";

    /// A window with an address wherever one can turn up.
    fn with_addresses() -> (Harness, [&'static str; 4]) {
        let mut links = vec![link(1, "Ethernet", true), link(2, "Wi-Fi", true), link(3, "Guest", true), link(4, "Old", false)];
        links[0].v4 = Some("1.1.1.1".parse().unwrap());
        links[1].v4 = None;
        links[1].v6 = Some("2001:db8:1:2:3:4:5:6".parse().unwrap());
        links[2].has_gateway = false;
        links[3].v4 = Some("10.9.8.7".parse().unwrap());
        let mut h = Harness::new([WINDOW_SIZE[0], 900.0], links, two_rules());
        h.notices.push("Couldn't open (ip.SrcAddr == 1.1.1.1)".into(), Severity::Error);
        h.click("Other adapters (1)", 0);
        (h, ["1.1.1.1", "2001:db8", "192.168.100.200", "10.9.8.7"])
    }

    #[test]
    fn a_hidden_address_is_not_shown_said_or_copied() {
        let (mut h, addresses) = with_addresses();
        let all = h.everything();
        assert!(all.contains("Address hidden") && all.contains("Old  ·  Not connected"), "{all}");
        assert!(h.copied.iter().any(|c| c.contains(MASK)), "copying was tried: {:?}", h.copied);
        for a in addresses {
            assert!(!all.contains(a), "{a}");
        }
        assert_eq!(h.places(MASK).len(), 3);
        let widths: Vec<f32> = h.places(MASK).iter().map(|r| r.width()).collect();
        assert!(widths.iter().all(|w| *w == widths[0]), "{widths:?}");
    }

    #[test]
    fn one_button_shows_and_hides_all_addresses() {
        let (mut h, _) = with_addresses();
        let seen = |h: &mut Harness| {
            let texts = h.texts();
            let count = |a: &str| texts.iter().filter(|(t, _)| t.contains(a)).count();
            [count("1.1.1.1"), count("2001:db8:1:2:3:4:5:6"), count("192.168.100.200"), count(MASK)]
        };
        assert_eq!(seen(&mut h), [0, 0, 0, 4], "on three cards and in the notice");
        let at = h.node(SHOW).center();
        assert_eq!(h.click_at(at), []);
        assert_eq!(seen(&mut h), [2, 1, 1, 0]);
        let at = h.node(HIDE).center();
        h.click_at(at);
        assert_eq!(seen(&mut h), [0, 0, 0, 4]);
    }

    #[test]
    fn hiding_the_window_hides_the_addresses_again() {
        let (mut h, _) = with_addresses();
        let at = h.node(SHOW).center();
        h.click_at(at);
        assert!(h.places(MASK).is_empty());
        h.window.set_open(true);
        assert!(h.window.is_open() && h.places(MASK).is_empty());
        h.window.set_open(false);
        assert!(!h.window.is_open());
        assert_eq!(h.places(MASK).len(), 3);
        h.node(SHOW);
    }

    #[test]
    fn the_address_button_works_from_the_keyboard_and_says_what_it_does() {
        let (mut h, _) = with_addresses();
        let rect = h.node(SHOW);
        assert!(rect.width() >= 28.0 && rect.height() >= 28.0, "{rect:?}");
        assert_eq!(h.tooltip(rect), [SHOW]);
        while h.focused().as_deref() != Some(SHOW) {
            h.press(Key::Tab);
        }
        h.press(Key::Space);
        h.frame(Vec::new());
        assert_eq!(h.focused().as_deref(), Some(HIDE), "it keeps the focus");
        h.press(Key::Enter);
        assert_eq!(h.window.addresses, Addresses::Hidden);
    }

    /// After repeated failures the engine does not start routing again on a
    /// rule change (`engine::MAX_QUICK_TRIPS`); restarting always tries.
    #[test]
    fn the_stepped_aside_hint_promises_only_a_restart() {
        let hint = pill(Status::SteppedAside, &theme::palette(true)).3;
        assert!(hint.contains("Restart LanControl"), "{hint}");
        assert!(!hint.to_lowercase().contains("rule"), "{hint}");
    }

    #[test]
    fn nothing_leaves_the_smallest_window() {
        let long = "An adapter with a very long name that cannot possibly fit its column #12";
        let mut links: Vec<Link> = (1..=9).map(|n| link(n, long, n % 2 == 1)).collect();
        links[0].name = long.repeat(3);
        let all = Target::Combined { links: links.iter().map(|l| l.id.clone()).collect(), sticky_by_destination: true };
        let program = format!(r"C:\x\{}.exe", "long-program-name-".repeat(12));
        let mut h = Harness::new(WINDOW_MIN_SIZE, links, vec![rule(&program, all)]);
        for n in 0..3 {
            h.notices.push(format!("{n} {}", "a notice that needs several lines ".repeat(10)), Severity::Error);
        }
        h.speeds(98_765_432_100, 98_765_432_100);
        for height in [WINDOW_MIN_SIZE[1], 4000.0] {
            h.size[1] = height;
            for (what, rect) in h.texts().into_iter().chain(h.nodes()) {
                assert!(rect.left() >= 0.0 && rect.right() <= WINDOW_MIN_SIZE[0], "{rect:?}: {what}");
            }
        }
    }
}
