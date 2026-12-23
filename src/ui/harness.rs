//! For tests: the window drawn without a window.

use crate::apps::App;
use crate::config::{Config, Rule, Target};
use crate::links::{Link, LinkId, LinkKind, Throughput};
use crate::procs::RunningProgram;
use crate::ui::hues::LinkHues;
use crate::ui::icons::IconCache;
use crate::ui::model::{Severity, SpeedHistory, Status};
use crate::ui::notices::Notices;
use crate::ui::theme;
use crate::ui::views::{UiAction, ViewState, WindowState, main_window};
use crate::usage::AppUse;
use eframe::egui::{self, Event, Key, PointerButton, Pos2, RawInput, Rect, Shape, epaint::ClippedShape, pos2};
use std::collections::HashMap;
use std::time::Duration;

pub fn link(n: u32, name: &str, up: bool) -> Link {
    Link {
        id: LinkId(format!("{{{n}}}")),
        name: name.into(),
        kind: LinkKind::WiFi,
        if_index: n,
        v4: up.then(|| std::net::Ipv4Addr::new(192, 168, 100, 200)),
        v4_prefix: 24,
        v6: None,
        v6_other: Vec::new(),
        has_gateway: up,
        up,
        is_default: n == 1,
    }
}

pub fn rule(program: &str, target: Target) -> Rule {
    Rule::new(program, target)
}

/// Running programs with these names, as the panel for a new rule lists them.
pub fn programs<S: AsRef<str>>(names: impl IntoIterator<Item = S>) -> Vec<App> {
    let program = |n: &str| RunningProgram { path: format!(r"C:\p\{n}").into(), name: n.into() };
    names.into_iter().map(|n| program(n.as_ref()).into()).collect()
}

/// Rules of one.exe, to link 1, and of two.exe, to one that is gone.
pub fn two_rules() -> Vec<Rule> {
    let to = |n: u32| Target::Link(LinkId(format!("{{{n}}}")));
    vec![rule(r"C:\a\one.exe", to(1)), rule(r"C:\a\two.exe", to(77))]
}

/// The window without a window: draws frames and clicks on texts.
pub struct Harness {
    pub ctx: egui::Context,
    pub size: [f32; 2],
    pub links: Vec<Link>,
    pub config: Config,
    pub notices: Notices,
    pub window: WindowState,
    /// What the panel for a new rule lists.
    pub apps: Vec<App>,
    /// Programs have no icon of their own here; see `IconCache`.
    pub icons: IconCache,
    pub status: Status,
    pub phone_used: Option<u64>,
    pub phone_apps: Vec<AppUse>,
    pub file_dialog: bool,
    pub newer: Option<crate::update::Version>,
    pub throughput: HashMap<LinkId, Throughput>,
    pub history: SpeedHistory,
    pub hues: LinkHues,
    /// The time of the last frame, in seconds.
    pub time: f64,
    /// When the last frame asked to be drawn again.
    pub repaint_after: Duration,
    /// What was copied to the clipboard.
    pub copied: Vec<String>,
    /// What the window was told to do.
    pub commands: Vec<egui::ViewportCommand>,
    /// What the last frame told screen readers.
    tree: Option<egui::accesskit::TreeUpdate>,
}

impl Harness {
    pub fn new(size: [f32; 2], links: Vec<Link>, rules: Vec<Rule>) -> Harness {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        theme::apply(&ctx, true);
        theme::apply(&ctx, false);
        let config = Config { rules, ..Default::default() };
        let mut window = WindowState::default();
        window.running = Some(Vec::new());
        window.input.is_down = |_| false;
        window.input.double_click_time = || 0.5;
        Harness {
            ctx,
            size,
            links,
            config,
            notices: Notices::default(),
            window,
            apps: Vec::new(),
            icons: IconCache::with_extractor(|_| None),
            status: Status::RoutingOn,
            phone_used: None,
            phone_apps: Vec::new(),
            file_dialog: false,
            newer: None,
            throughput: HashMap::new(),
            history: SpeedHistory::new(),
            hues: LinkHues::default(),
            time: 0.0,
            repaint_after: Duration::ZERO,
            copied: Vec::new(),
            commands: Vec::new(),
            tree: None,
        }
    }

    pub fn frame(&mut self, events: Vec<Event>) -> (Vec<UiAction>, Vec<ClippedShape>) {
        let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, self.size.into()));
        let mut actions = Vec::new();
        self.hues.assign(&self.links, &self.config);
        self.time += 1.0 / 60.0;
        let mut input = RawInput { screen_rect, events, time: Some(self.time), ..Default::default() };
        self.window.filter_input(&self.config, &self.notices, &mut input);
        let out = self.ctx.clone().run_ui(input, |ui| {
            let state = ViewState {
                links: &self.links,
                throughput: &self.throughput,
                history: &self.history,
                config: &self.config,
                hues: &self.hues,
                notices: &self.notices,
                status: self.status,
                phone_used: self.phone_used,
                phone_apps: &self.phone_apps,
                file_dialog: self.file_dialog,
                version: "1.2.3",
                newer: self.newer,
            };
            actions.extend(main_window(ui, &state, &mut self.icons, &mut self.window));
        });
        let shapes = out.shapes.clone();
        self.repaint_after = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        self.commands.extend(out.viewport_output[&egui::ViewportId::ROOT].commands.iter().cloned());
        self.tree = out.platform_output.accesskit_update.clone();
        for command in &out.platform_output.commands {
            if let egui::OutputCommand::CopyText(text) = command {
                self.copied.push(text.clone());
            }
        }
        out.drop_without_applying_deltas();
        (actions, shapes)
    }

    /// Does what the app does with `actions`, as far as rules go.
    pub fn react(&mut self, actions: Vec<UiAction>) -> Vec<UiAction> {
        for action in &actions {
            match *action {
                UiAction::AddRule => self.window.add_rule(self.apps.clone(), &mut self.icons),
                UiAction::EditRule(i) => self.window.edit_rule(i, &self.config.rules),
                UiAction::SaveRule => {
                    if let Err(text) = self.window.save_rule(&mut self.config, &self.links) {
                        self.notices.push(text, Severity::Warning);
                    }
                }
                UiAction::DismissNotice(id) => self.notices.dismiss(id),
                UiAction::DeleteRule(i) => drop(self.config.rules.remove(i)),
                UiAction::PauseRule(i, paused) => self.config.rules[i].paused = paused,
                UiAction::UseLink(i, link) => self.window.use_link(i, &self.links[link], &mut self.config),
                UiAction::AddRuleFor(i) => self.window.add_rule_for(i),
                UiAction::SwitchRule(i, link) => self.config.rules[i].target = Target::Link(self.links[link].id.clone()),
                UiAction::SetAntiCheat(on) => self.config.anticheat_mode = on,
                UiAction::SetMainLink(i) => self.config.main_link = Some(self.links[i].id.clone()),
                UiAction::ClearMainLink => self.config.main_link = None,
                _ => {}
            }
        }
        actions
    }

    /// Every text drawn, with its place.
    pub fn texts(&mut self) -> Vec<(String, Rect)> {
        self.frame(Vec::new());
        let (_, shapes) = self.frame(Vec::new());
        shapes
            .into_iter()
            .filter_map(|s| match s.shape {
                Shape::Text(t) => Some((t.galley.text().to_string(), t.visual_bounding_rect())),
                _ => None,
            })
            .collect()
    }

    /// One more second of traffic, the same on every link.
    pub fn speeds(&mut self, down_bps: u64, up_bps: u64) {
        let tp = Throughput { down_bps, up_bps, ..Default::default() };
        self.throughput = self.links.iter().map(|l| (l.id.clone(), tp)).collect();
        self.history.push(&self.throughput);
    }

    /// The places of every text reading `text`.
    pub fn places(&mut self, text: &str) -> Vec<Rect> {
        self.texts().into_iter().filter(|(t, _)| t == text).map(|(_, r)| r).collect()
    }

    /// Clicks the `nth` text reading `label` and returns the actions.
    pub fn click(&mut self, label: &str, nth: usize) -> Vec<UiAction> {
        let pos = self.texts().into_iter().filter(|(t, _)| t == label).nth(nth).expect(label).1.center();
        self.click_at(pos)
    }

    /// Everything with a name for screen readers, with its place, from the
    /// top down.
    pub fn nodes(&mut self) -> Vec<(String, Rect)> {
        self.frame(Vec::new());
        self.frame(Vec::new());
        let nodes = self.tree.iter().flat_map(|t| &t.nodes);
        let mut out: Vec<(String, Rect)> = nodes
            .filter_map(|(_, n)| {
                let b = n.bounds()?;
                let rect = Rect::from_min_max(pos2(b.x0 as f32, b.y0 as f32), pos2(b.x1 as f32, b.y1 as f32));
                // A plain text is the value of its node, not its label.
                Some((n.label().or(n.value())?.to_string(), rect))
            })
            .collect();
        out.sort_by(|(_, a), (_, b)| a.top().total_cmp(&b.top()).then(a.left().total_cmp(&b.left())));
        out
    }

    /// The place of the one control or text that screen readers call `label`.
    /// With the panel open that is one in the panel, if there is one.
    pub fn node(&mut self, label: &str) -> Rect {
        let nodes = self.nodes();
        let mut found: Vec<Rect> = nodes.into_iter().filter(|(l, _)| l == label).map(|(_, r)| r).collect();
        if found.len() > 1 && self.window.editor.is_some() {
            let enabled = self.tree.iter().flat_map(|t| &t.nodes).filter(|(_, n)| !n.is_disabled());
            let enabled = enabled.filter(|(_, n)| n.label().or(n.value()) == Some(label)).filter_map(|(_, n)| n.bounds());
            let lefts_and_tops: Vec<(f64, f64)> = enabled.map(|b| (b.x0, b.y0)).collect();
            found.retain(|r| lefts_and_tops.contains(&(r.left().into(), r.top().into())));
        }
        assert_eq!(found.len(), 1, "{label}");
        found[0]
    }

    /// All that can be seen, pointed at for a tooltip, read by a screen
    /// reader or copied, as one text.
    pub fn everything(&mut self) -> String {
        let mut out = String::new();
        let note = |h: &mut Harness, out: &mut String| {
            for (text, _) in h.texts() {
                *out += &format!("{text}\n");
            }
            *out += &format!("{:?}\n", h.tree);
        };
        note(self, &mut out);
        let places: Vec<Rect> = self.nodes().into_iter().map(|(_, r)| r).chain(self.texts().into_iter().map(|(_, r)| r)).collect();
        let button = |pos, pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Default::default() };
        for rect in places {
            self.frame(vec![Event::PointerMoved(rect.center())]);
            for _ in 0..40 {
                self.frame(Vec::new()); // the tooltip's delay
            }
            note(self, &mut out);
            // Select the text there with the mouse, if it can be, and copy it.
            let (from, to) = (rect.left_center() + egui::vec2(1.0, 0.0), rect.right_center() - egui::vec2(1.0, 0.0));
            self.frame(vec![Event::PointerMoved(from)]);
            self.frame(vec![button(from, true)]);
            self.frame(vec![Event::PointerMoved(to)]);
            self.frame(vec![Event::Copy]);
            // Let go elsewhere, so as not to click anything.
            self.frame(vec![Event::PointerMoved(pos2(1.0, 1.0)), button(pos2(1.0, 1.0), false)]);
        }
        out + &self.copied.join("\n")
    }

    /// The name of what has the keyboard focus.
    pub fn focused(&self) -> Option<String> {
        let tree = self.tree.as_ref()?;
        let (_, node) = tree.nodes.iter().find(|(id, _)| *id == tree.focus)?;
        node.label().map(Into::into)
    }

    /// What shows on hover at `at`.
    pub fn tooltip(&mut self, at: Rect) -> Vec<String> {
        let before: Vec<String> = self.texts().into_iter().map(|(t, _)| t).collect();
        self.frame(vec![Event::PointerMoved(at.center())]);
        for _ in 0..60 {
            self.frame(Vec::new());
        }
        let now = self.texts().into_iter().map(|(t, _)| t);
        let new = now.filter(|t| !before.contains(t)).collect();
        self.frame(vec![Event::PointerGone]);
        new
    }

    pub fn press(&mut self, key: Key) -> Vec<UiAction> {
        let mut out = self.key(key, true);
        out.extend(self.key(key, false));
        out
    }

    /// Presses `key` together with `modifiers`.
    pub fn shortcut(&mut self, modifiers: egui::Modifiers, key: Key) -> Vec<UiAction> {
        let event = |pressed| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers };
        let mut out = self.frame(vec![event(true)]).0;
        out.extend(self.frame(vec![event(false)]).0);
        out
    }

    /// One frame, in which `key` goes down or up.
    pub fn key(&mut self, key: Key, pressed: bool) -> Vec<UiAction> {
        self.frame(vec![Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Default::default() }]).0
    }

    /// What a screen reader does to press the button called `label`.
    pub fn invoke(&mut self, label: &str) -> Vec<UiAction> {
        use egui::accesskit::{Action, ActionRequest, TreeId};
        self.node(label);
        let nodes = &self.tree.as_ref().expect("drawn").nodes;
        let target_node = nodes.iter().find(|(_, n)| n.label() == Some(label)).expect(label).0;
        let request = ActionRequest { action: Action::Click, target_tree: TreeId::ROOT, target_node, data: None };
        self.frame(vec![Event::AccessKitActionRequest(request)]).0
    }

    /// A click of its own, not the second half of a double-click.
    pub fn click_at(&mut self, pos: Pos2) -> Vec<UiAction> {
        self.time += 1.0;
        let button = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let mut out = self.frame(vec![Event::PointerMoved(pos)]).0;
        out.extend(self.frame(vec![button(true)]).0);
        out.extend(self.frame(vec![button(false)]).0);
        out
    }
}
