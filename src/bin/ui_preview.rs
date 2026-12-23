//! Draws LanControl's window from made-up data, to look at the UI without
//! routing anything: no engine, no WinDivert, no tray icon, no admin rights,
//! and it reads and writes no settings.
//!
//! ```text
//! ui_preview [--dark | --light] [--empty] [--notices] [--many] [--down-rule]
//!            [--long] [--demo] [--zoom 2] [--paused] [--anticheat] [--ask] [--phone] [--apps] [--newer] [--settings] [--confirm] [--show-ip] [--glyphs] [--scroll]
//!            [--editor | --edit N] [--search TEXT] [--program NAME] [--pick N]...
//!            [--size 760x520] [--renderer glow|wgpu|no-glow]
//!            [--screenshot out.png]
//! ui_preview --icon lancontrol.ico
//! ```
//!
//! `--many` adds adapters, some with long names, down or without internet.
//! `--down-rule` gives a connection that is down a rule. `--long` adds
//! a rule with a long program name and many connections. `--paused` adds a rule
//! for a game and pauses another. `--confirm` opens the
//! second rule's "Remove?" question. `--show-ip` shows the IP addresses, which
//! are hidden otherwise, as in the app. `--glyphs` shows all icons and connection
//! colours instead of the window.
//!
//! `--editor` opens the panel for a new rule, with made-up programs, and
//! `--edit` the one for rule number N, the first being 1. `--search` fills in
//! its search box, `--program` picks a program (notepad.exe, say) and goes on
//! to the second step, and each `--pick` clicks connection number N there.
//!
//! With `--screenshot` it saves the window's contents and exits. The data is
//! then frozen and the mouse ignored, so the same arguments give the same
//! picture. `--scroll` first scrolls the page to its end.
//!
//! `--renderer` draws with that one only, and not with the first that works,
//! as the app does. `no-glow` makes the start of glow fail, to see the app's
//! way out of that.
//!
//! `--icon` opens no window: it writes the program's icon, which build.rs puts
//! into lancontrol.exe, from the logo in `src/ui/logo.rs`.

use eframe::egui_glow::HardwareAcceleration;
use eframe::{Renderer, egui};
use lancontrol::apps::{App, Kind};
use lancontrol::config::{Config, Rule, Target};
use lancontrol::engine::RoutingState;
use lancontrol::links::{Link, LinkId, LinkKind, Throughput};
use lancontrol::procs::RunningProgram;
use lancontrol::winupdate;
use lancontrol::ui::hues::LinkHues;
use lancontrol::ui::icons::{Glyph, IconCache, paint_glyph};
use lancontrol::ui::logo;
use lancontrol::ui::model::{self, Severity, SpeedHistory, Status};
use lancontrol::ui::notices::Notices;
use lancontrol::ui::start;
use lancontrol::ui::phone::PhoneDraft;
use lancontrol::usage::AppUse;
use lancontrol::ui::views::{self, UiAction, ViewState, WindowState};
use lancontrol::ui::theme;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const USAGE: &str = "ui_preview [--dark | --light] [--empty] [--notices] [--many] [--down-rule] \
                     [--long] [--demo] [--zoom N] [--paused] [--anticheat] [--ask] [--phone] [--apps] [--newer] [--settings] [--confirm] [--show-ip] [--glyphs] [--scroll] [--size WxH] \
                     [--editor | --edit N] [--search TEXT] [--program NAME] [--pick N]... \
                     [--renderer glow|wgpu|no-glow] [--screenshot FILE.png] | --icon FILE.ico";
/// Frames drawn before the screenshot: fonts and layout settle.
const SETTLE_FRAMES: u32 = 30;
/// And this long after the first frame, for what fades or slides in: one
/// renderer draws the frames much faster than the other.
const SETTLE_TIME: Duration = Duration::from_millis(600);
/// The longest a screenshot waits for the programs' icons.
const ICON_WAIT: Duration = Duration::from_secs(5);
/// A screenshot run that has not finished by then gives up.
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(20);
/// Seed of the made-up speeds.
const SEED: u64 = 7;

/// How to draw.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Draw {
    /// As the app does.
    #[default]
    Auto,
    Glow,
    Wgpu,
    /// As the app does where OpenGL does not work.
    NoGlow,
}

#[derive(Debug, Default, PartialEq)]
struct Args {
    theme: Option<egui::Theme>,
    empty: bool,
    notices: bool,
    many: bool,
    down_rule: bool,
    long: bool,
    demo: bool,
    zoom: Option<f32>,
    paused: bool,
    anticheat: bool,
    ask: bool,
    settings: bool,
    phone: bool,
    apps: bool,
    newer: bool,
    confirm: bool,
    show_ip: bool,
    glyphs: bool,
    scroll: bool,
    editor: bool,
    edit: Option<usize>,
    search: Option<String>,
    program: Option<String>,
    pick: Vec<usize>,
    size: Option<[f32; 2]>,
    click: Option<[f32; 2]>,
    screenshot: Option<PathBuf>,
    icon: Option<PathBuf>,
    renderer: Draw,
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut out = Args::default();
    let mut args = args.into_iter();
    let number = |v: Option<String>| {
        let n = v.and_then(|v| v.parse::<usize>().ok()).filter(|n| *n > 0);
        n.ok_or("--edit and --pick need a number from 1")
    };
    while let Some(a) = args.next() {
        match a.as_str() {
            "--dark" => out.theme = Some(egui::Theme::Dark),
            "--light" => out.theme = Some(egui::Theme::Light),
            "--empty" => out.empty = true,
            "--notices" => out.notices = true,
            "--many" => out.many = true,
            "--down-rule" => out.down_rule = true,
            "--long" => out.long = true,
            "--demo" => out.demo = true,
            "--zoom" => {
                let zoom = args.next().and_then(|v| v.parse().ok()).filter(|z| (0.5..=4.0).contains(z));
                out.zoom = Some(zoom.ok_or("--zoom needs a number from 0.5 to 4")?);
            }
            "--paused" => out.paused = true,
            "--anticheat" => out.anticheat = true,
            "--ask" => out.ask = true,
            "--settings" => out.settings = true,
            "--phone" => out.phone = true,
            "--apps" => out.apps = true,
            "--newer" => out.newer = true,
            "--confirm" => out.confirm = true,
            "--show-ip" => out.show_ip = true,
            "--glyphs" => out.glyphs = true,
            "--scroll" => out.scroll = true,
            "--editor" => out.editor = true,
            "--edit" => out.edit = Some(number(args.next())?),
            "--search" => out.search = Some(args.next().ok_or("--search needs a text")?),
            "--program" => out.program = Some(args.next().ok_or("--program needs a name")?),
            "--pick" => out.pick.push(number(args.next())?),
            "--size" => {
                let v = args.next().ok_or("--size needs WIDTHxHEIGHT")?;
                let size = v.split_once('x').and_then(|(w, h)| Some([w.parse().ok()?, h.parse().ok()?]));
                let size = size.filter(|s: &[f32; 2]| s.iter().all(|n| (100.0..=8000.0).contains(n)));
                out.size = Some(size.ok_or(format!("bad size '{v}', expected e.g. 760x520"))?);
            }
            "--click" => {
                let v = args.next().unwrap_or_default();
                let at = v.split_once('x').and_then(|(x, y)| Some([x.parse().ok()?, y.parse().ok()?]));
                out.click = Some(at.ok_or("--click needs a place in the window, e.g. 380x410")?);
            }
            "--screenshot" => out.screenshot = Some(args.next().ok_or("--screenshot needs a file name")?.into()),
            "--renderer" => {
                out.renderer = match args.next().as_deref() {
                    Some("glow") => Draw::Glow,
                    Some("wgpu") => Draw::Wgpu,
                    Some("no-glow") => Draw::NoGlow,
                    _ => return Err("--renderer needs glow, wgpu or no-glow".into()),
                }
            }
            "--icon" => out.icon = Some(args.next().ok_or("--icon needs a file name")?.into()),
            _ => return Err(format!("unknown argument '{a}'")),
        }
    }
    Ok(out)
}

// ---- made-up data ----

const ETHERNET: &str = "{5E9B1C40-7A21-4D8E-B0C3-1F2A3B4C5D66}";
const WIFI: &str = "{A7D3F210-3C5E-4B19-9F64-0E8D7C6B5A4B}";
const IPHONE: &str = "{C41F8E76-92B0-4E3D-8A57-6D5C4B3A29F6}";
/// An adapter that is down.
const WIFI_2: &str = "{00000002-1111-2222-3333-444444444444}";
const VPN: &str = "{1B2E4D60-8C3F-4A75-9E12-7F6A5B4C3D2E}";
/// In a rule, but not among the links.
const GONE: &str = "{DEADBEEF-0000-0000-0000-000000000000}";
const HYPER_V: &str = "{E8A90B17-4D26-4C5B-A3F8-2B1C0D9E8F7A}";

fn id(s: &str) -> LinkId {
    LinkId(s.into())
}

fn link(guid: &str, name: &str, kind: LinkKind, v4: Option<[u8; 4]>) -> Link {
    Link {
        id: id(guid),
        name: name.into(),
        kind,
        if_index: 1,
        v4: v4.map(Ipv4Addr::from),
        v4_prefix: 24,
        v6: None,
        v6_other: Vec::new(),
        has_gateway: v4.is_some(),
        up: v4.is_some(),
        is_default: false,
    }
}

fn links(many: bool) -> Vec<Link> {
    let mut out = vec![
        Link { is_default: true, ..link(ETHERNET, "Ethernet", LinkKind::Ethernet, Some([192, 168, 1, 20])) },
        link(WIFI, "Wi-Fi", LinkKind::WiFi, Some([192, 168, 1, 35])),
        link(IPHONE, "iPhone", LinkKind::Tether, Some([172, 20, 10, 2])),
    ];
    for n in 2..=5 {
        let guid = format!("{{0000000{n}-1111-2222-3333-444444444444}}");
        out.push(link(&guid, &format!("Wi-Fi {n}"), LinkKind::WiFi, None));
    }
    if many {
        out.push(link(VPN, "Work VPN", LinkKind::Other, Some([10, 212, 134, 200])));
        let long = "vEthernet (Default Switch) for the test machines";
        let hyper_v = link(HYPER_V, long, LinkKind::Other, Some([172, 28, 240, 1]));
        out.push(Link { has_gateway: false, ..hyper_v });
    }
    out
}

fn config(args: &Args) -> Config {
    if args.empty {
        return Config::default();
    }
    let rule = |program: &str, target| Rule::new(program, target);
    let combined = |ids: &[&str]| Target::Combined {
        links: ids.iter().map(|i| id(i)).collect(),
        sticky_by_destination: true,
    };
    // Programs that every Windows has, so that their icons can be shown.
    let mut rules = vec![
        rule(r"C:\Windows\System32\mstsc.exe", Target::Link(id(ETHERNET))),
        rule(r"C:\Windows\System32\notepad.exe", combined(&[ETHERNET, IPHONE])),
        // A connection that is gone, or one that is down.
        rule(r"C:\Windows\explorer.exe", Target::Link(id(if args.down_rule { WIFI_2 } else { GONE }))),
    ];
    if args.demo {
        let named = |name: &str, program: &str, target| Rule { name: Some(name.into()), ..rule(program, target) };
        let dota = r"D:\SteamLibrary\steamapps\common\dota 2 beta";
        rules = vec![
            Rule {
                folder: Some(dota.into()),
                ..named("Dota 2", &format!(r"{dota}\game\bin\win64\dota2.exe"), Target::Link(id(IPHONE)))
            },
            named("Steam", r"C:\Program Files (x86)\Steam\steam.exe", Target::Link(id(ETHERNET))),
            named(
                "Microsoft Edge",
                r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
                combined(&[ETHERNET, WIFI]),
            ),
        ];
    }
    if args.paused {
        let dota = r"D:\SteamLibrary\steamapps\common\dota 2 beta";
        let file = rule(r"C:\Windows\System32\charmap.exe", Target::Link(id(IPHONE)));
        rules.insert(0, Rule { name: Some("Dota 2".into()), folder: Some(dota.into()), ..file });
        rules[2].paused = true;
    }
    if args.long {
        // Not there, so it shows the icon of a program without one.
        let program = r"C:\Program Files\Example\The Example Company Download Manager (64-bit) Launcher.exe";
        rules.insert(0, rule(program, combined(&[ETHERNET, WIFI, IPHONE, WIFI_2, GONE])));
    }
    Config { rules, start_with_windows: true, anticheat_mode: args.anticheat, phone_limit_gb: Some(20), ..Default::default() }
}

/// Made-up games and an app, with the icons of programs that every Windows
/// has, and some of those as if they were running.
fn programs() -> Vec<App> {
    let app = |name: &str, kind, program: &str, folder: Option<&str>| App {
        name: name.into(),
        program: format!(r"C:\Windows\System32\{program}.exe").into(),
        folder: folder.map(Into::into),
        kind,
        running: false,
        strict_anticheat: false,
    };
    let game = |name: &str, program: &str| {
        app(name, Kind::Game, program, Some(&format!(r"D:\SteamLibrary\steamapps\common\{name}")))
    };
    let mut out = vec![
        App { running: true, ..game("Dota 2", "charmap") },
        App { strict_anticheat: true, ..game("ELDEN RING", "osk") },
        game("Half-Life", "cleanmgr"),
        app("Discord", Kind::App, "magnify", Some(r"C:\Users\me\AppData\Local\Discord")),
        App { running: true, ..app("Steam", Kind::App, "narrator", None) },
        App { program: winupdate::program().unwrap_or_default(), ..app(winupdate::NAME, Kind::App, "", None) },
    ];
    out.extend(running_programs().into_iter().map(App::from));
    out
}

/// Those in the main window's list.
fn running_apps(args: &Args) -> Vec<App> {
    let mut apps = programs();
    apps.retain(|a| if args.demo { a.name == "Discord" || a.name == "mspaint.exe" } else { a.running && a.kind != Kind::Program || a.name == "mspaint.exe" });
    if args.empty { Vec::new() } else { apps }
}

fn running_programs() -> Vec<RunningProgram> {
    let system = ["cmd", "conhost", "dxdiag", "mmc", "msinfo32", "mspaint", "mstsc", "notepad", "perfmon", "Taskmgr"];
    let mut paths: Vec<PathBuf> = system.iter().map(|n| format!(r"C:\Windows\System32\{n}.exe").into()).collect();
    paths.push(r"C:\Windows\explorer.exe".into());
    paths.push(r"C:\Program Files\Internet Explorer\iexplore.exe".into());
    paths.push(r"C:\Program Files\Windows Media Player\wmplayer.exe".into());
    paths.push(r"C:\Program Files\Example\The Example Company Download Manager (64-bit) Launcher.exe".into());
    let name = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut out: Vec<_> = paths.into_iter().map(|path| RunningProgram { name: name(&path), path }).collect();
    out.sort_by_key(|p| p.name.to_lowercase());
    out
}

fn notices() -> Notices {
    let mut n = Notices::default();
    n.push("iPhone back, steam.exe using it again".into(), Severity::Info);
    n.push("iPhone back, steam.exe using it again".into(), Severity::Info);
    n.push(
        "LanControl starts elevated from a folder that other programs can change. Move it to Program Files.".into(),
        Severity::Warning,
    );
    n.push(lancontrol::engine::FAIL_OPEN_TEXT.into(), Severity::Error);
    n
}

/// A repeatable number in 0..1 for one link and second.
fn noise(link: u64, second: u64) -> f64 {
    let mut x = (SEED ^ (link << 32) ^ second).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (x >> 33) as f64 / (1u64 << 31) as f64
}

fn throughput(second: u64) -> HashMap<LinkId, Throughput> {
    // Mean download and upload in Mbit/s, and how fast the waves go.
    [(ETHERNET, 34.0, 2.1, 5.0), (WIFI, 2.4, 0.3, 3.0), (IPHONE, 8.8, 0.9, 7.0), (VPN, 0.6, 0.1, 2.0)]
        .iter()
        .zip(1u64..)
        .map(|((guid, down, up, period), n)| {
            let wave = 1.0 + 0.45 * (second as f64 / period + n as f64).sin();
            let bps = |mean: f64, lane: u64| (mean * wave * (0.75 + 0.5 * noise(n * 2 + lane, second)) * 1e6) as u64;
            let (down_bps, up_bps) = (bps(*down, 0), bps(*up, 1));
            (id(guid), Throughput { down_bps, up_bps, max_seen_down_bps: down_bps, ..Default::default() })
        })
        .collect()
}

/// Made-up phone data of programs that many PCs have.
fn phone_apps() -> Vec<AppUse> {
    let app = |name: &str, path: &str, mb: u64, kbps: u64| AppUse {
        name: name.into(),
        path: path.into(),
        bytes: mb * 1_000_000,
        bps: kbps * 1000,
    };
    vec![
        app("Steam", r"C:\Program Files (x86)\Steam\steam.exe", 9240, 11_900),
        app("msedge.exe", r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe", 3180, 1400),
        app("Dota 2", r"C:\Games\dota2.exe", 1120, 300),
        app("Windows Update and Store", r"C:\Windows\System32\wuaueng.dll", 860, 0),
        app("explorer.exe", r"C:\Windows\explorer.exe", 12, 0),
    ]
}

// ---- the window ----

struct Preview {
    newer: bool,
    phone_used: Option<u64>,
    links: Vec<Link>,
    config: Config,
    notices: Notices,
    status: Status,
    history: SpeedHistory,
    hues: LinkHues,
    throughput: HashMap<LinkId, Throughput>,
    second: u64,
    next_sample: Instant,
    window: WindowState,
    icons: IconCache,
    glyphs: bool,
    shot: Option<Shot>,
}

/// A screenshot in progress.
struct Shot {
    path: PathBuf,
    frames: u32,
    /// When the first frame was drawn.
    started: Option<Instant>,
    scroll: bool,
    /// Where to click before the picture is taken.
    click: Option<egui::Pos2>,
    done: mpsc::Sender<Result<(), String>>,
}

impl Preview {
    fn new(args: &Args, shot: Option<Shot>) -> Preview {
        let mut p = Preview {
            newer: args.newer,
            phone_used: (!args.empty).then_some(16_430_000_000),
            links: links(args.many),
            config: config(args),
            notices: if args.notices { notices() } else { Notices::default() },
            status: match (args.empty, args.notices) {
                _ if args.anticheat => if args.notices { Status::RestartNeeded } else { Status::AntiCheat },
                (true, _) => Status::NoRules,
                (false, true) => Status::SteppedAside,
                (false, false) => Status::RoutingOn,
            },
            history: SpeedHistory::new(),
            hues: LinkHues::default(),
            throughput: HashMap::new(),
            second: 0,
            next_sample: Instant::now() + Duration::from_secs(1),
            window: WindowState::default(),
            icons: IconCache::new(),
            glyphs: args.glyphs,
            shot,
        };
        for _ in 0..30 {
            p.sample();
        }
        if args.confirm && let Some(rule) = p.config.rules.get(1) {
            p.window.confirm_delete.open(1, rule, false);
        }
        p.window.running = Some(running_apps(args));
        p.window.asks_mode = args.ask;
        p.window.open_settings = args.settings;
        if args.phone {
            p.window.phone = Some(PhoneDraft::new(p.phone_used.unwrap_or(0), &p.config));
        }
        p.window.phone_apps = args.apps;
        if args.show_ip {
            p.window.addresses.toggle();
        }
        p.open_panel(args);
        p
    }

    fn open_panel(&mut self, args: &Args) {
        if args.editor {
            self.window.add_rule(programs(), &mut self.icons);
        } else if let Some(n) = args.edit {
            self.window.edit_rule(n - 1, &self.config.rules);
        }
        let Some(panel) = &mut self.window.editor else { return };
        if let Some(text) = &args.search {
            panel.editor.search = text.clone();
        }
        if let Some(name) = &args.program
            && let Some(program) = programs().into_iter().find(|p| p.name == *name)
        {
            panel.editor.choose_app(&program);
        }
        for n in &args.pick {
            let choice = panel.editor.choices(&self.links).get(n - 1).map(|c| c.id.clone());
            if let Some(id) = choice {
                panel.editor.toggle(id, &self.links);
            }
        }
    }

    fn sample(&mut self) {
        self.throughput = throughput(self.second);
        self.history.push(&self.throughput);
        self.second += 1;
    }

    /// Enough of the real app's reactions to click around.
    fn on_action(&mut self, action: UiAction) {
        println!("{action:?}");
        match action {
            UiAction::DeleteRule(i) => {
                self.config.rules.remove(i);
                if self.config.rules.is_empty() {
                    self.status = Status::NoRules;
                }
            }
            UiAction::PauseRule(i, paused) => {
                self.config.rules[i].paused = paused;
                self.status = model::status(Some(RoutingState::On), &self.config.rules);
            }
            UiAction::UseLink(i, link) => self.window.use_link(i, &self.links[link], &mut self.config),
            UiAction::AddRuleFor(i) => self.window.add_rule_for(i),
            UiAction::SwitchRule(i, link) => self.config.rules[i].target = Target::Link(self.links[link].id.clone()),
            UiAction::SetAntiCheat(on) => {
                self.config.anticheat_mode = on;
                self.status = if on { Status::RestartNeeded } else { Status::RoutingOn };
            }
            UiAction::SetPhoneData { limit_gb, start_day, used } => {
                (self.config.phone_limit_gb, self.config.phone_month_day) = (limit_gb, Some(start_day));
                self.phone_used = used.or(self.phone_used);
            }
            UiAction::SetMainLink(i) => {
                self.config.main_link = Some(self.links[i].id.clone());
                for (n, link) in self.links.iter_mut().enumerate() {
                    link.is_default = n == i;
                }
            }
            UiAction::ClearMainLink => self.config.main_link = None,
            UiAction::DismissNotice(id) => self.notices.dismiss(id),
            UiAction::SetAutostart(on) => self.config.start_with_windows = on,
            UiAction::AddRule => self.window.add_rule(programs(), &mut self.icons),
            UiAction::EditRule(i) => self.window.edit_rule(i, &self.config.rules),
            UiAction::SaveRule => match self.window.save_rule(&mut self.config, &self.links) {
                Ok(()) => self.status = model::status(Some(RoutingState::On), &self.config.rules),
                Err(text) => self.notices.push(text, Severity::Warning),
            },
            UiAction::BrowseProgram => {
                if let Some(panel) = &mut self.window.editor {
                    panel.browsed(Some(r"C:\Windows\System32\calc.exe".into()));
                }
            }
            UiAction::OpenLogFolder | UiAction::OpenDownload | UiAction::SetUpdateCheck(_) => {}
        }
    }
}

impl eframe::App for Preview {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, input: &mut egui::RawInput) {
        if let Some(shot) = &self.shot {
            // The real mouse must not leave a hover in the picture.
            input.events.clear();
            if let Some(at) = shot.click {
                input.events.push(egui::Event::PointerMoved(at));
                // Early, so that what opens has settled.
                if let Some(pressed) = [(4, true), (5, false)].iter().find(|(n, _)| *n == shot.frames).map(|(_, p)| *p) {
                    let (button, modifiers) = (egui::PointerButton::Primary, egui::Modifiers::NONE);
                    input.events.push(egui::Event::PointerButton { pos: at, button, pressed, modifiers });
                }
            }
            if shot.scroll && shot.frames < SETTLE_FRAMES / 2 {
                // At the page's edge, where nothing reacts to the pointer.
                input.events.push(egui::Event::PointerMoved(egui::pos2(4.0, 150.0)));
                input.events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Page,
                    delta: egui::vec2(0.0, -1.0),
                    source: egui::MouseWheelSource::Wheel,
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
        self.window.filter_input(&self.config, &self.notices, input);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(shot) = &mut self.shot {
            // The programs' icons arrive from another thread, a lost drive's
            // perhaps never.
            let drawn_for = shot.started.get_or_insert_with(Instant::now).elapsed();
            let waiting = drawn_for < SETTLE_TIME || (self.icons.loading() && drawn_for < ICON_WAIT);
            if shot.frames < SETTLE_FRAMES - 2 || !waiting {
                shot.frames += 1;
            }
            if shot.frames == SETTLE_FRAMES {
                let (path, done, ctx2) = (shot.path.clone(), shot.done.clone(), ctx.clone());
                ctx.request_screenshot(move |image| {
                    let _ = done.send(save_png(&path, &image));
                    ctx2.send_viewport_cmd(egui::ViewportCommand::Close);
                });
            }
            ctx.request_repaint();
        } else {
            if Instant::now() >= self.next_sample {
                self.next_sample = Instant::now() + Duration::from_secs(1);
                self.sample();
            }
            let _ = self.notices.tick(Instant::now(), true); // drawn again soon anyway
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if self.glyphs {
            return glyph_sheet(ui);
        }
        self.hues.assign(&self.links, &self.config);
        let state = ViewState {
            links: &self.links,
            throughput: &self.throughput,
            history: &self.history,
            config: &self.config,
            hues: &self.hues,
            notices: &self.notices,
            status: self.status,
            phone_used: self.phone_used,
            phone_apps: &phone_apps(),
            file_dialog: false,
            version: env!("CARGO_PKG_VERSION"),
            newer: self.newer.then_some(lancontrol::update::Version(1, 5, 0)),
        };
        for action in views::main_window(ui, &state, &mut self.icons, &mut self.window) {
            self.on_action(action);
        }
    }
}

/// Every glyph in the sizes the window uses, and the connection colours.
fn glyph_sheet(ui: &mut egui::Ui) {
    const SIZES: [f32; 4] = [16.0, 20.0, 24.0, 32.0];
    const ROW: f32 = 36.0;
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(dark);
    let at = |x: f32, y: f32| egui::pos2(x, y);
    let font = egui::TextStyle::Body.resolve(ui.style());
    let painter = ui.painter();
    painter.rect_filled(ui.ctx().content_rect(), 0.0, p.bg);
    let text = |pos, text: String, color| painter.text(pos, egui::Align2::LEFT_CENTER, text, font.clone(), color);
    for (i, size) in SIZES.iter().enumerate() {
        text(at(130.0 + 60.0 * i as f32, 24.0), size.to_string(), p.text_muted);
    }
    for (row, glyph) in Glyph::ALL.into_iter().enumerate() {
        let y = 56.0 + ROW * row as f32;
        text(at(20.0, y), format!("{glyph:?}"), p.text);
        for (i, size) in SIZES.iter().enumerate() {
            let place = egui::Rect::from_center_size(at(140.0 + 60.0 * i as f32, y), egui::Vec2::splat(*size));
            paint_glyph(painter, place, glyph, p.text);
        }
    }
    text(at(440.0, 24.0), "Connection colours, first ones first".into(), p.text_muted);
    let kinds = [Glyph::Ethernet, Glyph::WiFi, Glyph::Phone, Glyph::Other];
    let hues = (0..theme::HUE_COUNT).map(|i| (format!("Colour {}", i + 1), theme::link_hue(i, dark)));
    let others = [("Down or missing", p.text_muted), ("Accent", p.accent), ("OK", p.ok)];
    for (row, (name, color)) in hues.chain(others.map(|(n, c)| (n.to_string(), c))).enumerate() {
        let place = egui::Rect::from_min_size(at(440.0, 42.0 + ROW * row as f32), egui::vec2(180.0, 28.0));
        painter.rect_filled(place, theme::BUTTON_RADIUS, theme::tint(color, p.card));
        let icon = egui::Rect::from_center_size(at(place.left() + 18.0, place.center().y), egui::Vec2::splat(16.0));
        paint_glyph(painter, icon, kinds[row % kinds.len()], color);
        text(at(place.left() + 36.0, place.center().y), name, color);
        painter.rect_filled(place.translate(egui::vec2(190.0, 0.0)), theme::BUTTON_RADIUS, color);
    }
}

fn save_png(path: &Path, image: &egui::ColorImage) -> Result<(), String> {
    let write = || -> Result<(), Box<dyn std::error::Error>> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = std::io::BufWriter::new(std::fs::File::create(path)?);
        let mut enc = png::Encoder::new(file, image.width() as u32, image.height() as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let rgb: Vec<u8> = image.pixels().iter().flat_map(|c| [c.r(), c.g(), c.b()]).collect();
        let mut w = enc.write_header()?;
        w.write_image_data(&rgb)?;
        w.finish()?;
        Ok(())
    };
    write().map_err(|e| format!("cannot save {}: {e}", path.display()))?;
    println!("saved {} ({}x{} px)", path.display(), image.width(), image.height());
    Ok(())
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}\nusage: {USAGE}");
            return ExitCode::from(2);
        }
    };
    if let Some(path) = &args.icon {
        return match std::fs::write(path, logo::ico()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("cannot write {}: {e}", path.display());
                ExitCode::FAILURE
            }
        };
    }
    let (done, result) = mpsc::channel();
    let shot = args.screenshot.clone().map(|path| Shot { path, frames: 0, started: None, scroll: args.scroll, click: args.click.map(Into::into), done });
    let taking_shot = shot.is_some();
    if taking_shot {
        std::thread::spawn(|| {
            std::thread::sleep(SCREENSHOT_TIMEOUT);
            eprintln!("no screenshot after {} s; giving up", SCREENSHOT_TIMEOUT.as_secs());
            std::process::exit(1);
        });
    }
    let zoom = args.zoom.unwrap_or(1.0);
    let window = egui::ViewportBuilder::default()
        .with_title("LanControl (preview)")
        .with_icon(logo::window_icon())
        .with_decorations(false)
        .with_inner_size(args.size.unwrap_or(views::WINDOW_SIZE).map(|n| n * zoom))
        .with_min_inner_size(views::WINDOW_MIN_SIZE)
        // A screenshot run leaves the keyboard focus where it is.
        .with_active(!taking_shot);
    let preview = Preview::new(&args, shot);
    let renderers: &[Renderer] = match args.renderer {
        Draw::Auto | Draw::NoGlow => &[Renderer::Glow, Renderer::Wgpu],
        Draw::Glow => &[Renderer::Glow],
        Draw::Wgpu => &[Renderer::Wgpu],
    };
    let spoil = |options: &mut eframe::NativeOptions| {
        if args.renderer == Draw::NoGlow && options.renderer == Renderer::Glow {
            // Leaves only Windows' own OpenGL 1.1, as without a driver.
            options.glow_options.hardware_acceleration = HardwareAcceleration::Off;
        }
    };
    let run = start::run_with(renderers, &spoil, "LanControl preview", window, |cc| {
        println!("drawing with {}", if cc.gl.is_some() { "glow" } else { "wgpu" });
        cc.egui_ctx.set_zoom_factor(zoom);
        theme::apply(&cc.egui_ctx, true);
        theme::apply(&cc.egui_ctx, false);
        if let Some(t) = args.theme {
            cc.egui_ctx.set_theme(t);
        }
        Box::new(preview)
    });
    if let Err(e) = run {
        eprintln!("cannot open the window: {e}");
        return ExitCode::FAILURE;
    }
    if taking_shot {
        match result.try_recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
            Err(_) => {
                eprintln!("the window closed before the screenshot");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn arguments() {
        assert_eq!(parse(&[]), Ok(Args::default()));
        let a = parse(&["--light", "--empty", "--many", "--glyphs", "--long", "--confirm", "--screenshot", "x.png", "--size", "560x400"]).unwrap();
        assert_eq!(a.theme, Some(egui::Theme::Light));
        assert!(a.empty && a.many && a.glyphs && a.long && a.confirm && !a.down_rule && !a.show_ip);
        assert_eq!(a.size, Some([560.0, 400.0]));
        assert_eq!(a.screenshot, Some("x.png".into()));
        let a = parse(&["--edit", "2", "--search", "no", "--program", "cmd.exe", "--pick", "1", "--pick", "3"]).unwrap();
        assert_eq!((a.edit, a.search.as_deref(), a.program.as_deref()), (Some(2), Some("no"), Some("cmd.exe")));
        assert!(a.pick == [1, 3] && !a.editor);
        assert_eq!(parse(&["--renderer", "wgpu"]).unwrap().renderer, Draw::Wgpu);
        assert!(parse(&["--renderer", "dx"]).is_err());
        assert!(parse(&["--edit", "0"]).is_err() && parse(&["--pick"]).is_err());
        for bad in [&["--size", "760"][..], &["--size", "0x9"], &["--size"], &["--screenshot"], &["--nope"]] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn made_up_speeds_are_repeatable() {
        assert_eq!(throughput(12), throughput(12));
        assert_ne!(throughput(12), throughput(13));
    }
}
