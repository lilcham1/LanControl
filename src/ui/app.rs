//! The LanControl window.

use crate::apps::{self, App};
use crate::autostart;
use crate::config::{self, Config};
use crate::engine::{Command, EngineHandle, RoutingState, UiEvent, routing_state};
use crate::links::{Link, LinkId, Throughput};
use crate::procs::{self, RunningProgram};
use crate::ui::background::Background;
use crate::ui::hues::LinkHues;
use crate::ui::icons::IconCache;
use crate::ui::model::{self, SentRules, Severity, SpeedHistory, Status};
use crate::ui::notices::{Notices, toast_text};
use crate::ui::theme;
use crate::ui::tray::{self, CloseAction, Tray, TrayAction, TrayState, on_close_request};
use crate::update::{self, Version};
use crate::usage::{self, Usage};
use crate::ui::views::{self, UiAction, ViewState, WindowState};
use crate::{log_error, log_info, log_warn};
use crossbeam_channel::Receiver;
use eframe::egui::{self, ViewportCommand};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(250);
/// How often the phone data used is saved.
const SAVE_USAGE: Duration = Duration::from_secs(60);
/// How often to look for a newer version, and again after a failure.
const UPDATE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const UPDATE_RETRY: Duration = Duration::from_secs(60 * 60);
/// The first look, after the start, when other things are done.
const UPDATE_FIRST: Duration = Duration::from_secs(20);

pub struct LanControlApp {
    config: Config,
    /// What the engine has of `config`.
    sent_rules: SentRules,
    engine: Option<EngineHandle>,
    /// The engine ended by itself, not because LanControl quits.
    engine_lost: bool,
    ui_rx: Receiver<UiEvent>,
    tray: Option<Tray>,
    tray_state: TrayState,
    links: Vec<Link>,
    throughput: HashMap<LinkId, Throughput>,
    history: SpeedHistory,
    usage: Usage,
    /// What of `usage` is saved, and since when.
    usage_saved: (Usage, Instant),
    hues: LinkHues,
    notices: Notices,
    /// The last state the engine reported; `None` until its first report.
    routing: Option<RoutingState>,
    window: WindowState,
    icons: IconCache,
    /// The open "Browse…" file dialog, if any. There is only ever one: it
    /// stays here until it ends, even if its panel is closed before.
    browsing: Option<Background<Option<PathBuf>>>,
    /// The installed games and apps, as last looked for.
    installed: Vec<App>,
    looking: Option<Background<Vec<App>>>,
    /// What ran when the panel for a new rule was opened.
    running: Vec<RunningProgram>,
    /// Looks for the running apps while the window can be seen.
    scan: Option<Background<(Vec<RunningProgram>, HashSet<String>)>>,
    next_scan: Instant,
    /// The programs that ran at the last scan, and all that have had a window
    /// since LanControl started: an app stays listed when it goes to the tray.
    scanned: Vec<RunningProgram>,
    windows: HashSet<String>,
    /// The installed apps were looked for since the window was opened.
    looked: bool,
    quitting: bool,
    /// A newer version that is out, and the look for one.
    newer: Option<Version>,
    updating: Option<Background<Result<Version, String>>>,
    next_update_check: Instant,
    /// Frames left in which to re-assert "hidden" for `--minimized`.
    hide_frames: u8,
    /// The config file on disk could not be loaded or backed up: back it up
    /// before the first save (see `config::LoadOutcome::needs_backup`).
    config_needs_backup: bool,
}

/// How often the running apps are looked for.
const SCAN_EVERY: Duration = Duration::from_secs(4);

impl LanControlApp {
    pub fn new(
        ctx: &egui::Context,
        config: Config,
        engine: EngineHandle,
        ui_rx: Receiver<UiEvent>,
        initial_error: Option<String>,
        config_needs_backup: bool,
        start_hidden: bool,
    ) -> LanControlApp {
        // A warning here means the config file could not be loaded: never
        // save over it without a user action (the reconcile below is not one).
        let config_had_problem = initial_error.is_some();
        let mut notices = Notices::default();
        let mut window = WindowState::default();
        theme::apply(ctx, true);
        theme::apply(ctx, false);
        // The tray icon must be created on the UI thread, i.e. here.
        let tray = Tray::new();
        // Without a tray icon to open it from, the window is shown anyway.
        let start_hidden = start_hidden && tray.is_ok();
        window.set_open(!start_hidden);
        let tray = match tray {
            Ok(t) => Some(t),
            Err(e) => {
                report(&mut notices, window.is_open(), format!("Tray icon unavailable: {e}"), Severity::Error);
                None
            }
        };
        let mut config = config;
        // Reconcile the checkbox with the real scheduled-task state.
        let real = autostart::is_enabled();
        if config.start_with_windows != real {
            config.start_with_windows = real;
            if config_had_problem {
                log_info!("autostart reconcile: not saving over a config file that failed to load");
            } else if let Err(e) = config.save(&config::default_path()) {
                report(&mut notices, window.is_open(), format!("Could not save settings: {e}"), Severity::Error);
            }
        }
        // Autostart may have been turned on from this folder before the check
        // in `ui` existed, or the app moved since (review m6).
        if real && let Some(w) = std::env::current_exe().ok().and_then(|e| autostart::location_warning(&e)) {
            report(&mut notices, window.is_open(), w, Severity::Warning);
        }
        // Last, so it is on top: the rules are gone and this says why.
        if let Some(w) = initial_error {
            report(&mut notices, window.is_open(), w, Severity::Error);
        }
        let usage = Usage::load(&usage::default_path());
        let mut hues = LinkHues::default();
        hues.assign(&[], &config);
        LanControlApp {
            routing: None,
            sent_rules: SentRules::new(&config),
            config,
            engine: Some(engine),
            engine_lost: false,
            ui_rx,
            tray,
            tray_state: TrayState::default(),
            links: Vec::new(),
            throughput: HashMap::new(),
            history: SpeedHistory::new(),
            usage_saved: (usage.clone(), Instant::now()),
            usage,
            hues,
            notices,
            window,
            icons: IconCache::new(),
            browsing: None,
            installed: Vec::new(),
            looking: None,
            running: Vec::new(),
            scan: None,
            next_scan: Instant::now(),
            scanned: Vec::new(),
            windows: HashSet::new(),
            looked: false,
            quitting: false,
            newer: None,
            updating: None,
            next_update_check: Instant::now() + UPDATE_FIRST,
            hide_frames: if start_hidden { 5 } else { 0 },
            config_needs_backup,
        }
    }

    fn drain_engine(&mut self) {
        while let Ok(ev) = self.ui_rx.try_recv() {
            match ev {
                UiEvent::Links(l) => {
                    let live: Vec<LinkId> = l.iter().map(|l| l.id.clone()).collect();
                    self.history.forget_missing(&live);
                    self.links = l;
                    if !self.links.iter().any(|l| l.up && usage::is_phone(l)) {
                        self.usage.stop_apps();
                    }
                    self.hues.assign(&self.links, &self.config);
                }
                UiEvent::Throughput(t) => {
                    self.history.push(&t);
                    self.count_phone_data(&t);
                    self.throughput = t;
                }
                UiEvent::PhoneApps(apps) => self.usage.count_apps(apps),
                UiEvent::Notice(n) => self.report(n, Severity::Info),
                UiEvent::Error(e) => self.report(e, Severity::Error),
                UiEvent::Routing(state) => self.routing = Some(state),
            }
        }
    }

    fn count_phone_data(&mut self, counts: &HashMap<LinkId, Throughput>) {
        self.usage.count(&self.links, counts, usage::today(), self.config.phone_start_day());
        self.warn_of_phone_data();
        if self.usage_saved.1.elapsed() >= SAVE_USAGE {
            self.save_usage();
        }
    }

    fn warn_of_phone_data(&mut self) {
        if let Some(text) = self.usage.warning(self.config.phone_limit_gb) {
            // Always a toast too: a game can cover the window.
            toast(toast_text(&text));
            self.report(text, Severity::Warning);
            self.save_usage();
        }
    }

    fn save_usage(&mut self) {
        self.usage_saved.1 = Instant::now();
        if self.usage.same_file(&self.usage_saved.0) {
            return;
        }
        match self.usage.save(&usage::default_path()) {
            Ok(()) => self.usage_saved.0 = self.usage.clone(),
            Err(e) => log_warn!("phone data could not be saved: {e}"),
        }
    }

    /// Asks GitHub once a day, on another thread, whether a newer version
    /// is out, and says so once for each.
    fn check_for_update(&mut self, ctx: &egui::Context) {
        if let Some(found) = self.updating.as_ref().and_then(Background::poll) {
            self.updating = None;
            match found {
                Some(Ok(latest)) if latest > Version::current() && !self.config.no_update_check => {
                    if self.newer != Some(latest) {
                        log_info!("LanControl {latest} is out");
                        let text = format!("LanControl {latest} is out. Click the gear at the top to download it.");
                        self.report(text, Severity::Info);
                    }
                    self.newer = Some(latest);
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    log_warn!("could not look for a newer version: {e}");
                    self.next_update_check = Instant::now() + UPDATE_RETRY;
                }
                None => log_error!("the look for a newer version ended without an answer"),
            }
        }
        if self.config.no_update_check || self.updating.is_some() || Instant::now() < self.next_update_check {
            return;
        }
        self.next_update_check = Instant::now() + UPDATE_EVERY;
        let ctx = ctx.clone();
        self.updating = Background::start("update check", update::latest, move || ctx.request_repaint());
    }

    fn report(&mut self, text: String, severity: Severity) {
        report(&mut self.notices, self.window.is_open(), text, severity);
    }

    fn handle_tray(&mut self, ctx: &egui::Context) {
        let actions = self.tray.as_ref().map(|t| t.poll()).unwrap_or_default();
        for a in actions {
            match a {
                TrayAction::Show => self.show_window(ctx),
                TrayAction::Quit => {
                    log_info!("tray: Quit chosen");
                    self.quit(ctx)
                }
            }
        }
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.hide_frames = 0;
        self.window.set_open(true);
        // A program's drive may be back since the window was last open.
        self.icons.retry_failed();
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
    }

    fn quit(&mut self, ctx: &egui::Context) {
        if self.quitting {
            return;
        }
        self.quitting = true;
        log_info!("quitting");
        self.shutdown_engine();
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn shutdown_engine(&mut self) {
        if let Some(h) = self.engine.take() {
            if h.quit_within(crate::engine::QUIT_WAIT) {
                log_info!("engine joined");
            } else {
                // A wedged engine must not hang the UI. Exiting closes every
                // handle the process still has.
                log_error!("engine did not stop within {} s; exiting anyway", crate::engine::QUIT_WAIT.as_secs());
                // process::exit skips destructors: remove the tray icon now
                // (no ghost icon) and write the exit line main() would have.
                self.tray = None;
                log_info!("=== lancontrol exit: forced after the engine did not stop");
                std::process::exit(0);
            }
        }
    }

    /// The engine thread only ends on Quit; if it ended anyway it panicked
    /// (its router was dropped while unwinding, closing the handles).
    fn check_engine(&mut self) {
        if self.quitting || !self.engine.as_ref().is_some_and(|h| h.join.is_finished()) {
            return;
        }
        if let Some(h) = self.engine.take() {
            let panicked = h.join.join().is_err();
            log_error!("engine thread ended unexpectedly (panicked: {panicked})");
            self.engine_lost = true;
        }
        // Nothing measures the speeds any more: take in what is still queued,
        // then show none rather than the last ones as if they were live.
        self.drain_engine();
        self.throughput.clear();
        self.history = SpeedHistory::new();
        self.report(crate::engine::FAIL_OPEN_TEXT.to_string(), Severity::Error);
    }

    fn status(&self) -> Status {
        // A dead engine reports nothing any more, and routes nothing.
        let lost = || routing_state(false, self.config.rules.iter().any(|r| !r.paused), true);
        model::status(if self.engine_lost { Some(lost()) } else { self.routing }, &self.config.rules)
    }

    /// Shows the status in the tray, also while the window is hidden.
    fn update_tray(&mut self, ctx: &egui::Context) {
        // The icon is about to go.
        if self.quitting {
            return;
        }
        if self.tray_state.rebuild_due() {
            // The old one has to go first, or there could be two.
            self.tray = None;
            self.tray = Tray::new().inspect_err(|e| log_warn!("no new tray icon: {e}")).ok();
            self.tray_state.rebuilt();
            if self.tray.is_none() && !self.window.is_open() {
                self.show_window(ctx); // nothing else is left to open it
            }
        }
        let (active, tooltip) = tray::look(self.status());
        self.tray_state.want(active, tooltip);
        let set = |active, tooltip: &str| match &self.tray {
            Some(tray) => tray.set_state(active, tooltip),
            None => Err("there is no icon".into()),
        };
        if let Some(wait) = self.tray_state.update(Instant::now, set) {
            ctx.request_repaint_after(wait);
        }
    }

    /// Saves the config, and tells the engine if the rules changed. Save errors
    /// become notices.
    /// A config file that failed to load is backed up first; while that
    /// fails nothing is saved (the change still applies until LanControl quits).
    fn commit(&mut self) {
        self.hues.assign(&self.links, &self.config);
        let path = config::default_path();
        if self.config_needs_backup {
            match config::backup_before_save(&path) {
                Ok(bad) => {
                    match bad {
                        Some(bad) => log_info!("config backed up to {} before the first save", bad.display()),
                        None => log_info!("the config that failed to load is gone; nothing to back up"),
                    }
                    self.config_needs_backup = false;
                }
                Err(e) => {
                    let text = format!(
                        "Not saved: the old settings file {} could not be backed up ({e}). \
                         Close any program using it; your change applies until LanControl quits.",
                        path.display()
                    );
                    self.report(text, Severity::Error);
                }
            }
        }
        if !self.config_needs_backup
            && let Err(e) = self.config.save(&path)
        {
            self.report(format!("Could not save settings: {e}"), Severity::Error);
        }
        if self.sent_rules.update(&self.config)
            && let Some(h) = &self.engine
        {
            let _ = h.cmd_tx.send(Command::SetConfig(self.config.clone()));
        }
    }

    fn on_action(&mut self, ctx: &egui::Context, action: UiAction) {
        match action {
            UiAction::AddRule => self.add_rule(ctx),
            UiAction::EditRule(i) => self.window.edit_rule(i, &self.config.rules),
            UiAction::SaveRule => match self.window.save_rule(&mut self.config, &self.links) {
                Ok(()) => self.commit(),
                Err(text) => self.report(text, Severity::Warning),
            },
            UiAction::BrowseProgram => self.browse(ctx),
            UiAction::DeleteRule(i) => {
                if i < self.config.rules.len() {
                    self.config.rules.remove(i);
                    self.commit();
                }
            }
            UiAction::PauseRule(i, paused) => {
                if let Some(rule) = self.config.rules.get_mut(i) {
                    rule.paused = paused;
                    self.commit();
                }
            }
            UiAction::UseLink(i, link) => {
                if let Some(link) = self.links.get(link) {
                    self.window.use_link(i, link, &mut self.config);
                    self.commit();
                }
            }
            UiAction::AddRuleFor(i) => self.window.add_rule_for(i),
            UiAction::SwitchRule(i, link) => {
                if let (Some(rule), Some(link)) = (self.config.rules.get_mut(i), self.links.get(link)) {
                    rule.target = config::Target::Link(link.id.clone());
                    self.commit();
                }
            }
            UiAction::SetAntiCheat(on) => {
                log_info!("Anti-cheat mode switched {}", if on { "on" } else { "off" });
                self.config.anticheat_mode = on;
                self.commit();
            }
            UiAction::SetMainLink(i) => {
                if let Some(link) = self.links.get(i) {
                    self.config.main_link = Some(link.id.clone());
                    self.commit();
                }
            }
            UiAction::ClearMainLink => {
                self.config.main_link = None;
                self.commit();
            }
            UiAction::SetPhoneData { limit_gb, start_day, used } => {
                self.config.phone_limit_gb = limit_gb;
                self.config.phone_month_day = Some(start_day).filter(|day| *day != 1);
                self.commit();
                self.usage.set_up(used, usage::today(), self.config.phone_start_day());
                self.warn_of_phone_data();
                self.save_usage();
            }
            UiAction::DismissNotice(id) => self.notices.dismiss(id),
            UiAction::SetAutostart(on) => self.set_autostart(on),
            UiAction::OpenDownload => {
                if let Err(e) = open_in_explorer(update::RELEASES) {
                    self.report(format!("Could not open the download page: {e}"), Severity::Error);
                }
            }
            UiAction::SetUpdateCheck(on) => {
                self.config.no_update_check = !on;
                if on {
                    self.next_update_check = Instant::now();
                } else {
                    self.newer = None;
                }
                self.commit();
            }
            UiAction::OpenLogFolder => {
                if let Err(e) = open_log_folder() {
                    self.report(format!("Could not open the log folder: {e}"), Severity::Error);
                }
            }
        }
    }

    /// Opens the panel with what is known, and looks for the installed games
    /// and apps again, on another thread: that reads hundreds of files.
    fn add_rule(&mut self, ctx: &egui::Context) {
        self.running = procs::running_programs();
        self.window.add_rule(apps::list(&self.installed, self.running.clone()), &mut self.icons);
        self.look_for_apps(ctx);
        if let Some(panel) = &mut self.window.editor {
            panel.looking = self.looking.is_some() && self.installed.is_empty();
        }
    }

    fn look_for_apps(&mut self, ctx: &egui::Context) {
        if self.looking.is_none() {
            let ctx = ctx.clone();
            self.looking = Background::start("apps", apps::installed, move || ctx.request_repaint());
        }
    }

    /// Keeps the list of running apps up to date while the user can see it.
    /// `visible`: the window is open and not minimized.
    fn scan_running(&mut self, ctx: &egui::Context, visible: bool) {
        if let Some(found) = self.scan.as_ref().and_then(Background::poll) {
            self.scan = None;
            self.next_scan = Instant::now() + SCAN_EVERY;
            if let Some((running, windows)) = found {
                self.scanned = running;
                self.windows.extend(windows);
                self.list_running();
            }
        }
        self.looked &= self.window.is_open();
        if !visible {
            return;
        }
        if !self.looked {
            self.looked = true;
            self.look_for_apps(ctx);
        }
        if self.scan.is_none() && Instant::now() >= self.next_scan {
            self.next_scan = Instant::now() + SCAN_EVERY;
            let ctx = ctx.clone();
            let work = || (procs::running_programs(), procs::programs_with_windows());
            self.scan = Background::start("running", work, move || ctx.request_repaint());
        }
    }

    fn list_running(&mut self) {
        // Until the installed ones are known, a game would show as its file.
        if !(self.installed.is_empty() && self.looking.is_some()) {
            self.window.running = Some(apps::important(&self.installed, self.scanned.clone(), &self.windows));
        }
    }

    /// Takes in the games and apps once they are found, also into the open
    /// list if that changes it.
    fn poll_looking(&mut self) {
        let Some(found) = self.looking.as_ref().and_then(Background::poll) else { return };
        self.looking = None;
        let news = found.filter(|found| *found != self.installed);
        if let Some(news) = &news {
            log_info!("{} installed games and apps found", news.len());
            self.installed = news.clone();
        }
        if !self.scanned.is_empty() {
            self.list_running();
        }
        let panel = self.window.editor.as_mut().filter(|p| p.editor.editing.is_none());
        if let Some(panel) = panel.filter(|p| p.looking || news.is_some()) {
            panel.found(news.map(|news| apps::list(&news, self.running.clone())));
        }
    }

    /// Opens the file dialog on its own thread: the UI thread must keep
    /// handling tray events and engine messages meanwhile.
    fn browse(&mut self, ctx: &egui::Context) {
        let ctx = ctx.clone();
        self.browsing = Background::start(
            "browse",
            || rfd::FileDialog::new().add_filter("Program", &["exe"]).pick_file(),
            move || ctx.request_repaint(),
        );
    }

    /// Gives what was picked in the file dialog to the panel that opened it.
    /// If that one was closed, nobody waits for it: another panel cannot open
    /// a dialog of its own meanwhile.
    fn poll_browsing(&mut self) {
        let picked = match &self.browsing {
            Some(dialog) => dialog.poll(),
            None => Some(None), // it could not be opened, or there is none
        };
        let Some(picked) = picked else { return };
        self.browsing = None;
        if let Some(panel) = self.window.editor.as_mut().filter(|p| p.browsing) {
            panel.browsed(picked.flatten());
        }
    }

    fn set_autostart(&mut self, start: bool) {
        match autostart::set_enabled(start) {
            Ok(()) => {
                self.config.start_with_windows = start;
                self.commit();
                // Review M9: an elevated logon task from a folder other
                // programs can write to.
                if start && let Some(w) = std::env::current_exe().ok().and_then(|e| autostart::location_warning(&e)) {
                    self.report(w, Severity::Warning);
                }
            }
            Err(e) => self.report(format!("Could not change autostart: {e}"), Severity::Error),
        }
    }
}

/// Opens `%APPDATA%\LanControl` in Explorer, started by its full path (this
/// process is elevated: never whatever `explorer.exe` a search finds first).
fn open_log_folder() -> std::io::Result<()> {
    open_in_explorer(config::app_dir())
}

/// Opens a folder or web page as the user, not as an administrator: Explorer
/// hands it to the one that already runs.
fn open_in_explorer(what: impl AsRef<std::ffi::OsStr>) -> std::io::Result<()> {
    let explorer = autostart::windows_dir()?.join("explorer.exe");
    std::process::Command::new(explorer).arg(what).spawn().map(|_| ())
}

/// Every notice goes through here: to the window and the log, and as a toast
/// if it would not be seen otherwise.
fn report(notices: &mut Notices, window_open: bool, text: String, severity: Severity) {
    let toasted = toast_text(&text);
    if notices.report(text, severity, window_open) {
        toast(toasted);
    }
}

/// Shows a Windows notification. `text` is from [`toast_text`].
fn toast(text: String) {
    // Showing a toast can block for a moment; keep it off the UI thread.
    std::thread::spawn(move || {
        let _ = notify_rust::Notification::new().summary("LanControl").body(&text).show();
    });
}

impl eframe::App for LanControlApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, input: &mut egui::RawInput) {
        self.window.filter_input(&self.config, &self.notices, input);
    }

    /// Runs every frame, and also while the window is hidden (eframe calls it
    /// whenever a repaint was requested), so tray clicks and engine events are
    /// handled with the window hidden.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_engine();
        self.check_for_update(ctx);
        self.check_engine();
        self.handle_tray(ctx);
        // A second launch (e.g. a double-click while only the tray icon is
        // up) exits and asks us to show the window instead.
        if crate::single_instance::take_show_request() {
            self.show_window(ctx);
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            let action = on_close_request(self.tray.is_some(), self.quitting);
            log_info!("window close requested: {action:?}");
            match action {
                CloseAction::Allow => {}
                CloseAction::Hide => {
                    self.window.set_open(false);
                    ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                }
                CloseAction::Quit => self.quit(ctx),
            }
        }
        if self.hide_frames > 0 {
            self.hide_frames -= 1;
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        }
        self.update_tray(ctx);
        // After everything above that can report something, or show or hide
        // the window.
        let minimized = ctx.input(|i| i.viewport().minimized) == Some(true);
        if let Some(wait) = self.notices.tick(Instant::now(), self.window.is_open() && !minimized) {
            ctx.request_repaint_after(wait);
        }
        self.scan_running(ctx, self.window.is_open() && !minimized);
        ctx.request_repaint_after(POLL);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_browsing();
        self.poll_looking();
        let phone_apps = if self.window.phone_apps { self.usage.apps(&self.config) } else { Vec::new() };
        let state = ViewState {
            phone_apps: &phone_apps,
            links: &self.links,
            throughput: &self.throughput,
            history: &self.history,
            config: &self.config,
            hues: &self.hues,
            notices: &self.notices,
            status: self.status(),
            phone_used: self.usage.shown(&self.links, self.config.phone_limit_gb).then(|| self.usage.used()),
            file_dialog: self.browsing.is_some(),
            version: env!("CARGO_PKG_VERSION"),
            newer: self.newer,
        };
        for action in views::main_window(ui, &state, &mut self.icons, &mut self.window) {
            self.on_action(&ctx, action);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        log_info!("eframe on_exit");
        self.save_usage();
        self.shutdown_engine();
    }
}
