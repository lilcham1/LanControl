//! Display and editing logic that needs no window, so it can be unit-tested.

use crate::apps::App;
use crate::config::{Config, Rule, Target};
use crate::engine::RoutingState;
use crate::links::{Link, LinkId, Throughput};
use std::collections::{HashMap, HashSet, VecDeque};

/// Samples kept per link: 30 s, as the engine sends throughput once a second.
pub const HISTORY: usize = 30;

/// Recent download speeds of every link, for the graphs.
#[derive(Clone, Debug, Default)]
pub struct SpeedHistory(HashMap<LinkId, VecDeque<u64>>);

impl SpeedHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one sample per link. A link seen before but not in `tp` counts as
    /// idle, so the graphs of all links cover the same seconds.
    pub fn push(&mut self, tp: &HashMap<LinkId, Throughput>) {
        for id in tp.keys() {
            if !self.0.contains_key(id) {
                self.0.insert(id.clone(), VecDeque::with_capacity(HISTORY));
            }
        }
        for (id, samples) in &mut self.0 {
            if samples.len() == HISTORY {
                samples.pop_front();
            }
            samples.push_back(tp.get(id).map_or(0, |t| t.down_bps));
        }
    }

    /// Download speeds in bits per second, oldest first; empty for a link
    /// without samples.
    pub fn series(&self, id: &LinkId) -> Vec<u64> {
        self.0.get(id).map(|s| s.iter().copied().collect()).unwrap_or_default()
    }

    /// Drops the samples of links that are not in `live`.
    pub fn forget_missing(&mut self, live: &[LinkId]) {
        self.0.retain(|id, _| live.contains(id));
    }
}

/// The speed at the top of a graph of `series`: its maximum, but at least
/// 1 Mbit/s, so that an idle link shows a flat line instead of noise.
pub fn sparkline_max(series: &[u64]) -> u64 {
    series.iter().copied().max().unwrap_or(0).max(1_000_000)
}

/// How serious a message to the user is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

/// What the status pill says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The engine has not reported yet.
    Starting,
    RoutingOn,
    NoRules,
    /// Rules exist, but every one is paused.
    AllPaused,
    /// Rules exist but nothing is routed.
    SteppedAside,
    /// Anti-cheat mode, and the driver is not loaded.
    AntiCheat,
    /// Anti-cheat mode, but the driver stays loaded until a restart.
    RestartNeeded,
}

/// `reported` is the engine's last report; `None` before the first one. The
/// engine has nothing to do while all `rules` are paused, as without any.
pub fn status(reported: Option<RoutingState>, rules: &[Rule]) -> Status {
    match reported {
        None => Status::Starting,
        Some(RoutingState::On | RoutingState::Idle) if !rules.is_empty() && rules.iter().all(|r| r.paused) => Status::AllPaused,
        Some(RoutingState::On) => Status::RoutingOn,
        Some(RoutingState::Idle) => Status::NoRules,
        Some(RoutingState::Stopped) => Status::SteppedAside,
        Some(RoutingState::WithoutDriver { restart: false }) => Status::AntiCheat,
        Some(RoutingState::WithoutDriver { restart: true }) => Status::RestartNeeded,
    }
}

/// The connections of a rule's target, in the rule's order.
pub fn target_links(target: &Target) -> &[LinkId] {
    match target {
        Target::Link(id) => std::slice::from_ref(id),
        Target::Combined { links, .. } => links,
    }
}

/// Whether traffic can go out of a connection right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    Usable,
    /// Here, but not up or without a gateway.
    Down,
    /// No such adapter any more; only its id is known.
    Missing,
}

/// Stands in for the name of a connection that is gone: rules hold only ids.
pub const MISSING: &str = "Missing connection";

/// The state of a connection, given its entry in the link list, if any.
pub fn link_state(link: Option<&Link>) -> LinkState {
    match link {
        Some(l) if l.usable() => LinkState::Usable,
        Some(_) => LinkState::Down,
        None => LinkState::Missing,
    }
}

/// One connection of a rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chip {
    pub id: LinkId,
    /// The connection's name, or "Missing connection".
    pub label: String,
    pub state: LinkState,
}

/// The connections of a rule, in its order, and whether it is Combined.
pub fn rule_chips(target: &Target, links: &[Link]) -> (Vec<Chip>, bool) {
    let chip = |id: &LinkId| {
        let link = links.iter().find(|l| &l.id == id);
        Chip {
            id: id.clone(),
            label: link.map_or_else(|| MISSING.to_string(), |l| l.name.clone()),
            state: link_state(link),
        }
    };
    (target_links(target).iter().map(chip).collect(), matches!(target, Target::Combined { .. }))
}

/// The rule whose "Remove?" question is open, if any.
///
/// It remembers the rule itself, not only its place: if the list changes
/// meanwhile, the question moves along with its rule, and closes when that
/// rule was changed or is gone.
#[derive(Clone, Debug, Default)]
pub struct RemoveQuestion {
    rule: Option<(usize, Rule)>,
    by_key: bool,
    focus_due: bool,
}

impl RemoveQuestion {
    /// `by_key`: it was opened with the keyboard, so the focus moves along.
    pub fn open(&mut self, index: usize, rule: &Rule, by_key: bool) {
        *self = RemoveQuestion { rule: Some((index, rule.clone())), by_key, focus_due: by_key };
    }

    pub fn by_key(&self) -> bool {
        self.by_key
    }

    /// Whether an answer should now get the focus: once, when it opened.
    pub fn take_focus(&mut self) -> bool {
        std::mem::take(&mut self.focus_due)
    }

    pub fn close(&mut self) {
        *self = Self::default();
    }

    /// Where the rule in question was when last looked for.
    pub fn at(&self) -> Option<usize> {
        self.rule.as_ref().map(|(index, _)| *index)
    }

    /// Where in `rules` the rule in question is now.
    pub fn index(&mut self, rules: &[Rule]) -> Option<usize> {
        let (index, rule) = self.rule.as_mut()?;
        match find_rule(rules, *index, rule) {
            Some(now) => *index = now,
            None => self.rule = None,
        }
        self.rule.as_ref().map(|(index, _)| *index)
    }
}

/// The config the engine was last sent. How to start LanControl and the
/// phone data do not concern it, and after a failure any config it gets starts the routing again.
#[derive(Debug)]
pub struct SentRules(Config);

impl SentRules {
    pub fn new(config: &Config) -> SentRules {
        SentRules(Config {
            start_with_windows: false,
            phone_limit_gb: None,
            phone_month_day: None,
            ..config.clone()
        })
    }

    /// Whether `config` has to be sent; counts as sent from then on.
    pub fn update(&mut self, config: &Config) -> bool {
        let new = SentRules::new(config);
        let changed = self.0 != new.0;
        *self = new;
        changed
    }
}

/// Splits `links` into those worth showing (up, or the target of a rule) and
/// the rest. Both keep the input order.
pub fn partition_links<'a>(links: &'a [Link], cfg: &Config) -> (Vec<&'a Link>, Vec<&'a Link>) {
    let used: HashSet<&LinkId> = cfg.rules.iter().flat_map(|r| target_links(&r.target)).collect();
    links.iter().partition(|l| l.up || used.contains(&l.id))
}

/// Megabits per second with one decimal ("3.1").
pub fn fmt_mbps(bps: u64) -> String {
    format!("{:.1}", bps as f64 / 1_000_000.0)
}

/// Adds `rule` in the place of those it [replaces](Rule::replaces), or at the
/// end.
pub fn upsert_rule(cfg: &mut Config, rule: Rule) {
    let at = cfg.rules.iter().position(|r| rule.replaces(r)).unwrap_or(cfg.rules.len());
    cfg.rules.retain(|r| !rule.replaces(r));
    cfg.rules.insert(at, rule);
}

/// Where in `rules` the rule `rule` is now: at `index`, where it was, or at
/// another place if the list has changed. `None` if it was changed or is gone.
pub fn find_rule(rules: &[Rule], index: usize, rule: &Rule) -> Option<usize> {
    if rules.get(index) == Some(rule) { Some(index) } else { rules.iter().position(|r| r == rule) }
}

/// Puts `new` in the place of `old`, which was at `index` when the edit began,
/// and returns its place now. `None`, and nothing changes, if `old` is no
/// longer there: another rule must not be overwritten.
pub fn replace_rule(cfg: &mut Config, index: usize, old: &Rule, new: Rule) -> Option<usize> {
    let now = find_rule(&cfg.rules, index, old)?;
    cfg.rules[now] = new;
    Some(now)
}

/// Apps whose name or path contains `query` (case-insensitive). First those
/// whose name, or that of their program, begins with it, then those with it
/// elsewhere in one, and last those that only have it in the path.
pub fn filter_apps<'a>(apps: &'a [App], query: &str) -> Vec<&'a App> {
    let q = query.trim().to_lowercase();
    let rank = |a: &App| {
        let file = a.program.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let names = [a.name.to_lowercase(), file];
        if names.iter().any(|n| n.starts_with(&q)) {
            Some(0)
        } else if names.iter().any(|n| n.contains(&q)) {
            Some(1)
        } else {
            a.program.to_string_lossy().to_lowercase().contains(&q).then_some(2)
        }
    };
    let mut found: Vec<(u8, &App)> = apps.iter().filter_map(|a| Some((rank(a)?, a))).collect();
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, a)| a).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::LinkKind;
    use crate::procs::RunningProgram;
    use std::net::Ipv4Addr;

    fn link(id: &str, name: &str, kind: LinkKind, up: bool) -> Link {
        Link {
            id: LinkId(id.into()),
            name: name.into(),
            kind,
            if_index: 1,
            v4: Some(Ipv4Addr::new(192, 168, 1, 20)),
            v4_prefix: 0,
            v6: None,
            v6_other: Vec::new(),
            has_gateway: true,
            up,
            is_default: false,
        }
    }

    #[test]
    fn mbps_one_decimal() {
        assert_eq!(fmt_mbps(0), "0.0");
        assert_eq!(fmt_mbps(3_140_000), "3.1");
        assert_eq!(fmt_mbps(28_000_000), "28.0");
        assert_eq!(fmt_mbps(449_999), "0.4");
    }

    #[test]
    fn add_replaces_existing_rule() {
        let mut cfg = Config::default();
        let t = |s: &str| Target::Link(LinkId(s.into()));
        upsert_rule(&mut cfg, Rule::new(r"C:\Games\Game.exe", t("A")));
        upsert_rule(&mut cfg, Rule::new(r"C:\Other\o.exe", t("A")));
        upsert_rule(&mut cfg, Rule::new(r"c:/games/game.EXE", t("B")));
        assert_eq!(cfg.rules.len(), 2);
        assert_eq!(cfg.rules[0].target, t("B"));
    }

    fn to(program: &str, id: &str) -> Rule {
        Rule::new(program, Target::Link(LinkId(id.into())))
    }

    #[test]
    fn a_rule_for_a_folder_takes_the_place_of_those_for_its_programs() {
        let folder = |dir: &str, id: &str| Rule { folder: Some(dir.into()), ..to(&format!(r"{dir}\main.exe"), id) };
        let (a, b) = (to(r"C:\a.exe", "A"), to(r"C:\b.exe", "A"));
        let deeper = folder(r"C:\G\sub", "A");
        let rules = vec![a.clone(), to(r"C:\G\1.exe", "A"), b.clone(), to(r"C:\G\x\2.exe", "A"), deeper.clone()];
        let mut cfg = Config { rules, ..Default::default() };
        let new = folder(r"C:\G", "B");
        upsert_rule(&mut cfg, new.clone());
        assert_eq!(cfg.rules, [a.clone(), new.clone(), b.clone(), deeper.clone()]);
        let one = to(r"C:\G\1.exe", "C");
        upsert_rule(&mut cfg, one.clone());
        assert_eq!(cfg.rules, [a, new, b, deeper, one], "a rule for one program differs from its folder's");
    }

    /// A hand-written config may have two rules for a program; the first one
    /// counts. Editing the second must not change the first.
    #[test]
    fn an_edit_replaces_the_rule_that_was_opened() {
        let (a, b) = (to("game.exe", "WIFI"), to("game.exe", "ETHERNET"));
        let mut cfg = Config { rules: vec![a.clone(), b.clone()], ..Default::default() };
        assert_eq!(replace_rule(&mut cfg, 1, &b, to("game.exe", "IPHONE")), Some(1));
        assert_eq!(cfg.rules, [a, to("game.exe", "IPHONE")]);
    }

    #[test]
    fn an_edit_never_overwrites_another_rule() {
        let (a, b, c) = (to("a.exe", "A"), to("b.exe", "A"), to("c.exe", "A"));
        let new = to("b.exe", "B");
        let after = |rules: &[&Rule]| {
            let mut cfg = Config { rules: rules.iter().map(|r| (*r).clone()).collect(), ..Default::default() };
            let at = replace_rule(&mut cfg, 1, &b, new.clone());
            (at, cfg.rules)
        };
        assert_eq!(after(&[&b, &c]), (Some(0), vec![new.clone(), c.clone()]), "one above it was removed");
        assert_eq!(after(&[&a, &c]), (None, vec![a.clone(), c.clone()]), "it was removed");
        assert_eq!(after(&[&a]), (None, vec![a.clone()]), "it was the last one");
        let changed = to("b.exe", "C");
        assert_eq!(after(&[&a, &changed]), (None, vec![a.clone(), changed.clone()]), "it was changed");
        assert_eq!(after(&[&b, &b]), (Some(1), vec![b.clone(), new.clone()]), "there are two of it");
    }

    fn prog(path: &str) -> App {
        RunningProgram { path: path.into(), name: path.rsplit('\\').next().unwrap().into() }.into()
    }

    #[test]
    fn search_filters_name_and_path() {
        let progs = [prog(r"C:\Steam\steam.exe"), App { name: "Google Chrome".into(), ..prog(r"C:\Apps\Chrome\chrome.exe") }];
        assert_eq!(filter_apps(&progs, "").len(), 2);
        assert_eq!(filter_apps(&progs, "STEAM").len(), 1);
        assert_eq!(filter_apps(&progs, "google").len(), 1);
        assert_eq!(filter_apps(&progs, "chrome.exe").len(), 1);
        assert_eq!(filter_apps(&progs, "apps").len(), 1);
        assert_eq!(filter_apps(&progs, "nope").len(), 0);
    }

    /// Enter in the search box picks the first one.
    #[test]
    fn search_puts_names_before_folders() {
        let progs = [
            prog(r"C:\Windows\System32\cmd.exe"),
            prog(r"C:\Apps\GameSystem.exe"),
            prog(r"C:\Windows\System32\mmc.exe"),
            prog(r"C:\Apps\System Monitor.exe"),
            prog(r"C:\Apps\systray.exe"),
        ];
        let found = |q: &str| filter_apps(&progs, q).into_iter().map(|p| p.name.as_str()).collect::<Vec<_>>();
        assert_eq!(found(" SYST "), ["System Monitor.exe", "systray.exe", "GameSystem.exe", "cmd.exe", "mmc.exe"]);
        assert_eq!(found("m"), ["mmc.exe", "cmd.exe", "GameSystem.exe", "System Monitor.exe"]);
        assert_eq!(found(r"system32\m"), ["mmc.exe"]);
        assert_eq!(found(""), ["cmd.exe", "GameSystem.exe", "mmc.exe", "System Monitor.exe", "systray.exe"]);
    }

    // ---- rule rows ----

    #[test]
    fn rule_chips_link_combined_and_missing() {
        let id = |s: &str| LinkId(s.into());
        let mut no_gateway = link("G", "Guest Wi-Fi", LinkKind::WiFi, true);
        no_gateway.has_gateway = false;
        let links = [link("A", "Wi-Fi", LinkKind::WiFi, true), link("E", "Ethernet", LinkKind::Ethernet, false), no_gateway];
        let chip = |i: &str, label: &str, state| Chip { id: id(i), label: label.into(), state };

        let (chips, combined) = rule_chips(&Target::Link(id("A")), &links);
        assert_eq!((chips, combined), (vec![chip("A", "Wi-Fi", LinkState::Usable)], false));

        let target = |ids: &[&str]| Target::Combined {
            links: ids.iter().map(|i| id(i)).collect(),
            sticky_by_destination: true,
        };
        let (chips, combined) = rule_chips(&target(&["A", "zzz"]), &links);
        let missing = chip("zzz", "Missing connection", LinkState::Missing);
        assert_eq!((chips, combined), (vec![chip("A", "Wi-Fi", LinkState::Usable), missing], true));

        let (chips, _) = rule_chips(&target(&["G", "E"]), &links);
        assert_eq!(chips, [chip("G", "Guest Wi-Fi", LinkState::Down), chip("E", "Ethernet", LinkState::Down)]);
    }

    #[test]
    fn the_remove_question_stays_with_its_rule() {
        let rule = |p: &str, to: &str| Rule::new(p, Target::Link(LinkId(to.into())));
        let (a, b, c) = (rule("a.exe", "A"), rule("b.exe", "A"), rule("c.exe", "A"));
        let mut q = RemoveQuestion::default();
        assert_eq!(q.index(&[a.clone(), b.clone()]), None);
        q.open(1, &b, false);
        assert_eq!(q.index(&[a.clone(), b.clone()]), Some(1));
        assert_eq!(q.index(&[c.clone(), a.clone(), b.clone()]), Some(2), "a rule was added above");
        assert_eq!(q.index(&[b.clone(), c.clone()]), Some(0), "one above was removed");

        assert_eq!(q.index(&[c.clone(), a.clone()]), None, "it is gone");
        assert_eq!(q.index(&[a.clone(), b.clone()]), None, "and stays closed if it comes back");
        q.open(0, &b, false);
        assert_eq!(q.index(&[rule("b.exe", "B")]), None, "what it asked about has changed");

        let twice = [b.clone(), a.clone(), b.clone()];
        q.open(2, &b, false);
        assert_eq!(q.index(&twice), Some(2), "a hand-written config may hold a rule twice");
        q.close();
        assert_eq!(q.index(&twice), None);
    }

    // ---- speed history ----

    fn down(samples: &[(&str, u64)]) -> HashMap<LinkId, Throughput> {
        samples
            .iter()
            .map(|(id, bps)| (LinkId((*id).into()), Throughput { down_bps: *bps, ..Default::default() }))
            .collect()
    }

    #[test]
    fn speed_history_keeps_last_30_samples_oldest_first() {
        let mut h = SpeedHistory::new();
        for n in 0..40 {
            h.push(&down(&[("A", n)]));
        }
        let s = h.series(&LinkId("A".into()));
        assert_eq!(s.len(), 30);
        assert_eq!((s[0], s[29]), (10, 39));
        assert!(h.series(&LinkId("B".into())).is_empty(), "unknown link: no samples");
    }

    #[test]
    fn speed_history_counts_a_missing_sample_as_idle() {
        let mut h = SpeedHistory::new();
        h.push(&down(&[("A", 5), ("B", 1)]));
        h.push(&down(&[("B", 2)]));
        h.push(&down(&[("A", 7), ("B", 3)]));
        // One entry per second, so the graphs of all links line up in time.
        assert_eq!(h.series(&LinkId("A".into())), vec![5, 0, 7]);
    }

    #[test]
    fn speed_history_forgets_missing_links() {
        let mut h = SpeedHistory::new();
        h.push(&down(&[("A", 1), ("B", 2)]));
        h.forget_missing(&[LinkId("B".into())]);
        assert!(h.series(&LinkId("A".into())).is_empty());
        assert_eq!(h.series(&LinkId("B".into())), vec![2]);
    }

    #[test]
    fn sparkline_scale_has_1mbps_floor() {
        assert_eq!(sparkline_max(&[]), 1_000_000);
        assert_eq!(sparkline_max(&[0; 30]), 1_000_000);
        assert_eq!(sparkline_max(&[0, 5_000_000]), 5_000_000);
    }

    #[test]
    fn the_engine_gets_only_changed_rules() {
        let rule = |p: &str| Rule::new(p, Target::Link(LinkId("A".into())));
        let mut config = Config { rules: vec![rule("a.exe")], ..Default::default() };
        let mut sent = SentRules::new(&config);
        assert!(!sent.update(&config), "saved without a change");
        config.start_with_windows = true;
        (config.phone_limit_gb, config.phone_month_day) = (Some(5), Some(9));
        assert!(!sent.update(&config), "Start with Windows and phone data are not its business");
        config.rules.push(rule("b.exe"));
        assert!(sent.update(&config) && !sent.update(&config));
        config.rules[0].target = Target::Link(LinkId("B".into()));
        assert!(sent.update(&config));
        config.rules.clear();
        assert!(sent.update(&config));
        config.anticheat_mode = true;
        assert!(sent.update(&config) && !sent.update(&config));
        config.main_link = Some(LinkId("B".into()));
        assert!(sent.update(&config));
    }

    #[test]
    fn status_maps_every_routing_state() {
        let (on, paused) = (to("a.exe", "A"), Rule { paused: true, ..to("b.exe", "A") });
        let rules = [paused.clone(), on];
        assert_eq!(status(Some(RoutingState::On), &rules), Status::RoutingOn);
        assert_eq!(status(Some(RoutingState::On), &rules[..1]), Status::AllPaused);
        assert_eq!(status(Some(RoutingState::Idle), &rules[..1]), Status::AllPaused);
        assert_eq!(status(Some(RoutingState::On), &[]), Status::RoutingOn);
        assert_eq!(status(Some(RoutingState::Idle), &[]), Status::NoRules);
        assert_eq!(status(Some(RoutingState::Stopped), &[paused]), Status::SteppedAside);
        assert_eq!(status(Some(RoutingState::WithoutDriver { restart: false }), &[]), Status::AntiCheat);
        assert_eq!(status(Some(RoutingState::WithoutDriver { restart: true }), &rules), Status::RestartNeeded);
    }

    #[test]
    fn status_before_the_first_report_is_not_a_warning() {
        assert_eq!(status(None, &[]), Status::Starting);
    }

    #[test]
    fn partition_links_shows_up_or_referenced_hides_rest() {
        let links = vec![
            link("D1", "Wi-Fi 2", LinkKind::WiFi, false),
            link("A", "Ethernet", LinkKind::Ethernet, true),
            link("D2", "Wi-Fi 3", LinkKind::WiFi, false),
            link("D3", "Wi-Fi 4", LinkKind::WiFi, false),
            link("B", "iPhone", LinkKind::Tether, true),
            link("D4", "Wi-Fi 5", LinkKind::WiFi, false),
        ];
        let id = |s: &str| LinkId(s.into());
        let cfg = Config {
            rules: vec![
                Rule::new("a.exe", Target::Link(id("D2"))),
                Rule::new(
                    "b.exe",
                    Target::Combined { links: vec![id("A"), id("D4")], sticky_by_destination: true },
                ),
            ],
            ..Default::default()
        };
        let ids = |v: Vec<&Link>| v.iter().map(|l| l.id.0.clone()).collect::<Vec<_>>();
        let (shown, other) = partition_links(&links, &cfg);
        assert_eq!(ids(shown), ["A", "D2", "B", "D4"]);
        assert_eq!(ids(other), ["D1", "D3"]);
    }
}
