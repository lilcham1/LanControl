//! Ties config rules, the link monitor, the picker, the flow table and the
//! router together, and reports to the UI.
//!
//! Structure: [`EngineCore`] holds all decision state and is driven by plain
//! method calls (no threads, no WinDivert), so it is unit-tested directly.
//! [`Engine::spawn`] is the thin wrapper: one thread that `select!`s on
//! commands, link events, socket events and a 1 s tick, and owns the
//! WinDivert pieces (socket listener, [`Router`]).
//!
//! In Anti-cheat mode nothing of WinDivert is used: no router runs, the
//! listener is not started, and [`crate::direct`] routes instead ([`Mode`]).
//!
//! Router lifecycle: started when the config has rules (retried on the next
//! SetConfig if it cannot start). When the rules go away it keeps running
//! until no redirected flow is left (checked every tick), then stops and the
//! flow table is cleared; see `router_action`. The socket listener is started lazily the first time rules become
//! non-empty and then kept for the engine's lifetime (it has no stop);
//! its events are ignored while no router runs.
//! If the router fails open (a router thread died or hung; see `divert`),
//! the engine notices before its next flow-table access (checked first on
//! every event and tick), sends [`FAIL_OPEN_TEXT`], then drops the router
//! without waiting for it and switches to a fresh flow table: the old one
//! may be locked forever by a stuck router thread, so it is abandoned, never
//! cleared. Routing restarts on the next SetConfig, unless it failed open
//! [`MAX_QUICK_TRIPS`] times in a row, each within [`HEALTHY_FOR`] of its
//! start: a router that keeps failing would cost about a second of broken
//! default-link traffic per config edit, so the UI then says to restart
//! LanControl instead (review #30). Counters are logged every 10 s.
//!
//! A flow never changes route mid-life: a connection is redirected only if
//! the router could have seen its first packet, i.e. its local address was in
//! the active outbound filter when it connected (`EngineCore::filters_applied`
//! records since when) and its socket event is not [`LATE_EVENT`] late.
//! Otherwise its first packet may already have left unrewritten, so it is
//! recorded Default for life.
//!
//! The engine never blocks on the flow table or the link list: both are
//! shared with router threads, so they are taken with a deadline
//! ([`FLOWS_WAIT`]); an operation that cannot get them is skipped and logged.
//!
//! Quit: the router is stopped (bounded; see `divert`), the link-event
//! receiver is dropped and the monitor thread joined with a deadline (it
//! notices within its 1 s throughput period). The socket listener thread is NOT joined: it sits
//! in a blocking receive and only notices the dropped receiver at its next
//! event. It is detached; process exit closes its sniff-only handle.

use crate::config::{self, Config, Rule, Target};
use crate::direct::{self, Conn, Direct, Net};
use crate::divert::socket::{self, SocketEvent};
use crate::divert::{self, Router, Shared};
use crate::flow::{FlowTable, Route};
use crate::links::{self, Link, LinkEvent, LinkId, PinnedV6, Throughput};
use crate::meter::{Meter, Seen};
use crate::net::{FiveTuple, Proto};
use crate::picker::{self, Decision, Picker};
use crate::procs::ExeCache;
use crate::usage::is_phone;
use crate::{deadline, log_error, log_info, log_warn};
use crossbeam_channel::{Receiver, Sender, never, select, tick, unbounded};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// At most one "unavailable" notice per rule in this window, also when its
/// connection comes and goes quickly.
const NOTICE_EVERY: Duration = Duration::from_secs(60);
const TICK: Duration = Duration::from_secs(1);
/// How often router and socket-event counters are logged.
const STATS_EVERY: Duration = Duration::from_secs(10);
/// Longest the engine waits for the flow table or link list. Longer than
/// the watchdog's limit, so a router thread stuck holding one has tripped
/// the fail-open by the time the engine gives up.
pub const FLOWS_WAIT: Duration = Duration::from_millis(1500);
/// A socket event processed this long after its connect is too late to
/// redirect: its flow's first packet left long ago, either seen by the
/// router (held at most 15 ms, then recorded Default) or not captured at all.
/// Below the 2 s after which the router may drop a Default entry (a new SYN
/// on a stale tuple, a finished close), so a late event can never find the
/// entry gone and redirect a live flow.
pub const LATE_EVENT: Duration = Duration::from_secs(1);
/// The same for the count of phone data per program, where it is only a
/// matter of which connection some bytes count for.
const COUNT_WAIT: Duration = Duration::from_millis(50);
/// Longest the engine waits for the link monitor thread on quit.
const MONITOR_JOIN: Duration = Duration::from_secs(3);

/// Shown when the router failed open (a router thread died).
pub const FAIL_OPEN_TEXT: &str =
    "Routing stopped after an internal error; your connections are back to normal. Details in lancontrol.log.";

/// What the engine tells the UI.
#[derive(Clone, Debug, PartialEq)]
pub enum UiEvent {
    Links(Vec<Link>),
    Throughput(HashMap<LinkId, Throughput>),
    /// Bytes each program sent and received over phones in the last second.
    /// Comes every second while there is a phone.
    PhoneApps(HashMap<PathBuf, u64>),
    Notice(String),
    Error(String),
    /// Sent once at engine start, then only when it changes.
    Routing(RoutingState),
}

/// Whether traffic is being routed. Only a report for the UI: nothing in the
/// engine acts on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutingState {
    /// The rules work. No router runs if they only name the default link.
    On,
    /// No rules, or all are paused (also while the router drains then).
    Idle,
    /// A router is needed but none runs: it failed open, could not start,
    /// or was given up.
    Stopped,
    /// Anti-cheat mode. `restart`: the driver is still loaded.
    WithoutDriver { restart: bool },
}

pub fn routing_state(running: bool, has_rules: bool, needed: bool) -> RoutingState {
    match (running, has_rules, needed) {
        (_, false, _) => RoutingState::Idle,
        (false, true, true) => RoutingState::Stopped,
        _ => RoutingState::On,
    }
}

/// What the UI tells the engine.
#[derive(Clone, Debug)]
pub enum Command {
    SetConfig(Config),
    Quit,
}

/// The PIDs of the idle process and System. System emits duplicate connect
/// events for existing flows and for the router's own rewritten tuples.
pub fn is_system_pid(pid: u32) -> bool {
    pid == 0 || pid == 4
}

/// Chooses the route for a new connection. `exe` is the process's program
/// path, if known. Returns a notice text when the rule's links are all
/// unavailable (rate limiting is the caller's job).
pub fn decide(
    ev: &SocketEvent,
    exe: Option<&Path>,
    cfg: &Config,
    picker: &mut Picker,
    links: &[Link],
    tp: &HashMap<LinkId, Throughput>,
    table: &FlowTable,
) -> (Route, Option<String>) {
    let Some(exe) = exe else { return (Route::Default, None) };
    let Some(rule) = cfg.rule_for(exe) else { return (Route::Default, None) };
    let free = |flow: &FiveTuple, addr: SocketAddr| table.can_rewrite_to(flow, addr);
    match picker.pick(rule, &ev.tuple, links, tp, &free) {
        Decision::Redirect { link, local } => (Route::Redirect { link, rewritten_local: local }, None),
        Decision::Default => (Route::Default, None),
        Decision::FallbackToDefault { wanted } => (Route::Default, Some(unavailable_text(rule, &wanted, links))),
    }
}

/// [`decide`] for a flow that must stay Default (its first packet may have
/// left unrewritten): no pick, only the rule's "unavailable" notice.
fn decide_missed(ev: &SocketEvent, exe: Option<&Path>, cfg: &Config, links: &[Link]) -> Option<String> {
    let rule = cfg.rule_for(exe?)?;
    let wanted = picker::unavailable(rule, &ev.tuple, links)?;
    Some(unavailable_text(rule, &wanted, links))
}

/// For the user, so a link that is not in `links` has no name to show: its
/// id would mean nothing to them.
fn unavailable_text(rule: &Rule, wanted: &[LinkId], links: &[Link]) -> String {
    let names: Vec<&str> = wanted.iter().filter_map(|w| link_name(links, w)).collect();
    let what = match (names.join(" + "), wanted.len() - names.len()) {
        (names, 0) => format!("{names} unavailable"),
        (none, 1) if none.is_empty() => "its connection is missing".into(),
        (none, _) if none.is_empty() => "its connections are missing".into(),
        (names, 1) => format!("{names} unavailable and another connection missing"),
        (names, n) => format!("{names} unavailable and {n} connections missing"),
    };
    format!("{}: {what}, using default connection", rule.label())
}

/// A port of [`divert::FRESH_PORTS`] at `ip` that nobody uses, or used lately.
fn fresh_port(
    next: &mut u16,
    flows: &FlowTable,
    flow: &FiveTuple,
    ip: IpAddr,
    sockets: &[(SocketAddr, u32)],
) -> Option<u16> {
    let (first, count) = (*divert::FRESH_PORTS.start(), divert::FRESH_PORTS.len() as u16);
    (0..count).find_map(|_| {
        *next = (*next + 1) % count;
        let port = first + *next;
        let at = SocketAddr::new(ip, port);
        let free = sockets.iter().all(|(s, _)| s.port() != port) && flows.can_rewrite_to(flow, at) && !flows.is_lingering(at);
        free.then_some(port)
    })
}

/// The flow table, if it can be had within `wait`.
fn lock_flows(shared: &Shared, wait: Duration) -> Option<MutexGuard<'_, FlowTable>> {
    deadline::lock_within(&shared.flows, wait)
}

/// Friendly name of a link, if it is in `links`.
fn link_name<'a>(links: &'a [Link], id: &LinkId) -> Option<&'a str> {
    links.iter().find(|l| &l.id == id).map(|l| l.name.as_str())
}

fn is_unspecified(ip: IpAddr) -> bool {
    ip.is_unspecified() || matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some_and(|v4| v4.is_unspecified()))
}

/// Counts of what happened to socket events (diagnostics and tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    /// pid 0 / 4.
    pub system: u64,
    /// Unspecified local address and no default address of that family.
    pub no_default_addr: u64,
    /// Local address is not the default link's: recorded as Default.
    pub bound_elsewhere: u64,
    /// The tuple was already in the table (router recorded it first).
    pub late: u64,
    /// A ruled program's connection recorded Default because its first
    /// packet may already have left unrewritten: the local address was not
    /// in the active outbound filter when it connected, or the event came
    /// [`LATE_EVENT`] late. (Unruled ones count as `defaulted`.)
    pub missed: u64,
    pub redirected: u64,
    pub defaulted: u64,
    /// UDP flows a peer started (ACCEPT events): always Default.
    pub accepted: u64,
    /// Engine operations skipped because the flow table or link list stayed
    /// locked for [`FLOWS_WAIT`] (a stuck router thread).
    pub lock_busy: u64,
}

/// A rule that fell back to the default link and is waiting for some of its
/// links to come back.
struct Waiting {
    program: String,
    links: HashSet<LinkId>,
}

/// All engine state and decisions, without threads or WinDivert handles.
/// A running UDP flow that was moved to a connection of its rule.
struct Switched {
    exe: PathBuf,
    wanted: Vec<LinkId>,
    /// Its peer did not follow, so it is back and stays while `wanted` does.
    kept: bool,
}

pub struct EngineCore {
    cfg: Config,
    picker: Picker,
    links: Vec<Link>,
    tp: HashMap<LinkId, Throughput>,
    shared: Arc<Shared>,
    /// [`Rule::key`] → when its last "unavailable" notice went out.
    last_fallback_notice: HashMap<String, Instant>,
    /// [`Rule::key`] → links it is waiting on.
    waiting: HashMap<String, Waiting>,
    counters: Counters,
    /// For [`fresh_port`].
    next_port: u16,
    /// Running UDP flows that [`align_udp`](Self::align_udp) moved.
    switched: HashMap<FiveTuple, Switched>,
    /// Local addresses the active outbound filter captures, and since when
    /// (the swap that added them). Only a connect at or after that time has
    /// its first packet seen by the router, so only such a flow may be
    /// redirected. Empty while no router runs.
    captured: HashMap<IpAddr, Instant>,
    /// The LAN range the active outbound filter leaves alone
    /// ([`divert::bypassed_lan`] of the links it was built for). It can
    /// differ from that of `links` while a filter update keeps failing.
    active_lan: Option<(Ipv4Addr, Ipv4Addr)>,
    /// Addresses the active inbound filter captures. A flow is redirected
    /// only to one of them: its replies would not be mapped back otherwise.
    /// Differs from the links' addresses only while an update keeps failing.
    replies: HashSet<IpAddr>,
    /// [`FLOWS_WAIT`]; shorter in tests.
    flows_wait: Duration,
    /// IPv6 addresses live redirected flows use, shared with the link
    /// monitor so it never drops them from a link (review N3). Never taken
    /// together with another lock (review m5).
    pinned_v6: PinnedV6,
    /// UDP flows that a peer started: they never change route, see
    /// [`EngineCore::on_accept`].
    accepted: HashSet<FiveTuple>,
    /// Size of `accepted` at which flows that are gone are taken out of it.
    accepted_limit: usize,
}

const ACCEPTED_MIN: usize = 1024;

impl EngineCore {
    pub fn new(cfg: Config, links: Vec<Link>, seed: u64) -> EngineCore {
        let shared = Arc::new(Shared::new(links.clone()));
        let core = EngineCore {
            cfg,
            picker: Picker::new(seed),
            links,
            tp: HashMap::new(),
            shared,
            last_fallback_notice: HashMap::new(),
            waiting: HashMap::new(),
            counters: Counters::default(),
            next_port: (seed % 1999) as u16,
            switched: HashMap::new(),
            captured: HashMap::new(),
            active_lan: None,
            replies: HashSet::new(),
            flows_wait: FLOWS_WAIT,
            pinned_v6: PinnedV6::default(),
            accepted: HashSet::new(),
            accepted_limit: ACCEPTED_MIN,
        };
        core.note_steam();
        core
    }

    /// Tells the router whether a rule sends Steam out another link than the
    /// default one ([`divert::dns`]).
    fn note_steam(&self) {
        let leaves = divert::dns::steam_leaves_default(&self.cfg, &self.links);
        self.shared.steam_leaves_default.store(leaves, Ordering::Relaxed);
    }

    /// The set the link monitor must keep (see `pinned_v6`).
    pub fn pinned_v6(&self) -> PinnedV6 {
        self.pinned_v6.clone()
    }

    /// Pins every IPv6 address a redirect of a flow from `local` could use:
    /// its own and each link's preferred one. Done before the decision, so
    /// that it needs no other lock and no enumeration can drop one first;
    /// the next tick unpins those no flow uses.
    fn pin_v6(&self, local: IpAddr) {
        let IpAddr::V6(local) = local else { return };
        let mut p = self.pinned_v6.lock().unwrap_or_else(|e| e.into_inner());
        p.insert(local);
        p.extend(self.links.iter().filter(|l| !l.is_default && l.usable()).filter_map(|l| l.v6));
    }

    /// Counts and logs an operation skipped because a shared lock stayed busy.
    fn lock_busy(&mut self, what: &str) {
        self.counters.lock_busy += 1;
        let n = self.counters.lock_busy;
        if n <= 10 || n.is_power_of_two() {
            log_error!("engine: {what} skipped: lock busy for {} ms (#{n})", self.flows_wait.as_millis());
        }
    }

    /// State shared with the router (flow table and links).
    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn links(&self) -> &[Link] {
        &self.links
    }

    pub fn counters(&self) -> Counters {
        self.counters
    }

    /// Both of the router's filters now match the current links (a start).
    pub fn filters_applied(&mut self, at: Instant) {
        self.filters_updated(true, true, at);
    }

    /// A filter update ended at `at`; `outbound`, `inbound`: that active
    /// filter now matches the current links. One can fail without the other
    /// (review R1-1), so what each captures is recorded by itself.
    pub fn filters_updated(&mut self, outbound: bool, inbound: bool, at: Instant) {
        if outbound {
            self.outbound_applied(at);
        }
        if inbound {
            self.replies = divert::inbound_destinations(&self.links).into_iter().collect();
        }
    }

    /// The active outbound filter matches the current links since `at`. Newly captured addresses
    /// count from `at`; ones already captured keep their time.
    ///
    /// If the filter now captures LAN destinations the previous one left
    /// alone, every address counts from `at`: a connection made before it
    /// may have sent its first packet past the router.
    fn outbound_applied(&mut self, at: Instant) {
        let lan = divert::bypassed_lan(&self.links);
        if let Some((lo, hi)) = self.active_lan
            && !lan.is_some_and(|(l, h)| l <= lo && hi <= h)
        {
            self.captured.clear();
        }
        self.active_lan = lan;
        let now: HashSet<IpAddr> = divert::outbound_sources(&self.links).into_iter().collect();
        self.captured.retain(|a, _| now.contains(a));
        for a in now {
            self.captured.entry(a).or_insert(at);
        }
    }

    /// Whether a flow to `remote` is never redirected: its packets pass the
    /// router by, under the active filter or under the one for the current
    /// links (which replaces it as soon as an update succeeds), or it is the
    /// default link's subnet broadcast.
    fn bypasses(&self, remote: IpAddr) -> bool {
        divert::bypasses_router(remote, &self.links)
            || self.links.iter().any(|l| l.is_default && l.is_broadcast(remote))
            || matches!((remote, self.active_lan), (IpAddr::V4(a), Some((lo, hi))) if (lo..=hi).contains(&a))
    }

    /// Whether the router saw the first packet of a flow from `local` that
    /// connected at `at`: its address was in the active outbound filter then.
    fn was_captured(&self, local: IpAddr, at: Instant) -> bool {
        self.captured.get(&local).is_some_and(|since| *since <= at)
    }

    /// New rules. Notice state of removed rules is dropped; a rule that now
    /// targets other links only keeps waiting for links it still wants, so
    /// no "back" notice is given for a link it no longer uses (review #22).
    pub fn set_config(&mut self, cfg: Config) {
        let wants: HashMap<String, HashSet<LinkId>> = cfg
            .rules
            .iter()
            .filter(|r| !r.paused)
            .map(|r| {
                let links: HashSet<LinkId> = match &r.target {
                    Target::Link(id) => [id.clone()].into(),
                    Target::Combined { links, .. } => links.iter().cloned().collect(),
                };
                (r.key(), links)
            })
            .collect();
        self.last_fallback_notice.retain(|k, _| wants.contains_key(k));
        self.waiting.retain(|k, w| {
            let Some(still) = wants.get(k) else { return false };
            w.links.retain(|id| still.contains(id));
            !w.links.is_empty()
        });
        self.cfg = cfg;
        let forgot = lock_flows(&self.shared, self.flows_wait).map(|mut f| f.forget_asleep());
        if forgot.is_none() {
            self.lock_busy("a change of the rules");
        }
        self.note_steam();
    }

    /// Handles one connect event; `exe` is the program path of `ev.pid`.
    pub fn on_socket_event(&mut self, ev: SocketEvent, exe: Option<PathBuf>, now: Instant) -> Option<UiEvent> {
        if is_system_pid(ev.pid) {
            self.counters.system += 1;
            return None;
        }
        if ev.accepted {
            self.on_accept(ev, now);
            return None;
        }
        let mut ev = ev;
        let default = self.links.iter().find(|l| l.is_default);
        let default_addr = default.and_then(|l| l.addr_for(ev.tuple.local.ip()));
        let local_ip = ev.tuple.local.ip();
        if is_unspecified(local_ip) {
            // Packets will carry the default link's address (that is what
            // the router's outbound capture matches).
            let Some(ip) = default_addr else {
                self.counters.no_default_addr += 1;
                return None;
            };
            ev.tuple.local.set_ip(ip);
        } else if !default.is_some_and(|l| l.has_addr(local_ip)) {
            // (Any default-link address counts, IPv6 temporary ones too:
            // Windows sources most IPv6 connections from those.)
            // Bound to another link's (or an unknown) address: it already goes
            // where it is bound. Record it so redirects cannot collide with it.
            let Some(mut flows) = lock_flows(&self.shared, self.flows_wait) else {
                self.lock_busy("socket event");
                return None;
            };
            if flows.lookup_outbound(&ev.tuple, now).is_none() {
                flows.insert(ev.tuple, Route::Default, now);
            }
            drop(flows);
            self.counters.bound_elsewhere += 1;
            return None;
        }

        if exe.as_deref().and_then(|e| self.cfg.rule_for(e)).is_some() {
            self.pin_v6(ev.tuple.local.ip());
        }
        let Some(mut flows) = lock_flows(&self.shared, self.flows_wait) else {
            self.lock_busy("socket event");
            return None;
        };
        // A Default entry created before this connect belongs to an earlier
        // connection on the same tuple. One created since is this
        // connection's first packet, already passed by the router (its
        // 15 ms hold timed out): it is respected however late this event is.
        if ev.tuple.proto == Proto::Tcp {
            flows.take_default_created_before(&ev.tuple, ev.at);
        }
        if flows.lookup_outbound(&ev.tuple, now).is_some() {
            self.counters.late += 1;
            return None;
        }
        // A flow never changes route mid-life. If its first packet may have
        // left unrewritten (its address was not in the active outbound
        // filter at connect time, or the event is too late), it stays
        // Default. Its rule's "unavailable" notice still applies.
        let missed = !self.was_captured(ev.tuple.local.ip(), ev.at)
            || now.saturating_duration_since(ev.at) >= LATE_EVENT;
        let (route, notice) = if missed {
            // Counted as missed only for a ruled program (unruled ones go
            // Default anyway), so the counter shows rules not applying.
            if exe.as_deref().and_then(|e| self.cfg.rule_for(e)).is_some() {
                self.counters.missed += 1;
            } else {
                self.counters.defaulted += 1;
            }
            (Route::Default, decide_missed(&ev, exe.as_deref(), &self.cfg, &self.links))
        } else if self.bypasses(ev.tuple.remote.ip()) {
            // Multicast, broadcast, or a LAN no other link is on: the router
            // never sees these packets (review M14).
            self.counters.defaulted += 1;
            (Route::Default, None)
        } else {
            let (route, notice) =
                decide(&ev, exe.as_deref(), &self.cfg, &mut self.picker, &self.links, &self.tp, &flows);
            let route = match route {
                Route::Redirect { rewritten_local, .. } if !self.replies.contains(&rewritten_local) => Route::Default,
                r => r,
            };
            match route {
                Route::Redirect { .. } => self.counters.redirected += 1,
                Route::Default => self.counters.defaulted += 1,
            }
            (route, notice)
        };
        flows.insert(ev.tuple, route, now);
        drop(flows);
        self.accepted.remove(&ev.tuple);

        let text = notice?;
        // decide only returns a notice when a rule matched.
        let rule = self.cfg.rule_for(exe.as_deref()?)?;
        let key = rule.key();
        let wanted: Vec<LinkId> = match &rule.target {
            Target::Link(id) => vec![id.clone()],
            Target::Combined { links, .. } => links.clone(),
        };
        let down: HashSet<LinkId> = wanted
            .into_iter()
            .filter(|id| !self.links.iter().any(|l| &l.id == id && l.usable()))
            .collect();
        if down.is_empty() {
            // Every wanted link is usable but lacks the flow's IP family:
            // nothing is "unavailable", so no notice.
            return None;
        }
        let program = rule.label();
        let w = self.waiting.entry(key.clone()).or_insert_with(|| Waiting { program, links: HashSet::new() });
        // Once for each connection that goes: it is said again only after it
        // came back ("back" notice) and went again.
        let news = down.iter().any(|id| !w.links.contains(id));
        w.links.extend(down);
        if !news || self.last_fallback_notice.get(&key).is_some_and(|t| now.saturating_duration_since(*t) < NOTICE_EVERY) {
            return None;
        }
        log_info!("{}: waiting for {:?}", w.program, w.links);
        self.last_fallback_notice.insert(key, now);
        Some(UiEvent::Notice(text))
    }

    /// A peer contacted a UDP socket first (review M13): the replies must
    /// come from the address it contacted, so the flow is Default for life,
    /// whatever the program's rule. Recorded now so the first reply is not
    /// held for a decision that would never come. An existing entry wins.
    ///
    /// Also for another link's address: some program there talks to this
    /// peer, so no flow to the same peer may be rewritten to that address
    /// and port (review R1-2). Flows to other peers still may (review m1).
    fn on_accept(&mut self, ev: SocketEvent, now: Instant) {
        let mut tuple = ev.tuple;
        if is_unspecified(tuple.local.ip()) {
            let default = self.links.iter().find(|l| l.is_default);
            let Some(ip) = default.and_then(|l| l.addr_for(tuple.remote.ip())) else {
                self.counters.no_default_addr += 1;
                return;
            };
            tuple.local.set_ip(ip);
        }
        let Some(mut flows) = lock_flows(&self.shared, self.flows_wait) else {
            self.lock_busy("accept event");
            return;
        };
        if flows.lookup_outbound(&tuple, now).is_none() {
            flows.insert(tuple, Route::Default, now);
            self.accepted.insert(tuple);
            if self.accepted.len() >= self.accepted_limit {
                self.accepted.retain(|t| flows.route(t).is_some());
                self.accepted_limit = ACCEPTED_MIN.max(2 * self.accepted.len());
            }
        }
        drop(flows);
        self.counters.accepted += 1;
    }

    /// Moves the running UDP flows of programs to a connection of their rule,
    /// or back to the default one: a match in progress, whose socket nobody
    /// else can close. The program keeps its socket and its peer sees a new
    /// address, as after a cable was pulled; what the peer still sends to the
    /// old one arrives too. Flows on one of the rule's connections already
    /// stay. `sockets`: the open UDP sockets and their processes. Returns the
    /// programs, once per flow.
    pub fn align_udp(
        &mut self,
        sockets: &[(SocketAddr, u32)],
        mut program: impl FnMut(u32) -> Option<PathBuf>,
        now: Instant,
    ) -> Vec<PathBuf> {
        let Some(default) = self.links.iter().find(|l| l.is_default).cloned() else { return Vec::new() };
        let Some(flows) = lock_flows(&self.shared, COUNT_WAIT) else { return Vec::new() };
        let running = flows.udp_flows();
        self.switched.retain(|t, _| flows.route(t).is_some());
        drop(flows);

        // The programs are looked up while the table is free.
        let mut owners: HashMap<u16, Vec<(IpAddr, u32)>> = HashMap::new();
        for (local, pid) in sockets.iter().filter(|(_, pid)| !is_system_pid(*pid)) {
            owners.entry(local.port()).or_default().push((local.ip(), *pid));
        }
        let mut exes: HashMap<u32, Option<PathBuf>> = HashMap::new();
        let mut todo = Vec::new();
        for (tuple, route) in running {
            let ip = tuple.local.ip();
            // Bound to another link by its program, or not seen by the router.
            if !default.has_addr(ip)
                || !self.was_captured(ip, now)
                || self.bypasses(tuple.remote.ip())
                || self.accepted.contains(&tuple)
            {
                continue;
            }
            let Some(at) = owners.get(&tuple.local.port()) else { continue };
            let owner = at.iter().find(|(a, _)| *a == ip).or_else(|| at.iter().find(|(a, _)| is_unspecified(*a)));
            let Some((_, pid)) = owner else { continue };
            let Some(exe) = exes.entry(*pid).or_insert_with(|| program(*pid)).clone() else { continue };
            let wanted = match self.cfg.rule_for(&exe).map(|r| r.target.clone()) {
                Some(Target::Link(id)) => vec![id],
                Some(Target::Combined { links, .. }) => links,
                None => vec![default.id.clone()],
            };
            let here = match &route {
                Route::Redirect { link, .. } => link,
                Route::Default => &default.id,
            };
            if wanted.contains(here) {
                // Wanted here again: the next switch is a new try.
                self.switched.retain(|t, s| *t != tuple || !s.kept);
                continue;
            }
            if self.switched.get(&tuple).is_some_and(|s| s.kept && s.wanted == wanted) || !self.links.iter().any(|l| l.usable() && wanted.contains(&l.id)) {
                continue;
            }
            todo.push((tuple, *pid, exe, wanted));
        }
        for (tuple, ..) in &todo {
            self.pin_v6(tuple.local.ip());
        }

        let mut moved = Vec::new();
        let Some(mut flows) = lock_flows(&self.shared, self.flows_wait) else {
            self.lock_busy("switching a running program");
            return moved;
        };
        // The port is chosen below, so none is taken yet.
        let any_port = FlowTable::new();
        // Flows of one socket get the same port, as they had before.
        let mut ports: HashMap<(SocketAddr, IpAddr), u16> = HashMap::new();
        for (tuple, pid, exe, wanted) in todo {
            if flows.route(&tuple).is_none() {
                continue;
            }
            let ev = SocketEvent { pid, tuple, at: now, accepted: false };
            let (route, _) = decide(&ev, Some(&exe), &self.cfg, &mut self.picker, &self.links, &self.tp, &any_port);
            let fits = match &route {
                Route::Redirect { rewritten_local, .. } => self.replies.contains(rewritten_local),
                Route::Default => wanted.contains(&default.id),
            };
            if fits {
                let ip = match &route {
                    Route::Redirect { rewritten_local, .. } => *rewritten_local,
                    Route::Default => tuple.local.ip(),
                };
                // If it was at that address before, the peer can take it for
                // the session that ended there, and ignore it, unless it comes
                // from another port. Nobody knows where it was: Windows may
                // have moved it, or LanControl was started since.
                let known = ports.get(&(tuple.local, ip)).copied();
                let mut port = known.filter(|p| flows.can_rewrite_to(&tuple, SocketAddr::new(ip, *p)));
                port = port.or_else(|| flows.sibling_port(&tuple, ip));
                port = port.or_else(|| fresh_port(&mut self.next_port, &flows, &tuple, ip, sockets));
                let route = match port {
                    Some(port) => {
                        ports.insert((tuple.local, ip), port);
                        match route {
                            Route::Default => Route::Redirect { link: default.id.clone(), rewritten_local: ip },
                            r => r,
                        }
                    }
                    None if route != Route::Default && !flows.can_rewrite_to(&tuple, SocketAddr::new(ip, tuple.local.port())) => continue,
                    None => route,
                };
                flows.switch(tuple, route, port, now);
                self.switched.insert(tuple, Switched { exe: exe.clone(), wanted, kept: false });
                moved.push(exe);
            }
        }
        moved
    }

    /// Notes which ports the filters must name. Returns whether they differ
    /// from the last ones: then update the filters.
    pub fn note_ports(&self) -> bool {
        let Some(flows) = lock_flows(&self.shared, self.flows_wait) else { return false };
        let now = divert::Ports { held: flows.held_ports(), left: flows.left_ports() };
        drop(flows);
        let mut ports = self.shared.ports.lock().unwrap_or_else(|e| e.into_inner());
        let differ = *ports != now;
        *ports = now;
        differ
    }

    /// Takes switches back that the peer does not follow, before the program
    /// loses it. Returns what to tell the user.
    pub fn undo_failed_switches(&mut self, now: Instant) -> Vec<UiEvent> {
        if self.switched.is_empty() {
            return Vec::new();
        }
        let Some(mut flows) = lock_flows(&self.shared, self.flows_wait) else { return Vec::new() };
        let answered = flows.take_answered();
        if let Some(longest) = answered.iter().max() {
            log_info!("{} switched flow(s) answered on the new connection, after at most {} ms", answered.len(), longest.as_millis());
        }
        for report in flows.take_reports(now).iter().take(8) {
            log_info!("switched flow, packets in each second after: {report}");
        }
        let mut told = Vec::new();
        let mut out = Vec::new();
        for tuple in flows.failed_trials(now) {
            let link = match flows.undo_switch(tuple, now) {
                Some(Route::Redirect { link, .. }) => Some(link),
                Some(Route::Default) => self.links.iter().find(|l| l.is_default).map(|l| l.id.clone()),
                None => continue,
            };
            log_warn!("a switched flow was still answered on the old connection only: moved back there");
            let Some(s) = self.switched.get_mut(&tuple) else { continue };
            s.kept = true;
            if !told.contains(&s.exe) {
                told.push(s.exe.clone());
                let name = self.links.iter().find(|l| Some(&l.id) == link.as_ref()).map_or("its connection", |l| l.name.as_str());
                let program = s.exe.file_stem().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                out.push(UiEvent::Notice(format!(
                    "{program} stays on {name} for now: its server didn't follow the switch. New connections use the new one."
                )));
            }
        }
        out
    }

    /// Before the flows of connections that are gone are forgotten: a running
    /// UDP flow goes on over the default link, from a new port.
    fn rescue_udp(next_port: &mut u16, flows: &mut FlowTable, links: &[Link], now: Instant) {
        let Some(home) = links.iter().find(|l| l.is_default && l.usable()) else { return };
        let gone = |route: &Route| match route {
            Route::Redirect { link, rewritten_local } => {
                !links.iter().any(|l| l.id == *link && l.usable() && l.has_addr(*rewritten_local))
            }
            Route::Default => false,
        };
        let mut lost = flows.udp_flows();
        lost.retain(|(t, r)| home.has_addr(t.local.ip()) && gone(r));
        if lost.is_empty() {
            return;
        }
        let sockets = direct::udp_sockets();
        for (tuple, _) in &lost {
            let ip = tuple.local.ip();
            let port = flows.sibling_port(tuple, ip).or_else(|| fresh_port(next_port, flows, tuple, ip, &sockets));
            if port.is_some() {
                flows.switch(*tuple, Route::Redirect { link: home.id.clone(), rewritten_local: ip }, port, now);
            }
        }
        log_info!("{} running UDP flow(s) moved to the default connection: theirs is gone", lost.len());
    }

    /// The UDP flows of programs whose packets Windows sends from
    /// another address, `.1`, now that the default link changed.
    fn uprooted(flows: &FlowTable, old: &[Link], links: &[Link]) -> Vec<(FiveTuple, IpAddr, Route)> {
        let was = old.iter().find(|l| l.is_default);
        let home = links.iter().find(|l| l.is_default && l.usable());
        let (Some(was), Some(home)) = (was, home) else { return Vec::new() };
        let moved = |(t, route): (FiveTuple, Route)| {
            let ip = t.local.ip();
            let gone = was.has_addr(ip) && !home.has_addr(ip);
            home.addr_for(ip).filter(|_| gone && !divert::bypasses_router(t.remote.ip(), links)).map(|to| (t, to, route))
        };
        flows.udp_flows().into_iter().filter_map(moved).collect()
    }

    /// They go on over the connection they were on, or the default one if
    /// that is gone. From a new port: their peers may have seen the packets
    /// that Windows has sent since, and follow only to an address they do not
    /// know.
    fn replant(
        &mut self,
        flows: &mut FlowTable,
        uprooted: Vec<(FiveTuple, IpAddr, Route)>,
        links: &[Link],
        now: Instant,
    ) {
        let Some(home) = links.iter().find(|l| l.is_default && l.usable()) else { return };
        if uprooted.is_empty() {
            return;
        }
        let sockets = direct::udp_sockets();
        for (old, ip, route) in &uprooted {
            flows.forget(old);
            // Not moved: Windows does what it does without LanControl.
            if *route == Route::Default {
                continue;
            }
            let key = FiveTuple { local: SocketAddr::new(*ip, old.local.port()), ..*old };
            let (link, at) = match route {
                Route::Redirect { link, rewritten_local: at } if links.iter().any(|l| l.id == *link && l.usable() && l.has_addr(*at)) => (link, at),
                _ => (&home.id, ip),
            };
            let port = flows.sibling_port(&key, *at).or_else(|| fresh_port(&mut self.next_port, flows, &key, *at, &sockets));
            if port.is_none() {
                continue;
            }
            flows.switch(key, Route::Redirect { link: link.clone(), rewritten_local: *at }, port, now);
            if let Some(s) = self.switched.remove(old) {
                self.switched.insert(key, s);
            }
        }
        let kept = uprooted.iter().filter(|(_, _, route)| *route != Route::Default).count();
        log_info!("the default connection changed: {kept} moved UDP flow(s) kept");
    }

    /// How much each program used of phone data, of what was `seen`. `exe`
    /// gives the program of a process. Programs that are gone already, and
    /// Windows itself, are left out.
    pub fn phone_apps(
        &self,
        seen: HashMap<Seen, u64>,
        mut exe: impl FnMut(u32) -> Option<PathBuf>,
    ) -> HashMap<PathBuf, u64> {
        // The programs are looked up after the table is free again.
        let mut pids: HashMap<u32, u64> = HashMap::new();
        {
            let flows = lock_flows(&self.shared, COUNT_WAIT);
            for (seen, bytes) in seen {
                let [a, b] = seen.ends;
                let own = |end: SocketAddr| self.links.iter().find(|l| l.has_addr(end.ip()));
                let Some((local, remote, link)) =
                    own(a).map(|l| (a, b, l)).or_else(|| own(b).map(|l| (b, a, l)))
                else {
                    continue;
                };
                let tuple = FiveTuple { proto: seen.proto, local, remote };
                let link = match flows.as_ref().and_then(|f| f.route(&tuple)) {
                    Some(Route::Redirect { link, .. }) => self.links.iter().find(|l| l.id == *link),
                    _ => Some(link),
                };
                if link.is_some_and(is_phone) {
                    *pids.entry(seen.pid).or_insert(0) += bytes;
                }
            }
            drop(flows);
        }
        let mut apps = HashMap::new();
        for (pid, bytes) in pids {
            if let Some(path) = exe(pid) {
                *apps.entry(path).or_insert(0) += bytes;
            }
        }
        apps
    }

    /// The open connections in `conns` that are on another link than their
    /// program's rule wants, or that a rule redirected while the program has
    /// none now. Closed, their programs open new ones, which go the right
    /// way: so a rule applies to programs that already run. Not for a rule
    /// without a usable link: a new connection would go the same way.
    /// `program` gives the program of a process. The programs of the rules
    /// in `respread` (by [`Rule::key`]) just got more than one connection:
    /// all their connections go, so that they come back spread over them.
    pub fn misplaced(
        &self,
        conns: &[Conn],
        mut program: impl FnMut(u32) -> Option<PathBuf>,
        respread: &HashSet<String>,
    ) -> Vec<Conn> {
        let Some(flows) = lock_flows(&self.shared, COUNT_WAIT) else { return Vec::new() };
        let mut on = Vec::new();
        for c in conns.iter().filter(|c| c.open && !is_system_pid(c.pid) && !self.bypasses(c.remote.ip())) {
            let Some(here) = self.links.iter().find(|l| l.has_addr(c.local.ip())) else { continue };
            let tuple = FiveTuple { proto: Proto::Tcp, local: c.local, remote: c.remote };
            let moved = match flows.route(&tuple) {
                Some(Route::Redirect { link, .. }) => Some(link.clone()),
                _ => None,
            };
            on.push((*c, moved.is_some(), moved.unwrap_or_else(|| here.id.clone())));
        }
        drop(flows);
        let usable = |id: &LinkId| self.links.iter().any(|l| &l.id == id && l.usable());
        let default = self.links.iter().find(|l| l.is_default).map(|l| l.id.clone());
        let mut out = Vec::new();
        for (c, moved, link) in on {
            let rule = program(c.pid).and_then(|p| self.cfg.rule_for(&p).cloned());
            let spread = rule.as_ref().is_some_and(|r| respread.contains(&r.key()));
            let wanted: Vec<LinkId> = match rule.map(|r| r.target) {
                Some(Target::Link(id)) => vec![id],
                Some(Target::Combined { links, .. }) => links,
                // Back to the default link, if it was redirected. Else it is
                // where Windows or the program put it.
                None if moved => default.iter().cloned().collect(),
                None => continue,
            };
            let usable: Vec<&LinkId> = wanted.iter().filter(|id| usable(id)).collect();
            if !usable.is_empty() && !usable.contains(&&link) || spread && usable.len() > 1 {
                out.push(c);
            }
        }
        out
    }

    /// New link list: retires flows on vanished addresses and links, stores
    /// the list, and returns the UI events (back-notices, then `Links`).
    pub fn on_links(&mut self, links: Vec<Link>) -> Vec<UiEvent> {
        let new_addrs: HashSet<IpAddr> = links.iter().flat_map(Link::addrs).collect();
        // Until the router's filter is updated (`filters_applied`), only
        // addresses it captured before and still captures count.
        let still: HashSet<IpAddr> = divert::outbound_sources(&links).into_iter().collect();
        self.captured.retain(|a, _| still.contains(a));
        let shared = self.shared.clone();
        if let Some(mut flows) = lock_flows(&shared, self.flows_wait) {
            flows.forget_asleep();
            let uprooted = Self::uprooted(&flows, &self.links, &links);
            Self::rescue_udp(&mut self.next_port, &mut flows, &links, Instant::now());
            for old in &self.links {
                for a in old.addrs().filter(|a| !new_addrs.contains(a)) {
                    flows.retire_address(a);
                }
                match links.iter().find(|l| l.id == old.id) {
                    // Became the Windows default: its traffic is no longer
                    // captured either way, so redirects to it are dead.
                    Some(new) if new.usable() && new.is_default && !old.is_default => {
                        flows.retire_link(&old.id);
                        self.picker.forget_link(&old.id);
                    }
                    Some(new) if new.usable() => {
                        if new.v4 != old.v4 || new.v6 != old.v6 {
                            self.picker.forget_link(&old.id);
                        }
                    }
                    _ => {
                        flows.retire_link(&old.id);
                        self.picker.forget_link(&old.id);
                    }
                }
            }
            // The new filter leaves another LAN range alone: redirects into
            // it would go on unrewritten.
            let lan = divert::bypassed_lan(&links);
            if lan.is_some() && lan != divert::bypassed_lan(&self.links) {
                flows.retire_remotes(&|ip| divert::bypasses_router(ip, &links));
            }
            self.replant(&mut flows, uprooted, &links, Instant::now());
            *self.shared.ports.lock().unwrap_or_else(|e| e.into_inner()) =
                divert::Ports { held: flows.held_ports(), left: flows.left_ports() };
            drop(flows);
        } else {
            self.lock_busy("retiring flows of changed links");
        }
        let stored = deadline::write_within(&self.shared.links, self.flows_wait).map(|mut l| *l = links.clone());
        if stored.is_none() {
            self.lock_busy("storing the link list");
        }

        let mut out = Vec::new();
        for w in self.waiting.values_mut() {
            let back: Vec<LinkId> =
                w.links.iter().filter(|id| links.iter().any(|l| &l.id == *id && l.usable())).cloned().collect();
            for id in back {
                w.links.remove(&id);
                out.push(UiEvent::Notice(format!(
                    "{} back, {} using it again",
                    link_name(&links, &id).unwrap_or("Connection"), // it is in `links`
                    w.program
                )));
            }
        }
        self.waiting.retain(|_, w| !w.links.is_empty());
        self.links = links.clone();
        self.note_steam();
        out.push(UiEvent::Links(links));
        out
    }

    pub fn on_throughput(&mut self, tp: HashMap<LinkId, Throughput>) -> UiEvent {
        self.tp = tp.clone();
        UiEvent::Throughput(tp)
    }

    pub fn on_tick(&mut self, now: Instant) {
        let live = lock_flows(&self.shared, self.flows_wait).map(|mut f| {
            f.expire(now);
            f.redirect_v6_addrs()
        });
        match live {
            // Unpins the addresses of flows that ended.
            Some(v6) => *self.pinned_v6.lock().unwrap_or_else(|e| e.into_inner()) = v6,
            None => self.lock_busy("flow expiry"),
        }
    }

    /// Whether a redirected flow is live. If the table stays locked, says
    /// yes (keeps a running router; the fail-open handles a stuck one).
    pub fn has_redirects(&mut self) -> bool {
        let r = lock_flows(&self.shared, self.flows_wait).map(|f| f.has_redirects());
        r.unwrap_or_else(|| {
            self.lock_busy("redirect check");
            true
        })
    }

    /// Whether a rule sends anything over another link than the default one,
    /// so that packets must be looked at. `None` while there is no default.
    pub fn needs_router(&self) -> Option<bool> {
        let mut active = self.cfg.rules.iter().filter(|r| !r.paused).peekable();
        if active.peek().is_none() {
            return Some(false);
        }
        let default = &self.links.iter().find(|l| l.is_default)?.id;
        Some(active.any(|r| match &r.target {
            Target::Link(id) => id != default,
            Target::Combined { links, .. } => links.iter().any(|id| id != default),
        }))
    }

    /// See [`FlowTable::has_udp_redirects`].
    fn has_udp_redirects(&self) -> bool {
        lock_flows(&self.shared, self.flows_wait).is_none_or(|f| f.has_udp_redirects())
    }

    /// See [`FlowTable::take_undecided`].
    fn take_undecided(&self) -> bool {
        lock_flows(&self.shared, self.flows_wait).is_some_and(|mut f| f.take_undecided())
    }

    /// Forgets every flow (used when the router stops) by switching to a
    /// fresh shared table and link list. The old one is never locked again:
    /// a router thread left behind may hold it forever. The next router is
    /// started on the new one.
    pub fn reset_flows(&mut self) {
        self.shared = Arc::new(Shared::new(self.links.clone()));
        self.note_steam();
        // No router, nothing captured; the next start calls `filters_applied`.
        self.captured.clear();
        self.active_lan = None;
        self.replies.clear();
    }
}

/// Spawns the engine thread.
pub struct Engine;

pub struct EngineHandle {
    pub cmd_tx: Sender<Command>,
    pub join: JoinHandle<()>,
}

/// How long the UI waits for the engine on quit before exiting anyway.
pub const QUIT_WAIT: Duration = Duration::from_secs(2);

impl EngineHandle {
    /// Asks the engine to quit and waits for its thread at most `wait`.
    /// False if it is still running then (it is left behind; the caller
    /// should exit the process, which closes any handle it still has).
    pub fn quit_within(self, wait: Duration) -> bool {
        let _ = self.cmd_tx.send(Command::Quit);
        match deadline::join_within(self.join, wait) {
            Some(Ok(())) => true,
            Some(Err(_)) => {
                log_error!("engine thread had panicked");
                true
            }
            None => false,
        }
    }
}

impl Engine {
    pub fn spawn(config: Config, ui_tx: Sender<UiEvent>) -> EngineHandle {
        let (cmd_tx, cmd_rx) = unbounded();
        let join = thread::Builder::new()
            .name("engine".into())
            .spawn(move || run(config, ui_tx, cmd_rx))
            .expect("spawn engine thread");
        EngineHandle { cmd_tx, join }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RouterAction {
    Start,
    Stop,
    Nothing,
}

/// Longest the router keeps capturing after the last rule is gone, waiting
/// for redirected flows to end. Past it the router stops anyway, so deleting
/// every rule gives the default link back within minutes (an idle redirected
/// TCP flow could otherwise hold it for its 2 h idle timeout); the
/// redirected flows still open then break and their programs reconnect.
const DRAIN_MAX: Duration = Duration::from_secs(180);

/// True once a drain that began at `since` has run for [`DRAIN_MAX`].
fn drain_expired(since: Option<Instant>, now: Instant) -> bool {
    since.is_some_and(|t| now.saturating_duration_since(t) >= DRAIN_MAX)
}

/// Router lifecycle. Runs while a rule needs it
/// ([`EngineCore::needs_router`]). When none does any more it
/// keeps running until the last redirected flow has ended or expired
/// (existing flows are left alone) or the drain hit [`DRAIN_MAX`] (the
/// caller then passes `has_redirects = false`), then stops. Rules coming
/// back while it drains just keep it.
fn router_action(running: bool, has_rules: bool, has_redirects: bool) -> RouterAction {
    match (running, has_rules, has_redirects) {
        (false, true, _) => RouterAction::Start,
        (true, false, false) => RouterAction::Stop,
        _ => RouterAction::Nothing,
    }
}

/// A router that ran this long before failing open was healthy for a while:
/// its failure does not count toward [`MAX_QUICK_TRIPS`].
const HEALTHY_FOR: Duration = Duration::from_secs(60);
/// After this many quick fail-opens in a row, routing is not restarted
/// automatically any more.
const MAX_QUICK_TRIPS: u32 = 3;

const TRIPPED_TOO_OFTEN_TEXT: &str = "Routing stopped after repeated internal errors and will not restart on its \
     own. Restart LanControl to try again. Details in lancontrol.log.";

/// Quick trips in a row after a router that ran `ran_for` failed open.
fn count_trip(quick_trips: u32, ran_for: Duration) -> u32 {
    if ran_for >= HEALTHY_FOR { 1 } else { quick_trips.saturating_add(1) }
}

/// The WinDivert side of the engine: listener and router.
struct Routing {
    /// Kept so `sock_rx` never disconnects (a dead listener must not make
    /// `select!` spin).
    sock_tx: Sender<SocketEvent>,
    listener: Option<JoinHandle<()>>,
    router: Option<Router>,
    /// When the running router lost its last rule (draining since).
    draining_since: Option<Instant>,
    /// The last filter update failed; retried every tick until it works.
    filters_failed: bool,
    /// Whether a rule needed the router at the last [`reconcile`](Self::reconcile).
    wanted: bool,
    /// When the running router started.
    started_at: Option<Instant>,
    /// Fail-opens in a row of routers that had not run [`HEALTHY_FOR`].
    quick_trips: u32,
    /// The state the UI was last told.
    reported: Option<RoutingState>,
}

impl Routing {
    fn new(sock_tx: Sender<SocketEvent>) -> Routing {
        Routing {
            sock_tx,
            listener: None,
            router: None,
            draining_since: None,
            wanted: false,
            filters_failed: false,
            started_at: None,
            quick_trips: 0,
            reported: None,
        }
    }

    /// Tells the UI the routing state if it changed. Reads only the engine
    /// thread's own fields: no lock, no router call.
    fn report_state(&mut self, core: &EngineCore, mode: &Mode, send: &dyn Fn(UiEvent)) {
        let state = if !mode.anticheat {
            let has_rules = core.config().rules.iter().any(|r| !r.paused);
            routing_state(self.router.is_some(), has_rules, self.needed(core))
        } else if mode.failed {
            RoutingState::Stopped
        } else {
            RoutingState::WithoutDriver { restart: direct::driver_loaded() }
        };
        if self.reported != Some(state) {
            self.reported = Some(state);
            send(UiEvent::Routing(state));
        }
    }

    /// Stops the router at once, for Anti-cheat mode. Redirected connections
    /// still open break.
    fn stand_down(&mut self, core: &mut EngineCore) {
        self.draining_since = None;
        self.filters_failed = false;
        self.started_at = None;
        if let Some(r) = self.router.take() {
            log_info!("Anti-cheat mode: stopping router");
            r.log_stats();
            r.stop();
            core.reset_flows();
        }
    }

    /// Without a default link, which can be back in a moment, as before.
    fn needed(&self, core: &EngineCore) -> bool {
        core.needs_router().unwrap_or(self.wanted)
    }

    /// Starts or stops the router to match the config and links. Returns an error text
    /// for the UI if routing is wanted but could not start.
    fn reconcile(&mut self, core: &mut EngineCore) -> Option<String> {
        let now = Instant::now();
        let needed = self.needed(core);
        self.wanted = needed;
        if needed || self.router.is_none() {
            self.draining_since = None;
        } else if self.draining_since.is_none() {
            log_info!("reconcile: no rule needs the router; draining redirected flows for at most {} s", DRAIN_MAX.as_secs());
            self.draining_since = Some(now);
        }
        let expired = drain_expired(self.draining_since, now);
        // A match goes on for as long as it takes; UDP flows end when silent.
        let expired = expired && !core.has_udp_redirects();
        let action = router_action(self.router.is_some(), needed, !expired && core.has_redirects());
        match action {
            RouterAction::Nothing => None,
            RouterAction::Stop => {
                if expired {
                    log_warn!(
                        "reconcile: not needed for {} s: stopping router; redirected flows still open will break",
                        DRAIN_MAX.as_secs()
                    );
                } else {
                    log_info!("reconcile: not needed and no redirected flows left: stopping router");
                }
                self.draining_since = None;
                self.filters_failed = false;
                self.started_at = None;
                if let Some(r) = self.router.take() {
                    r.log_stats();
                    r.stop();
                }
                core.reset_flows();
                None
            }
            RouterAction::Start if self.quick_trips >= MAX_QUICK_TRIPS => {
                log_error!("reconcile: router failed open {} times in a row; not restarting it", self.quick_trips);
                Some(TRIPPED_TOO_OFTEN_TEXT.to_string())
            }
            RouterAction::Start => {
                log_info!("reconcile: {} rule(s): starting router", core.config().rules.len());
                self.start(core)
            }
        }
    }

    /// If the router failed open: tells the UI first, then drops the router
    /// (its handles are already shut down; the drop does not wait for its
    /// threads) and abandons its flow table for a fresh one, without
    /// locking it. Touches no lock a stuck router thread could hold.
    /// Routing restarts only on the next config change. Returns whether it
    /// tripped.
    fn check_health(&mut self, core: &mut EngineCore, send: &dyn Fn(UiEvent)) -> bool {
        let Some(why) = self.router.as_ref().and_then(Router::failure) else { return false };
        let ran_for = self.started_at.take().map_or(Duration::ZERO, |t| t.elapsed());
        self.quick_trips = count_trip(self.quick_trips, ran_for);
        log_error!(
            "router failed open after {} s ({why}); dropping it until the next config change ({} quick trip(s) in a row)",
            ran_for.as_secs(),
            self.quick_trips
        );
        send(UiEvent::Error(FAIL_OPEN_TEXT.to_string()));
        if let Some(r) = self.router.take() {
            r.log_stats();
            r.stop();
        }
        core.reset_flows();
        true
    }

    fn start(&mut self, core: &mut EngineCore) -> Option<String> {
        let started = (|| {
            if self.listener.is_none() {
                self.listener = Some(socket::spawn_listener(self.sock_tx.clone())?);
            }
            Router::start(core.shared().clone())
        })();
        match started {
            Ok(r) => {
                log_info!("router running");
                core.filters_applied(Instant::now());
                self.router = Some(r);
                self.started_at = Some(Instant::now());
                None
            }
            Err(e) => {
                log_error!("routing start failed: {e}");
                // The error carries its own hint (admin rights, driver files).
                Some(format!("Couldn't start routing: {}", e.for_user()))
            }
        }
    }

    /// Hands the router the current links. On failure the old filters stay,
    /// which can leave a ruled program unable to connect (its new address
    /// is not captured), so the UI is told once and the update is retried
    /// every tick until it works.
    fn update_filters(&mut self, core: &mut EngineCore, send: &dyn Fn(UiEvent)) {
        let Some(r) = &self.router else {
            self.filters_failed = false;
            return;
        };
        let done = r.update_filters(core.links());
        core.filters_updated(done.outbound, done.inbound, Instant::now());
        match done.error {
            None => {
                if std::mem::take(&mut self.filters_failed) {
                    log_info!("filter update succeeded after earlier failures");
                    send(UiEvent::Notice("Routing updated for the changed connections".into()));
                }
            }
            Some(e) => {
                log_error!("filter update failed: {e}");
                if !std::mem::replace(&mut self.filters_failed, true) {
                    send(UiEvent::Error(format!(
                        "Couldn't update routing for a changed connection: {}. Programs with a rule may fail to \
                         connect until this works; retrying.",
                        e.for_user()
                    )));
                }
            }
        }
    }
}

/// Closes connections that are on the wrong link (see
/// [`EngineCore::misplaced`]), each once.
#[derive(Default)]
struct Mover {
    net: direct::Windows,
    closed: HashSet<Conn>,
    /// What each working rule was for at the last run; `None` before it.
    targets: Option<HashMap<String, Target>>,
}

impl Mover {
    /// Call it when rules or links changed. Only while the router runs: the
    /// new connections must be seen by it. (Anti-cheat mode does this itself.)
    fn run(&mut self, core: &EngineCore, routing: &Routing, exes: &mut ExeCache) {
        // A rule that is new or changed to more than one connection: its
        // program's connections all go, to come back spread. Not at the
        // start, which would cut everything each time LanControl starts.
        let now: HashMap<String, Target> =
            core.cfg.rules.iter().filter(|r| !r.paused).map(|r| (r.key(), r.target.clone())).collect();
        let respread: HashSet<String> = match &self.targets {
            Some(old) => now
                .iter()
                .filter(|(k, t)| matches!(t, Target::Combined { .. }) && old.get(*k) != Some(*t))
                .map(|(k, _)| k.clone())
                .collect(),
            None => HashSet::new(),
        };
        self.targets = Some(now);
        if routing.router.is_none() {
            return;
        }
        let conns: Vec<Conn> = self.net.connections().into_iter().filter(|c| c.remote.is_ipv4()).collect();
        self.closed.retain(|c| conns.contains(c));
        let mut moved = 0;
        for c in core.misplaced(&conns, |pid| exes.get(pid), &respread) {
            if self.closed.insert(c) {
                let done = self.net.close(&c);
                moved += usize::from(done);
                log_info!("moved a connection of process {} to its rule's connection: {done}", c.pid);
            }
        }
        log_info!("rules or connections changed: {} open connection(s) checked, {moved} moved, {} rule(s) spread anew", conns.len(), respread.len());
    }
}

/// How often and how long to [`align_udp`] after a change.
const ALIGN_EVERY: Duration = Duration::from_millis(50);
const ALIGN_FOR: Duration = Duration::from_secs(3);

/// See [`EngineCore::align_udp`].
fn align_udp(core: &mut EngineCore, routing: &mut Routing, exes: &mut ExeCache, send: &dyn Fn(UiEvent)) {
    if routing.router.is_none() {
        return;
    }
    let moved = core.align_udp(&direct::udp_sockets(), |pid| exes.get(pid), Instant::now());
    if !moved.is_empty() {
        log_info!("{} running UDP flow(s) switched to their rule's connection", moved.len());
    }
    if core.note_ports() {
        routing.update_filters(core, send);
    }
}

/// Counts phone data per program while there is a phone.
#[derive(Default)]
struct PhoneMeter {
    meter: Option<Meter>,
    /// It could not start: not tried again until the phone is back.
    failed: bool,
}

impl PhoneMeter {
    fn poll(&mut self, core: &EngineCore, exes: &mut ExeCache, send: &dyn Fn(UiEvent)) {
        if !core.links().iter().any(|l| l.up && is_phone(l)) {
            *self = PhoneMeter::default();
            return;
        }
        if self.meter.is_none() && !self.failed {
            match Meter::start() {
                Ok(meter) => self.meter = Some(meter),
                Err(e) => {
                    log_warn!("phone data per program is not counted: {e}");
                    self.failed = true;
                }
            }
        }
        if let Some(meter) = &self.meter {
            send(UiEvent::PhoneApps(core.phone_apps(meter.take(), |pid| exes.get(pid))));
        }
    }
}

/// How traffic is routed: with the driver, or, in Anti-cheat mode, without.
/// The default connection the user chose is set the same way in both.
struct Mode {
    /// Some in Anti-cheat mode, and while the user chose a default.
    direct: Option<Direct<direct::Windows>>,
    anticheat: bool,
    /// When to [`Direct::poll`]: in Anti-cheat mode.
    poll: Receiver<Instant>,
    /// The main connection could not be set.
    failed: bool,
    /// The chosen main connection cannot be used now.
    main_lost: bool,
}

impl Mode {
    /// Until [`apply`](Self::apply) is called, as without Anti-cheat mode.
    fn new() -> Mode {
        Mode { direct: None, anticheat: false, poll: never(), failed: false, main_lost: false }
    }

    /// Makes everything match `core`'s config and links. Call it whenever the
    /// config changed.
    fn apply(&mut self, core: &mut EngineCore, routing: &mut Routing, send: &dyn Fn(UiEvent)) {
        self.set_main(core, routing, send);
        if !self.anticheat
            && let Some(err) = routing.reconcile(core)
        {
            send(UiEvent::Error(err));
        }
    }

    /// The part of [`apply`](Self::apply) that goes by Windows' routes. Call
    /// it when the links changed, if there is a `direct`.
    fn set_main(&mut self, core: &mut EngineCore, routing: &mut Routing, send: &dyn Fn(UiEvent)) {
        let anticheat = core.config().anticheat_mode;
        if anticheat {
            routing.stand_down(core);
        }
        if anticheat != std::mem::replace(&mut self.anticheat, anticheat) {
            log_info!("Anti-cheat mode {}; driver loaded: {}", if anticheat { "on" } else { "off" }, direct::driver_loaded());
            self.poll = if anticheat { tick(direct::POLL_EVERY) } else { never() };
        }
        if !anticheat && core.config().main_link.is_none() {
            (self.failed, self.main_lost) = (false, false);
            if self.direct.take().is_some() && reread_links(core, send) {
                routing.update_filters(core, send);
            }
            return;
        }
        // The rules are the router's business, except in Anti-cheat mode.
        let config = if anticheat {
            core.config().clone()
        } else {
            Config { main_link: core.config().main_link.clone(), ..Config::default() }
        };
        let direct = self.direct.get_or_insert_with(|| Direct::new(direct::Windows::default(), routes_file()));
        let result = direct.update(&config, core.links(), Instant::now());
        if let Err(e) = &result {
            log_error!("the default connection could not be set: {e}");
            if !self.failed {
                let text = format!("Couldn't change the default connection: {e}. Windows' default is used.");
                send(UiEvent::Error(text));
            }
        }
        self.failed = result.is_err();
        let notice = main_notice(core.config(), core.links(), &mut self.main_lost);
        if let Some(text) = notice.filter(|_| !self.failed) {
            send(UiEvent::Notice(text));
        }
        // Another connection can be the default now, which rules go by if
        // none is chosen. An error is the same one again.
        if reread_links(core, send) {
            let _ = direct.update(&config, core.links(), Instant::now());
            routing.update_filters(core, send);
        }
    }
}

/// What to tell the user when the chosen main connection went or came back.
fn main_notice(config: &Config, links: &[Link], lost: &mut bool) -> Option<String> {
    let link = config.main_link.as_ref().map(|id| links.iter().find(|l| l.id == *id));
    let now = link.is_some_and(|l| !l.is_some_and(Link::usable));
    if now == std::mem::replace(lost, now) {
        return None;
    }
    let name = link.flatten().map_or("Your default connection", |l| l.name.as_str());
    Some(if now {
        format!("{name} unavailable, using Windows' default connection")
    } else {
        format!("{name} is the default connection again")
    })
}

fn routes_file() -> PathBuf {
    config::app_dir().join("routes.txt")
}

/// For a change that the link monitor is not told of: that of the routes.
/// Returns whether the links differ.
fn reread_links(core: &mut EngineCore, send: &dyn Fn(UiEvent)) -> bool {
    let pinned = core.pinned_v6().lock().unwrap_or_else(|e| e.into_inner()).clone();
    match links::enumerate(&pinned) {
        Ok(list) if list != core.links() => {
            log_links("links after a change of the routes", &list);
            core.on_links(list).into_iter().for_each(send);
            return true;
        }
        Ok(_) => {}
        Err(e) => log_warn!("links could not be read again: {e}"),
    }
    false
}

fn seed() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

fn run(config: Config, ui_tx: Sender<UiEvent>, cmd_rx: Receiver<Command>) {
    // UI send errors are ignored: a closed UI is followed by Quit or by
    // `cmd_tx` being dropped, which ends this loop.
    let send = |e: UiEvent| {
        let _ = ui_tx.send(e);
    };
    let send: &dyn Fn(UiEvent) = &send;
    log_info!("engine start: {} rule(s), Anti-cheat mode: {}", config.rules.len(), config.anticheat_mode);
    // Before the links are read: these routes decide which one is the default.
    direct::remove_leftovers(&mut direct::Windows::default(), &routes_file());
    let initial = links::enumerate(&HashSet::new()).unwrap_or_else(|e| {
        log_error!("initial link enumeration failed: {e}");
        Vec::new()
    });
    log_links("initial links", &initial);
    let mut core = EngineCore::new(config, initial, seed());
    let mut exes = ExeCache::new();

    let (link_tx, link_rx) = unbounded();
    let monitor = links::spawn_monitor(link_tx, core.pinned_v6());
    let mut link_rx: Receiver<LinkEvent> = link_rx;

    let (sock_tx, sock_rx) = unbounded();
    let mut routing = Routing::new(sock_tx);
    let mut mode = Mode::new();
    mode.apply(&mut core, &mut routing, send);
    let mut phone_meter = PhoneMeter::default();
    let mut mover = Mover::default();
    mover.run(&core, &routing, &mut exes);
    // Running UDP flows are aligned at once, and again and again for a while:
    // a router that has only just started, or whose filter just changed, learns
    // of them from their next packets.
    align_udp(&mut core, &mut routing, &mut exes, send);
    let mut aligning = tick(ALIGN_EVERY);
    let mut align_until = Instant::now() + ALIGN_FOR;
    let ticker = tick(TICK);
    let mut next_stats = Instant::now() + STATS_EVERY;
    let mut last_counters = Counters::default();
    let mut socket_events = 0u64;

    loop {
        // Here it covers the start and whatever the last event changed.
        routing.report_state(&core, &mode, send);
        select! {
            recv(cmd_rx) -> cmd => match cmd {
                Ok(Command::SetConfig(cfg)) => {
                    log_info!("config changed: {} rule(s), Anti-cheat mode: {}", cfg.rules.len(), cfg.anticheat_mode);
                    routing.check_health(&mut core, send);
                    core.set_config(cfg);
                    mode.apply(&mut core, &mut routing, send);
                    mover.run(&core, &routing, &mut exes);
                    align_udp(&mut core, &mut routing, &mut exes, send);
                    (aligning, align_until) = (tick(ALIGN_EVERY), Instant::now() + ALIGN_FOR);
                }
                Ok(Command::Quit) => {
                    log_info!("engine: quit requested");
                    break;
                }
                Err(_) => {
                    log_warn!("engine: UI command channel closed");
                    break;
                }
            },
            recv(link_rx) -> ev => match ev {
                Ok(LinkEvent::Changed(list)) => {
                    log_links("links changed", &list);
                    routing.check_health(&mut core, send);
                    let events = core.on_links(list);
                    routing.update_filters(&mut core, send);
                    events.into_iter().for_each(send);
                    if mode.direct.is_some() {
                        mode.set_main(&mut core, &mut routing, send);
                    }
                    if !mode.anticheat
                        && routing.needed(&core) != routing.wanted
                        && let Some(err) = routing.reconcile(&mut core)
                    {
                        send(UiEvent::Error(err));
                    }
                    mover.run(&core, &routing, &mut exes);
                    align_udp(&mut core, &mut routing, &mut exes, send);
                    (aligning, align_until) = (tick(ALIGN_EVERY), Instant::now() + ALIGN_FOR);
                }
                Ok(LinkEvent::Throughput(tp)) => send(core.on_throughput(tp)),
                Err(_) => {
                    log_error!("engine: link monitor stopped");
                    link_rx = never();
                }
            },
            recv(sock_rx) -> ev => {
                // The sender is held by `routing`, so this never disconnects.
                let Ok(ev) = ev else { continue };
                socket_events += 1;
                if routing.router.is_none() || is_system_pid(ev.pid) {
                    continue;
                }
                if routing.check_health(&mut core, send) {
                    continue;
                }
                // An accepted flow is Default whatever its program.
                let exe = if ev.accepted { None } else { exes.get(ev.pid) };
                if let Some(e) = core.on_socket_event(ev, exe, Instant::now()) {
                    send(e);
                }
            },
            recv(aligning) -> _ => {
                align_udp(&mut core, &mut routing, &mut exes, send);
                core.undo_failed_switches(Instant::now()).into_iter().for_each(send);
                if Instant::now() >= align_until {
                    aligning = never();
                }
            },
            recv(mode.poll) -> _ => {
                if let Some(direct) = &mut mode.direct {
                    direct.poll(Instant::now());
                }
            },
            recv(ticker) -> _ => {
                routing.check_health(&mut core, send);
                let now = Instant::now();
                if now >= next_stats {
                    next_stats = now + STATS_EVERY;
                    if let Some(r) = &routing.router {
                        r.log_stats();
                    }
                    let c = core.counters();
                    if c != last_counters || socket_events > 0 {
                        log_info!("socket events: {socket_events} received; totals {c:?}");
                        last_counters = c;
                        socket_events = 0;
                    }
                }
                core.on_tick(Instant::now());
                core.undo_failed_switches(Instant::now()).into_iter().for_each(send);
                if routing.router.is_some() && core.note_ports() {
                    routing.update_filters(&mut core, send);
                }
                // Such as one that the program had before the router started
                // and was silent on: Windows tells of new ones only.
                if core.take_undecided() {
                    align_udp(&mut core, &mut routing, &mut exes, send);
                }
                phone_meter.poll(&core, &mut exes, send);
                if routing.filters_failed {
                    routing.update_filters(&mut core, send);
                }
                // Stops a draining router once its redirected flows are gone.
                // A start can only be due if it failed before; that is retried
                // on the next SetConfig, not every second.
                if routing.router.is_some()
                    && let Some(err) = routing.reconcile(&mut core)
                {
                    send(UiEvent::Error(err));
                }
            },
        }
    }

    // Gives Windows its own routes back.
    drop(mode);
    drop(phone_meter);
    if let Some(r) = routing.router.take() {
        r.log_stats();
        r.stop();
    }
    log_info!("engine: router stopped, joining link monitor");
    // The monitor exits at its next send (within its 1 s throughput period).
    drop(link_rx);
    if deadline::join_within(monitor, MONITOR_JOIN).is_none() {
        log_warn!("engine: link monitor did not end within {} s; left running", MONITOR_JOIN.as_secs());
    }
    // The socket listener blocks in a receive until the next connect event;
    // dropping `sock_rx` makes it exit then. Not joined (see module docs).
    drop(sock_rx);
    drop(routing.listener.take());
    log_info!("engine: stopped");
}

fn log_links(what: &str, links: &[Link]) {
    let text: Vec<String> = links
        .iter()
        .map(|l| {
            format!(
                "{} if={} v4={:?} v6={:?} v6_other={:?} up={} gw={} default={}",
                l.name, l.if_index, l.v4, l.v6, l.v6_other, l.up, l.has_gateway, l.is_default
            )
        })
        .collect();
    log_info!("{what}: [{}]", text.join("; "));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::LinkKind;
    use crate::net::FiveTuple;
    use std::net::Ipv4Addr;

    const GAME: &str = r"C:\Games\game.exe";

    fn id(s: &str) -> LinkId {
        LinkId(s.into())
    }

    fn wifi() -> Link {
        Link {
            id: id("{WIFI}"),
            name: "Wi-Fi".into(),
            kind: LinkKind::WiFi,
            if_index: 5,
            v4: Some(Ipv4Addr::new(192, 168, 1, 20)),
            v4_prefix: 0,
            v6: None,
            v6_other: Vec::new(),
            has_gateway: true,
            up: true,
            is_default: true,
        }
    }

    fn tether(up: bool) -> Link {
        Link {
            id: id("{TETHER}"),
            name: "iPhone USB".into(),
            kind: LinkKind::Tether,
            if_index: 16,
            v4: Some(Ipv4Addr::new(172, 20, 10, 2)),
            v4_prefix: 0,
            v6: None,
            v6_other: Vec::new(),
            has_gateway: true,
            up,
            is_default: false,
        }
    }

    fn cfg_game_to_tether() -> Config {
        Config {
            rules: vec![Rule::new(GAME, Target::Link(id("{TETHER}")))],
            ..Default::default()
        }
    }

    /// A connect that happened just now.
    fn ev(pid: u32, proto: Proto, local: &str, remote: &str) -> SocketEvent {
        let tuple = FiveTuple { proto, local: local.parse().unwrap(), remote: remote.parse().unwrap() };
        SocketEvent { pid, tuple, at: Instant::now(), accepted: false }
    }

    /// `e`, connected at `at`.
    fn at(e: SocketEvent, at: Instant) -> SocketEvent {
        SocketEvent { at, ..e }
    }

    fn tcp(local: &str) -> SocketEvent {
        ev(1234, Proto::Tcp, local, "1.1.1.1:443")
    }

    fn decide_with(cfg: &Config, links: &[Link], exe: Option<&Path>) -> (Route, Option<String>) {
        let mut picker = Picker::new(1);
        let table = FlowTable::new();
        decide(&tcp("192.168.1.20:50000"), exe, cfg, &mut picker, links, &HashMap::new(), &table)
    }

    // ---- decide (brief, Step 1) ----

    #[test]
    fn decide_no_rule_is_default_without_notice() {
        let links = [wifi(), tether(true)];
        let (route, notice) = decide_with(&Config::default(), &links, Some(Path::new(GAME)));
        assert_eq!(route, Route::Default);
        assert_eq!(notice, None);
    }

    #[test]
    fn the_main_connection_is_missed_once_and_greeted_once() {
        let config = |id: Option<&str>| Config { main_link: id.map(|s| LinkId(s.into())), ..Default::default() };
        let phone = config(Some("{TETHER}"));
        let mut lost = false;
        assert_eq!(main_notice(&phone, &[wifi(), tether(true)], &mut lost), None);
        let text = main_notice(&phone, &[wifi(), tether(false)], &mut lost).unwrap();
        assert_eq!(text, "iPhone USB unavailable, using Windows' default connection");
        assert_eq!(main_notice(&phone, &[wifi()], &mut lost), None);
        assert_eq!(main_notice(&phone, &[wifi(), tether(true)], &mut lost).unwrap(), "iPhone USB is the default connection again");
        assert!(main_notice(&phone, &[wifi()], &mut lost).unwrap().starts_with("Your default connection"));
        lost = false;
        assert_eq!(main_notice(&config(None), &[wifi()], &mut lost), None);
    }

    #[test]
    fn decide_follows_a_folder_rule_and_names_the_game() {
        let game = Path::new(GAME);
        let file = Rule::new("C:\\other.exe", Target::Link(id("{TETHER}")));
        let rule = Rule { name: Some("My Game".into()), folder: game.parent().map(Into::into), ..file };
        let mut cfg = Config { rules: vec![rule], ..Default::default() };
        let (route, _) = decide_with(&cfg, &[wifi(), tether(true)], Some(game));
        assert!(matches!(route, Route::Redirect { link, .. } if link == id("{TETHER}")));
        let (_, notice) = decide_with(&cfg, &[wifi(), tether(false)], Some(game));
        assert_eq!(notice.unwrap(), "My Game: iPhone USB unavailable, using default connection");
        cfg.rules[0].paused = true;
        for up in [true, false] {
            assert_eq!(decide_with(&cfg, &[wifi(), tether(up)], Some(game)), (Route::Default, None), "paused");
        }
    }

    #[test]
    fn decide_rule_to_up_tether_redirects() {
        let links = [wifi(), tether(true)];
        let (route, notice) = decide_with(&cfg_game_to_tether(), &links, Some(Path::new(GAME)));
        assert_eq!(
            route,
            Route::Redirect { link: id("{TETHER}"), rewritten_local: "172.20.10.2".parse().unwrap() }
        );
        assert_eq!(notice, None);
    }

    #[test]
    fn decide_rule_to_down_tether_is_default_with_notice() {
        let links = [wifi(), tether(false)];
        let (route, notice) = decide_with(&cfg_game_to_tether(), &links, Some(Path::new(GAME)));
        assert_eq!(route, Route::Default);
        let n = notice.expect("notice");
        assert!(n.contains("game.exe"), "{n}");
        assert!(n.contains("iPhone USB"), "{n}");
        assert_eq!(n, "game.exe: iPhone USB unavailable, using default connection");
    }

    #[test]
    fn decide_unknown_exe_is_default() {
        let links = [wifi(), tether(true)];
        let (route, notice) = decide_with(&cfg_game_to_tether(), &links, None);
        assert_eq!(route, Route::Default);
        assert_eq!(notice, None);
    }

    #[test]
    fn the_unavailable_notice_names_links_and_never_an_id() {
        let mut other = tether(false);
        (other.id, other.name) = (id("{OTHER}"), "Phone 2".into());
        let links = [wifi(), tether(false), other];
        for (wanted, want) in [
            (&["{TETHER}"][..], "iPhone USB unavailable"),
            (&["{TETHER}", "{OTHER}"], "iPhone USB + Phone 2 unavailable"),
            (&["{GONE}"], "its connection is missing"),
            (&["{GONE}", "{GONE2}"], "its connections are missing"),
            (&["{GONE}", "{TETHER}"], "iPhone USB unavailable and another connection missing"),
            (&["{TETHER}", "{GONE}", "{OTHER}", "{GONE2}"], "iPhone USB + Phone 2 unavailable and 2 connections missing"),
        ] {
            let wanted: Vec<LinkId> = wanted.iter().map(|w| id(w)).collect();
            let text = unavailable_text(&Rule::new(GAME, Target::Link(id("{X}"))), &wanted, &links);
            assert_eq!(text, format!("game.exe: {want}, using default connection"));
        }
    }

    #[test]
    fn decide_names_the_links_of_a_combined_rule() {
        let cfg = Config {
            rules: vec![Rule::new(
                GAME,
                Target::Combined { links: vec![id("{TETHER}"), id("{GONE}")], sticky_by_destination: false },
            )],
            ..Default::default()
        };
        let links = [wifi(), tether(false)];
        let (_, notice) = decide_with(&cfg, &links, Some(Path::new(GAME)));
        assert_eq!(notice.unwrap(), "game.exe: iPhone USB unavailable and another connection missing, using default connection");
    }

    // ---- EngineCore ----

    /// A core whose router runs: its filter captures the default link's
    /// addresses from now on.
    fn core(cfg: Config, links: Vec<Link>) -> EngineCore {
        let mut c = EngineCore::new(cfg, links, 1);
        c.filters_applied(Instant::now());
        c
    }

    fn route_of(c: &EngineCore, t: &FiveTuple) -> Option<Route> {
        c.shared().flows.lock().unwrap().lookup_outbound(t, Instant::now()).cloned()
    }

    fn game() -> Option<PathBuf> {
        Some(PathBuf::from(GAME))
    }

    fn target(id: &str) -> Config {
        Config { rules: vec![Rule::new(GAME, Target::Link(LinkId(id.into())))], ..Default::default() }
    }

    /// The router's address for a flow, `None` for the default link's own.
    fn sent_from(c: &EngineCore, t: &FiveTuple) -> Option<IpAddr> {
        match route_of(c, t).unwrap() {
            Route::Redirect { rewritten_local, .. } => Some(rewritten_local),
            Route::Default => None,
        }
    }

    const MATCH: &str = "192.168.1.20:27015";

    fn a_match() -> SocketEvent {
        ev(1234, Proto::Udp, MATCH, "155.133.1.1:27020")
    }

    #[test]
    fn a_running_match_goes_where_the_changed_rule_says_and_back() {
        let wifi_id = wifi().id.0;
        for bound in [MATCH, "0.0.0.0:27015", "[::]:27015"] {
            let sockets = [(bound.parse().unwrap(), 1234)];
            let mut c = core(target(&wifi_id), vec![wifi(), tether(true)]);
            let m = a_match();
            c.on_socket_event(m, game(), Instant::now());
            assert_eq!(sent_from(&c, &m.tuple), None);
            let phone = Some("172.20.10.2".parse().unwrap());
            let home = Some("192.168.1.20".parse().unwrap());
            // Each switch is to a port not used before.
            let mut used = HashSet::from([m.tuple.local.port()]);
            let steps = [
                ("{TETHER}", phone, 1, true),
                ("{TETHER}", phone, 0, false),
                (wifi_id.as_str(), home, 1, true),
                ("{TETHER}", phone, 1, true),
                (wifi_id.as_str(), home, 1, true),
            ];
            for (to, from, moved, fresh) in steps {
                c.set_config(target(to));
                let got = c.align_udp(&sockets, |_| game(), Instant::now());
                assert_eq!((got.len(), sent_from(&c, &m.tuple)), (moved, from), "{bound} to {to}");
                let port = c.shared().flows.lock().unwrap().port(&m.tuple);
                assert_eq!(port.is_some_and(|p| divert::FRESH_PORTS.contains(&p) && used.insert(p)), fresh, "{port:?}");
                assert_eq!(c.align_udp(&sockets, |_| game(), Instant::now()).len(), 0, "once");
            }
            // Its rule paused: back to the default link.
            c.set_config(target("{TETHER}"));
            c.align_udp(&sockets, |_| game(), Instant::now());
            let mut paused = c.config().clone();
            paused.rules[0].paused = true;
            c.set_config(paused);
            assert_eq!(c.align_udp(&sockets, |_| game(), Instant::now()).len(), 1);
            assert_eq!(sent_from(&c, &m.tuple), home);
            assert!(c.has_udp_redirects(), "the router must stay for it");
        }
    }

    /// Its peers must go on seeing one port, and no port of another program.
    #[test]
    fn the_flows_of_a_socket_that_comes_back_share_a_port() {
        let wifi_id = wifi().id.0;
        let mut c = core(target(&wifi_id), vec![wifi(), tether(true)]);
        let flows = ["155.133.1.1:27020", "155.133.1.2:27020"].map(|to| ev(1234, Proto::Udp, MATCH, to));
        for e in flows {
            c.on_socket_event(e, game(), Instant::now());
        }
        // Every port but one is taken by other sockets.
        let mut sockets: Vec<(SocketAddr, u32)> =
            divert::FRESH_PORTS.filter(|p| *p != 48000).map(|p| (SocketAddr::new([0, 0, 0, 0].into(), p), 99)).collect();
        sockets.push((MATCH.parse().unwrap(), 1234));
        for to in ["{TETHER}", &wifi_id] {
            c.set_config(target(to));
            assert_eq!(c.align_udp(&sockets, |_| game(), Instant::now()).len(), 2);
        }
        let ports = flows.map(|e| c.shared().flows.lock().unwrap().port(&e.tuple));
        assert_eq!(ports, [Some(48000); 2]);
    }

    /// A game server, as seen in a real match: it goes on with a client that
    /// comes from an address it does not know, ignores one that comes back to
    /// an address it left, and answers the last one it took.
    struct Server {
        client: Option<SocketAddr>,
        known: HashSet<SocketAddr>,
        follows: Follows,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Follows {
        /// Goes on with a new address at once.
        AtOnce,
        /// Only when the game, which hears nothing any more, asks for it.
        WhenAsked,
        Never,
    }

    /// A match over the simulated connections: every packet goes through the
    /// real filters, flow table and rewriting, once every 20 ms each way.
    struct Match {
        core: EngineCore,
        /// The connections there really are: `core` hears of them later.
        real: Vec<Link>,
        server: Server,
        now: Instant,
        sockets: Vec<(SocketAddr, u32)>,
        notices: Vec<String>,
        /// Since the last time the server heard the game, and the reverse.
        unheard: Duration,
        deaf: Duration,
        /// The longest of these there were, for [`Match::play`] to return.
        worst: Duration,
    }

    const STEP: Duration = Duration::from_millis(20);
    const SERVER: &str = "155.133.1.1:27020";

    impl Match {
        fn new(to: &str, links: Vec<Link>, follows: Follows) -> Match {
            let mut core = core(target(to), links.clone());
            let now = Instant::now();
            // Without a router nobody hears of the socket.
            if core.links().iter().any(|l| l.is_default && l.has_addr(a_match().tuple.local.ip())) {
                core.on_socket_event(a_match(), game(), now);
            }
            let server = Server { client: None, known: HashSet::new(), follows };
            let sockets = vec![("0.0.0.0:27015".parse().unwrap(), 1234)];
            let (unheard, deaf, worst) = Default::default();
            Match { core, real: links, server, now, sockets, notices: Vec::new(), unheard, deaf, worst }
        }

        fn rule(&mut self, to: &str) {
            self.core.set_config(target(to));
        }

        fn links(&mut self, links: Vec<Link>) {
            self.links_late(links, Duration::ZERO);
        }

        /// The connections change, and the app notices `late`.
        fn links_late(&mut self, links: Vec<Link>, late: Duration) {
            self.real = links.clone();
            self.play(late);
            self.core.on_links(links);
            self.core.filters_applied(self.now);
        }

        fn carries(&self, ip: IpAddr) -> bool {
            self.real.iter().any(|l| l.usable() && l.has_addr(ip))
        }

        /// Plays on. Returns the longest time either side heard nothing.
        fn play(&mut self, time: Duration) -> Duration {
            use crate::divert::logic::{Action, on_inbound, on_outbound};
            use crate::packet::{checksums_valid, inbound_tuple, outbound_tuple};
            use crate::testutil::build_v4_udp;
            self.worst = Duration::ZERO;
            let end = self.now + time;
            while self.now < end {
                self.now += STEP;
                let now = self.now;
                self.core.align_udp(&self.sockets, |_| game(), now);
                self.core.note_ports();
                for e in self.core.undo_failed_switches(now) {
                    let UiEvent::Notice(text) = e else { panic!("{e:?}") };
                    self.notices.push(text);
                }
                let links = self.core.links().to_vec();
                let shared = self.core.shared().clone();
                let held = shared.ports.lock().unwrap().clone();
                let mut table = shared.flows.lock().unwrap();
                (self.unheard, self.deaf) = (self.unheard + STEP, self.deaf + STEP);

                // Windows sends it from the address of the default connection.
                let home = self.real.iter().find(|l| l.is_default).and_then(|l| l.v4).unwrap().to_string();
                let mut p = build_v4_udp(&home, "155.133.1.1", 27015, 27020, b"move");
                if divert::outbound_filter_matches(&links, &held, &p) {
                    let t = outbound_tuple(&p).unwrap();
                    if on_outbound(&mut table, &mut p.clone(), now, &|_| None) == Action::Pass && table.route(&t).is_none() {
                        table.insert_undecided(t, now);
                    }
                    let a = on_outbound(&mut table, &mut p, now, &|id| links.iter().find(|l| l.id == *id).map(|l| l.if_index));
                    let t = outbound_tuple(&p).unwrap();
                    // Out the connection its address is on.
                    if let Action::Send { if_index } = a {
                        assert_eq!(if_index, links.iter().find(|l| l.has_addr(t.local.ip())).map(|l| l.if_index));
                    }
                    assert!(a != Action::Drop && checksums_valid(&p));
                }
                let from = outbound_tuple(&p).unwrap().local;
                if self.carries(from.ip()) {
                    let s = &mut self.server;
                    let follows = match s.follows {
                        Follows::AtOnce => !s.known.contains(&from),
                        Follows::WhenAsked => self.deaf >= SECOND,
                        Follows::Never => false,
                    };
                    if s.client.is_none() || follows {
                        s.client = Some(from);
                    }
                    s.known.insert(from);
                    if s.client == Some(from) {
                        self.unheard = Duration::ZERO;
                    }
                }

                let Some(client) = self.server.client.filter(|c| self.carries(c.ip())) else {
                    self.worst = self.worst.max(self.unheard).max(self.deaf);
                    continue;
                };
                let mut p = build_v4_udp("155.133.1.1", &client.ip().to_string(), 27020, client.port(), b"state");
                if divert::inbound_filter_matches(&links, &held, &p) {
                    let a = on_inbound(&mut table, &mut p, now);
                    assert_ne!(a, Action::Drop);
                    if a == Action::Cut {
                        self.worst = self.worst.max(self.unheard).max(self.deaf);
                        continue;
                    }
                    assert!(checksums_valid(&p));
                }
                drop(table);
                let got = inbound_tuple(&p).unwrap();
                if got.local.port() == 27015 && self.carries(got.local.ip()) {
                    assert_eq!(got.remote, SERVER.parse().unwrap());
                    self.deaf = Duration::ZERO;
                }
                self.worst = self.worst.max(self.unheard).max(self.deaf);
            }
            self.worst
        }

        fn client_ip(&self) -> String {
            self.server.client.unwrap().ip().to_string()
        }
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_match_goes_on_without_a_gap_however_often_it_is_switched() {
        let wifi_id = wifi().id.0;
        for first in ["{TETHER}", wifi_id.as_str()] {
            let mut m = Match::new(first, vec![wifi(), tether(true)], Follows::AtOnce);
            assert!(m.play(20 * SECOND) <= STEP);
            for n in 0..20 {
                let to_phone = (n % 2 == 0) == (first == wifi_id);
                m.rule(if to_phone { "{TETHER}" } else { &wifi_id });
                // Also when changed again at once, and after a long time.
                let time = [20 * SECOND, STEP, 90 * SECOND, SECOND][n % 4];
                assert!(m.play(time) <= STEP, "from {first}, switch {n}");
                assert_eq!(m.client_ip() == "172.20.10.2", to_phone);
            }
            assert_eq!(m.notices, [""; 0]);
        }
    }

    #[test]
    fn a_match_outlives_the_phone() {
        let wifi_id = wifi().id.0;
        // On the phone when it goes, and already back at home.
        for back_first in [false, true] {
            for down in [vec![wifi()], vec![wifi(), tether(false)]] {
                let mut m = Match::new(&wifi_id, vec![wifi(), tether(true)], Follows::AtOnce);
                m.play(5 * SECOND);
                m.rule("{TETHER}");
                assert!(m.play(5 * SECOND) <= STEP);
                if back_first {
                    m.rule(&wifi_id);
                    assert!(m.play(20 * SECOND) <= STEP);
                }
                for _ in 0..3 {
                    m.links(down.clone());
                    assert!(m.play(90 * SECOND) <= STEP, "without the phone, {back_first}");
                    assert_eq!(m.client_ip(), "192.168.1.20");
                    m.links(vec![wifi(), tether(true)]);
                    assert!(m.play(20 * SECOND) <= STEP, "the phone is back, {back_first}");
                    assert_eq!(m.client_ip() == "172.20.10.2", !back_first);
                }
            }
        }
    }

    /// The phone when it is the only connection, or was chosen as the default.
    fn main_phone() -> Link {
        Link { is_default: true, ..tether(true) }
    }

    /// What Windows does by itself when the default connection changes counts
    /// too: a server ignores a game that comes back to an address it left.
    #[test]
    fn a_match_outlives_a_cable_that_is_plugged_in_or_pulled() {
        let wifi_id = wifi().id.0;
        let other = Link { is_default: false, ..wifi() };
        for alone in [vec![main_phone()], vec![other, main_phone()]] {
            for late in [Duration::ZERO, STEP, SECOND / 5] {
                for starts_alone in [true, false] {
                    let both = vec![wifi(), tether(true)];
                    let what = format!("{} connection(s), {late:?} late, {starts_alone}", alone.len());
                    let mut m = Match::new("{TETHER}", if starts_alone { alone.clone() } else { both.clone() }, Follows::AtOnce);
                    assert!(m.play(20 * SECOND) <= 2 * STEP, "{what}");
                    for n in 0..4 {
                        let now_alone = (n % 2 == 0) != starts_alone;
                        m.links_late(if now_alone { alone.clone() } else { both.clone() }, late);
                        let gap = m.play([5 * SECOND, 70 * SECOND, SECOND][n % 3]);
                        assert!(gap <= late + 3 * STEP, "{what}, change {n}: {gap:?}");
                        // Switched by hand meanwhile, there and back.
                        for to in [&wifi_id, "{TETHER}"] {
                            m.rule(to);
                            assert!(m.play(5 * SECOND) <= 3 * STEP, "{what}, after change {n}, to {to}");
                        }
                    }
                    assert_eq!(m.notices, [""; 0], "{what}");
                }
            }
        }
    }

    /// The same after the game was switched back to the cable.
    #[test]
    fn a_match_that_was_switched_back_outlives_the_cable() {
        let wifi_id = wifi().id.0;
        for late in [Duration::ZERO, STEP, SECOND / 5] {
            let both = vec![wifi(), tether(true)];
            let mut m = Match::new("{TETHER}", both.clone(), Follows::AtOnce);
            m.play(5 * SECOND);
            for n in 0..4 {
                m.rule(&wifi_id);
                assert!(m.play(20 * SECOND) <= STEP);
                assert_eq!(m.client_ip(), "192.168.1.20");
                m.links_late(vec![main_phone()], late);
                let gap = m.play(90 * SECOND);
                assert!(gap <= late + 3 * STEP, "{late:?} late, pulled {n}: {gap:?}");
                assert_eq!(m.client_ip(), "172.20.10.2");
                m.links_late(both.clone(), late);
                let gap = m.play(20 * SECOND);
                assert!(gap <= late + 3 * STEP, "{late:?} late, back {n}: {gap:?}");
                m.rule("{TETHER}");
                assert!(m.play(5 * SECOND) <= STEP);
            }
            assert_eq!(m.notices, [""; 0]);
        }
    }

    /// LanControl was restarted, so it does not know where the game was.
    #[test]
    fn a_first_switch_is_from_a_port_the_server_does_not_know() {
        let mut m = Match::new(&wifi().id.0, vec![wifi(), tether(true)], Follows::AtOnce);
        m.server.known.insert("172.20.10.2:27015".parse().unwrap());
        m.play(5 * SECOND);
        m.rule("{TETHER}");
        assert!(m.play(20 * SECOND) <= STEP);
        assert_eq!(m.client_ip(), "172.20.10.2");
    }

    /// Its match is not lost, and the user hears why nothing changed.
    #[test]
    fn a_server_that_does_not_follow_keeps_its_client() {
        let wifi_id = wifi().id.0;
        for (from, to) in [("{TETHER}", wifi_id.as_str()), (&wifi_id, "{TETHER}")] {
        let mut m = Match::new(from, vec![wifi(), tether(true)], Follows::Never);
        m.play(5 * SECOND);
        m.rule(to);
        let gap = m.play(8 * SECOND);
        assert!(gap > 3 * SECOND && gap < 5 * SECOND, "{gap:?}");
        assert_eq!(m.notices.len(), 1, "{:?}", m.notices);
        assert!(m.notices[0].contains("stays on"), "{:?}", m.notices);
        assert!(m.play(120 * SECOND) <= STEP, "not tried again");
        // Nor after a change that has nothing to do with it.
        m.links(vec![wifi(), tether(true)]);
        m.rule(to);
        assert!(m.play(20 * SECOND) <= STEP);
        // Asked for anew: one more try.
        m.rule(from);
        assert!(m.play(SECOND) <= STEP);
        m.rule(to);
        assert!(m.play(8 * SECOND) < 5 * SECOND);
        assert_eq!(m.notices.len(), 2);
        assert!(m.play(20 * SECOND) <= STEP);
        }
    }

    /// As when a cable is pulled: the game must notice, not go on hearing its
    /// server on the connection it left while the server no longer hears it.
    #[test]
    fn a_game_that_has_to_ask_its_server_does_so_in_time() {
        let wifi_id = wifi().id.0;
        for first in ["{TETHER}", wifi_id.as_str()] {
            let mut m = Match::new(first, vec![wifi(), tether(true)], Follows::WhenAsked);
            assert!(m.play(20 * SECOND) <= STEP);
            for n in 0..10 {
                let to_phone = (n % 2 == 0) == (first == wifi_id);
                m.rule(if to_phone { "{TETHER}" } else { &wifi_id });
                let gap = m.play(20 * SECOND);
                assert!(gap < 2 * SECOND, "from {first}, switch {n}: {gap:?}");
                assert_eq!(m.client_ip() == "172.20.10.2", to_phone);
            }
            assert_eq!(m.notices, [""; 0]);
        }
    }

    /// The game's socket talked to the server over the phone already.
    #[test]
    fn a_running_match_is_switched_to_a_connection_where_its_port_is_taken() {
        let mut c = core(target("{TETHER}"), vec![wifi(), tether(true)]);
        let m = a_match().tuple;
        c.on_socket_event(ev(1234, Proto::Udp, "172.20.10.2:27015", "155.133.1.1:27020"), game(), Instant::now());
        c.shared().flows.lock().unwrap().insert_undecided(m, Instant::now());
        assert_eq!(c.align_udp(&[("0.0.0.0:27015".parse().unwrap(), 1234)], |_| game(), Instant::now()).len(), 1);
        assert_eq!(sent_from(&c, &m), Some("172.20.10.2".parse().unwrap()));
    }

    /// Dota asks some servers every two minutes only. Windows tells of such
    /// a flow once, so it must not be forgotten in between.
    #[test]
    fn a_flow_that_was_silent_for_minutes_goes_the_same_way() {
        let mut c = core(target("{TETHER}"), vec![wifi(), tether(true)]);
        let (m, start) = (a_match(), Instant::now());
        c.on_socket_event(m, game(), start);
        let route = |c: &EngineCore, s: u32| {
            use crate::divert::logic::on_outbound;
            let mut p = crate::testutil::build_v4_udp("192.168.1.20", "155.133.1.1", 27015, 27020, b"ping");
            on_outbound(&mut c.shared().flows.lock().unwrap(), &mut p, start + s * SECOND, &|_| None);
            crate::packet::outbound_tuple(&p).unwrap().local.ip().to_string()
        };
        for s in 0..=240 {
            c.on_tick(start + s * SECOND);
            if s % 120 == 0 {
                assert_eq!(route(&c, s), "172.20.10.2", "after {s} s");
            }
            // It does not keep the router, though.
            assert_eq!(c.has_udp_redirects(), s % 120 < 60, "after {s} s");
        }
        // Not after a change: then it is decided anew.
        c.on_tick(start + 330 * SECOND);
        c.set_config(target(&wifi().id.0));
        assert_eq!(route(&c, 340), "192.168.1.20");
        assert!(c.shared().flows.lock().unwrap().route(&m.tuple).is_none());
    }

    /// The router started, or the phone was connected, during the match.
    #[test]
    fn a_running_match_that_nobody_decided_on_follows_its_rule() {
        let mut c = core(target("{TETHER}"), vec![wifi(), tether(true)]);
        let m = a_match().tuple;
        c.shared().flows.lock().unwrap().insert_undecided(m, Instant::now());
        assert!(c.take_undecided() && !c.take_undecided());
        assert_eq!(c.align_udp(&[(MATCH.parse().unwrap(), 1234)], |_| game(), Instant::now()).len(), 1);
        assert_eq!(sent_from(&c, &m), Some("172.20.10.2".parse().unwrap()));
    }

    #[test]
    fn packets_are_only_looked_at_for_a_rule_off_the_default_link() {
        let wifi_id = wifi().id.0;
        let needs = |cfg: Config, links: Vec<Link>| core(cfg, links).needs_router();
        let both = || vec![wifi(), tether(true)];
        assert_eq!(needs(Config::default(), both()), Some(false));
        assert_eq!(needs(target(&wifi_id), both()), Some(false));
        assert_eq!(needs(target("{TETHER}"), both()), Some(true));
        assert_eq!(needs(target("{GONE}"), both()), Some(true));
        assert_eq!(needs(target("{TETHER}"), vec![tether(true)]), None, "no default now");
        let spread = Target::Combined { links: vec![wifi().id, id("{TETHER}")], sticky_by_destination: false };
        assert_eq!(needs(Config { rules: vec![Rule::new(GAME, spread)], ..Default::default() }, both()), Some(true));
        let mut paused = target("{TETHER}");
        paused.rules[0].paused = true;
        assert_eq!(needs(paused, both()), Some(false));
    }

    /// Nothing but the rule's program is touched, and not for a connection
    /// that is not there.
    #[test]
    fn a_running_match_is_left_alone_without_a_reason() {
        let sockets = [(MATCH.parse().unwrap(), 1234)];
        let other = || Some(PathBuf::from(r"C:\other.exe"));
        let wifi_id = wifi().id.0;
        for (exe, up, from, to) in [
            (other(), true, wifi_id.as_str(), "{TETHER}"),
            (None, true, wifi_id.as_str(), "{TETHER}"),
            (game(), false, wifi_id.as_str(), "{TETHER}"),
        ] {
            let mut c = core(target(from), vec![wifi(), tether(up)]);
            let m = a_match();
            // Seen without its program: it went the default way.
            c.on_socket_event(m, None, Instant::now());
            c.set_config(target(to));
            assert!(c.align_udp(&sockets, |_| exe.clone(), Instant::now()).is_empty(), "{exe:?} {up}");
            assert_eq!(sent_from(&c, &m.tuple), None);
        }
        // One of the rule's connections already.
        let mut c = core(target("{TETHER}"), vec![wifi(), tether(true)]);
        let m = a_match();
        c.on_socket_event(m, game(), Instant::now());
        let both = Target::Combined { links: vec![wifi().id, id("{TETHER}")], sticky_by_destination: false };
        c.set_config(Config { rules: vec![Rule::new(GAME, both)], ..Default::default() });
        assert!(c.align_udp(&sockets, |_| game(), Instant::now()).is_empty());
        // Started by the peer, which waits for replies from the same address.
        let mut c = core(target(&wifi_id), vec![wifi(), tether(true)]);
        c.on_socket_event(SocketEvent { accepted: true, ..m }, None, Instant::now());
        c.set_config(target("{TETHER}"));
        assert!(c.align_udp(&sockets, |_| game(), Instant::now()).is_empty());
    }

    #[test]
    fn redirect_is_inserted() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let e = tcp("192.168.1.20:50000");
        assert_eq!(c.on_socket_event(e, game(), Instant::now()), None);
        assert!(matches!(route_of(&c, &e.tuple), Some(Route::Redirect { .. })));
        assert_eq!(c.counters().redirected, 1);
    }

    #[test]
    fn system_pids_are_ignored() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        for pid in [0, 4] {
            let e = ev(pid, Proto::Tcp, "192.168.1.20:50001", "1.1.1.1:443");
            assert_eq!(c.on_socket_event(e, game(), Instant::now()), None);
            assert_eq!(route_of(&c, &e.tuple), None, "pid {pid} inserted");
        }
        assert_eq!(c.counters().system, 2);
    }

    #[test]
    fn existing_entry_is_not_overwritten() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let e = tcp("192.168.1.20:50000");
        // The router timed out its hold and recorded Default first.
        c.shared().flows.lock().unwrap().insert(e.tuple, Route::Default, Instant::now());
        assert_eq!(c.on_socket_event(e, game(), Instant::now()), None);
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default));
        assert_eq!(c.counters().late, 1);
        assert_eq!(c.counters().redirected, 0);
    }

    #[test]
    fn unspecified_local_takes_default_link_address() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let e = ev(1234, Proto::Udp, "0.0.0.0:5353", "8.8.8.8:53");
        c.on_socket_event(e, game(), Instant::now());
        let real = FiveTuple { local: "192.168.1.20:5353".parse().unwrap(), ..e.tuple };
        assert!(matches!(route_of(&c, &real), Some(Route::Redirect { .. })));
        assert_eq!(route_of(&c, &e.tuple), None);
    }

    #[test]
    fn unspecified_local_without_default_family_is_skipped() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let e = ev(1234, Proto::Udp, "[::]:5353", "[2001:db8::1]:53");
        assert_eq!(c.on_socket_event(e, game(), Instant::now()), None);
        assert_eq!(c.counters().no_default_addr, 1);
        assert_eq!(c.counters().redirected + c.counters().defaulted, 0);
    }

    #[test]
    fn socket_bound_to_other_link_is_recorded_default() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let e = tcp("172.20.10.2:50000");
        assert_eq!(c.on_socket_event(e, game(), Instant::now()), None);
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default));
        assert_eq!(c.counters().bound_elsewhere, 1);
        // And it blocks a redirect from colliding with it.
        let other = tcp("192.168.1.20:50000");
        c.on_socket_event(other, game(), Instant::now());
        assert_eq!(route_of(&c, &other.tuple), Some(Route::Default));
    }

    #[test]
    fn fallback_notice_once_per_outage() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(false)]);
        let t0 = Instant::now();
        let first = c.on_socket_event(at(tcp("192.168.1.20:50000"), t0), game(), t0);
        assert_eq!(
            first,
            Some(UiEvent::Notice("game.exe: iPhone USB unavailable, using default connection".into()))
        );
        for (port, secs) in [(50001, 30), (50002, 59)] {
            let t = t0 + Duration::from_secs(secs);
            assert_eq!(c.on_socket_event(at(tcp(&format!("192.168.1.20:{port}")), t), game(), t), None);
        }
        // Not again while it stays away, however long.
        for (port, secs) in [(50003, 61), (50004, 3 * 60 * 60)] {
            let t = t0 + Duration::from_secs(secs);
            assert_eq!(c.on_socket_event(at(tcp(&format!("192.168.1.20:{port}")), t), game(), t), None);
        }
        // Back, and gone again: said again, but not within a minute of the last.
        c.on_links(vec![wifi(), tether(true)]);
        c.on_links(vec![wifi(), tether(false)]);
        let t = t0 + Duration::from_secs(3 * 60 * 60 + 1);
        assert!(c.on_socket_event(at(tcp("192.168.1.20:50005"), t), game(), t).is_some());
        c.on_links(vec![wifi(), tether(true)]);
        c.on_links(vec![wifi(), tether(false)]);
        let t = t + Duration::from_secs(10);
        assert_eq!(c.on_socket_event(at(tcp("192.168.1.20:50006"), t), game(), t), None, "it came and went quickly");
    }

    #[test]
    fn back_notice_once_when_link_returns() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(false)]);
        c.on_socket_event(tcp("192.168.1.20:50000"), game(), Instant::now());
        let evs = c.on_links(vec![wifi(), tether(true)]);
        assert_eq!(
            evs,
            vec![
                UiEvent::Notice("iPhone USB back, game.exe using it again".into()),
                UiEvent::Links(vec![wifi(), tether(true)]),
            ]
        );
        let evs = c.on_links(vec![wifi(), tether(true)]);
        assert_eq!(evs, vec![UiEvent::Links(vec![wifi(), tether(true)])]);
    }

    fn cfg_game_combined() -> Config {
        Config {
            rules: vec![Rule::new(
                GAME,
                Target::Combined { links: vec![id("{TETHER}"), id("{USB2}")], sticky_by_destination: false },
            )],
            ..Default::default()
        }
    }

    fn usb2(up: bool) -> Link {
        Link {
            id: id("{USB2}"),
            name: "Phone 2".into(),
            if_index: 17,
            v4: Some(Ipv4Addr::new(10, 9, 9, 2)),
            ..tether(up)
        }
    }

    #[test]
    fn a_retargeted_rule_gets_no_back_notice_for_a_link_it_dropped() {
        // Review #22: waiting state survived a rule's retarget.
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(false)]);
        assert!(c.on_socket_event(tcp("192.168.1.20:50000"), game(), Instant::now()).is_some());
        let mut cfg = cfg_game_to_tether();
        cfg.rules[0].target = Target::Link(id("{WIFI}"));
        c.set_config(cfg);
        assert_eq!(c.on_links(vec![wifi(), tether(true)]), vec![UiEvent::Links(vec![wifi(), tether(true)])]);
    }

    #[test]
    fn set_config_drops_notice_state_of_removed_rules() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(false)]);
        let t0 = Instant::now();
        assert!(c.on_socket_event(at(tcp("192.168.1.20:50000"), t0), game(), t0).is_some());
        c.set_config(Config::default());
        assert!(c.waiting.is_empty() && c.last_fallback_notice.is_empty());
        // Put back: the rate limit starts over, so the notice comes at once.
        c.set_config(cfg_game_to_tether());
        assert!(c.on_socket_event(at(tcp("192.168.1.20:50001"), t0), game(), t0).is_some());
    }

    #[test]
    fn a_late_event_gives_no_notice() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(false)]);
        let e = tcp("192.168.1.20:50000");
        c.shared().flows.lock().unwrap().insert(e.tuple, Route::Default, Instant::now());
        assert_eq!(c.on_socket_event(e, game(), Instant::now()), None);
        assert_eq!(c.counters().late, 1);
        assert!(c.waiting.is_empty());
    }

    #[test]
    fn combined_back_notices_name_each_returning_link() {
        let mut c = core(cfg_game_combined(), vec![wifi(), tether(false), usb2(false)]);
        let n = c.on_socket_event(tcp("192.168.1.20:50000"), game(), Instant::now());
        assert_eq!(n, Some(UiEvent::Notice("game.exe: iPhone USB + Phone 2 unavailable, using default connection".into())));
        let evs = c.on_links(vec![wifi(), tether(true), usb2(false)]);
        assert_eq!(evs[0], UiEvent::Notice("iPhone USB back, game.exe using it again".into()));
        assert_eq!(evs.len(), 2);
        let evs = c.on_links(vec![wifi(), tether(true), usb2(true)]);
        assert_eq!(evs[0], UiEvent::Notice("Phone 2 back, game.exe using it again".into()));
        assert!(c.waiting.is_empty());
    }

    #[test]
    fn v4_mapped_unspecified_counts_as_unspecified() {
        assert!(is_unspecified("0.0.0.0".parse().unwrap()));
        assert!(is_unspecified("::".parse().unwrap()));
        assert!(is_unspecified("::ffff:0.0.0.0".parse().unwrap()), "a dual-stack socket's v4 wildcard");
        assert!(!is_unspecified("::ffff:1.2.3.4".parse().unwrap()));
        assert!(!is_unspecified("192.168.1.20".parse().unwrap()));
    }

    #[test]
    fn link_down_retires_its_flows() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let e = tcp("192.168.1.20:50000");
        c.on_socket_event(e, game(), Instant::now());
        c.on_links(vec![wifi(), tether(false)]);
        assert_eq!(route_of(&c, &e.tuple), None);
        assert_eq!(*c.shared().links.read().unwrap(), vec![wifi(), tether(false)]);
    }

    #[test]
    fn redirects_to_a_link_that_became_default_are_retired() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let e = tcp("192.168.1.20:50000");
        c.on_socket_event(e, game(), Instant::now());
        assert!(matches!(route_of(&c, &e.tuple), Some(Route::Redirect { .. })));
        // The tether becomes the Windows default (same address, still up).
        let mut w = wifi();
        w.is_default = false;
        let mut t = tether(true);
        t.is_default = true;
        c.on_links(vec![w, t]);
        assert_eq!(route_of(&c, &e.tuple), None);
    }

    #[test]
    fn address_change_retires_flows_on_old_address() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let e = tcp("192.168.1.20:50000");
        c.on_socket_event(e, game(), Instant::now());
        let mut t = tether(true);
        t.v4 = Some(Ipv4Addr::new(172, 20, 10, 3));
        c.on_links(vec![wifi(), t]);
        assert_eq!(route_of(&c, &e.tuple), None);
    }

    #[test]
    fn tick_expires_idle_udp() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let t0 = Instant::now();
        let e = ev(1234, Proto::Udp, "192.168.1.20:5353", "8.8.8.8:53");
        c.on_socket_event(e, game(), t0);
        c.on_tick(t0 + Duration::from_secs(61));
        assert_eq!(route_of(&c, &e.tuple), None);
    }

    #[test]
    fn stale_default_does_not_block_new_connection_on_same_tuple() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let e = tcp("192.168.1.20:50000");
        let t0 = e.at;
        c.shared().flows.lock().unwrap().insert(e.tuple, Route::Default, t0 + Duration::from_millis(15));
        // A Default made after the connect (router's 15 ms hold ran out) is respected...
        c.on_socket_event(e, game(), t0 + Duration::from_millis(20));
        assert_eq!(c.counters().late, 1);
        // ...but for a later connect on the same tuple it is an earlier connection's, replaced.
        let t1 = t0 + Duration::from_secs(3);
        c.on_socket_event(at(e, t1), game(), t1);
        assert!(matches!(route_of(&c, &e.tuple), Some(Route::Redirect { .. })));
        assert_eq!(c.counters().late, 1);
    }

    #[test]
    fn no_notice_when_fallback_is_only_a_missing_family() {
        let mut w = wifi();
        w.v6 = Some("2001:db8::20".parse().unwrap());
        let mut c = core(cfg_game_to_tether(), vec![w.clone(), tether(true)]);
        let e = ev(1234, Proto::Tcp, "[2001:db8::20]:50000", "[2001:db8::1]:443");
        assert_eq!(c.on_socket_event(e, game(), Instant::now()), None);
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default));
        // Nothing is waiting either, so no false "back" notice.
        assert_eq!(c.on_links(vec![w.clone(), tether(true)]), vec![UiEvent::Links(vec![w, tether(true)])]);
    }

    /// Wi-Fi (default) and tether, both dual-stack: stable plus temporary
    /// IPv6 addresses, the temporary one preferred.
    fn dual_stack() -> (Link, Link) {
        let mut w = wifi();
        w.v6 = Some("2001:db8::bbbb".parse().unwrap());
        w.v6_other = vec!["2001:db8::20".parse().unwrap(), "2001:db8::aaaa".parse().unwrap()];
        let mut t = tether(true);
        t.v6 = Some("2a00:1::cccc".parse().unwrap());
        t.v6_other = vec!["2a00:1::2".parse().unwrap()];
        (w, t)
    }

    #[test]
    fn v6_from_any_default_address_is_redirected_to_the_preferred_tether_address() {
        // Regression (final review I3): only one v6 address per link was
        // known, so connections from temporary addresses counted as "bound
        // elsewhere" and silently went the default way.
        let (w, t) = dual_stack();
        let mut c = core(cfg_game_to_tether(), vec![w, t]);
        let now = Instant::now();
        for (i, local) in ["2001:db8::bbbb", "2001:db8::aaaa", "2001:db8::20"].iter().enumerate() {
            let e = ev(1234, Proto::Tcp, &format!("[{local}]:{}", 50000 + i), "[2606:4700::1111]:443");
            assert_eq!(c.on_socket_event(e, game(), now), None);
            assert_eq!(
                route_of(&c, &e.tuple),
                Some(Route::Redirect { link: id("{TETHER}"), rewritten_local: "2a00:1::cccc".parse().unwrap() }),
                "from {local}"
            );
        }
        assert_eq!(c.counters().redirected, 3);
        assert_eq!(c.counters().bound_elsewhere, 0);
    }

    #[test]
    fn v6_addresses_of_live_redirects_are_pinned_for_the_link_monitor() {
        // Review N3: the monitor must not drop an address such a flow uses.
        let (w, t) = dual_stack();
        let mut c = core(cfg_game_to_tether(), vec![w, t]);
        let pinned = c.pinned_v6();
        let now = Instant::now();
        let e = ev(1234, Proto::Udp, "[2001:db8::aaaa]:50000", "[2606:4700::1111]:443");
        c.on_socket_event(e, game(), now);
        let want: HashSet<std::net::Ipv6Addr> =
            ["2001:db8::aaaa", "2a00:1::cccc"].iter().map(|s| s.parse().unwrap()).collect();
        assert_eq!(*pinned.lock().unwrap(), want, "pinned as soon as the flow is decided");
        c.on_tick(now + Duration::from_secs(1));
        assert_eq!(*pinned.lock().unwrap(), want, "still live");
        c.on_tick(now + Duration::from_secs(61));
        assert!(pinned.lock().unwrap().is_empty(), "unpinned once the flow expired");
    }

    #[test]
    fn v6_unspecified_local_takes_the_preferred_default_address() {
        let (w, t) = dual_stack();
        let mut c = core(cfg_game_to_tether(), vec![w, t]);
        let e = ev(1234, Proto::Udp, "[::]:5353", "[2606:4700::1111]:53");
        c.on_socket_event(e, game(), Instant::now());
        let real = FiveTuple { local: "[2001:db8::bbbb]:5353".parse().unwrap(), ..e.tuple };
        assert!(matches!(route_of(&c, &real), Some(Route::Redirect { .. })));
    }

    #[test]
    fn v6_bound_to_a_tether_address_is_bound_elsewhere() {
        let (w, t) = dual_stack();
        let mut c = core(cfg_game_to_tether(), vec![w, t]);
        let e = ev(1234, Proto::Tcp, "[2a00:1::2]:50000", "[2606:4700::1111]:443");
        assert_eq!(c.on_socket_event(e, game(), Instant::now()), None);
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default));
        assert_eq!(c.counters().bound_elsewhere, 1);
    }

    #[test]
    fn v6_rule_to_a_link_without_global_v6_falls_back_quietly() {
        // Tether has IPv4 only: the v6 flow keeps the default link, no notice
        // (the existing family fallback).
        let (w, _) = dual_stack();
        let mut c = core(cfg_game_to_tether(), vec![w, tether(true)]);
        let e = ev(1234, Proto::Tcp, "[2001:db8::aaaa]:50000", "[2606:4700::1111]:443");
        assert_eq!(c.on_socket_event(e, game(), Instant::now()), None);
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default));
        assert_eq!(c.counters().defaulted, 1);
    }

    #[test]
    fn vanished_temporary_address_retires_its_flows() {
        let (w, t) = dual_stack();
        let mut c = core(cfg_game_to_tether(), vec![w.clone(), t.clone()]);
        let e = ev(1234, Proto::Tcp, "[2001:db8::aaaa]:50000", "[2606:4700::1111]:443");
        c.on_socket_event(e, game(), Instant::now());
        assert!(route_of(&c, &e.tuple).is_some());
        let mut w2 = w;
        w2.v6_other.retain(|a| a.to_string() != "2001:db8::aaaa");
        c.on_links(vec![w2, t]);
        assert_eq!(route_of(&c, &e.tuple), None);
    }

    #[test]
    fn n4_connection_from_a_new_temporary_address_is_never_redirected_mid_life() {
        let (w, t) = dual_stack();
        let mut c = core(cfg_game_to_tether(), vec![w.clone(), t.clone()]);
        // Regression (final review N4). The game connects from a
        // just-preferred temporary address. The active outbound filter does
        // not match it yet, so its SYN leaves the default link unrewritten
        // and the router never sees it.
        let e = ev(1234, Proto::Tcp, "[2001:db8::77]:50000", "[2606:4700::1111]:443");
        // The engine handles the queued link change and swaps the filter
        // before that connection's socket event.
        let mut w2 = w;
        w2.v6_other.push("2001:db8::77".parse().unwrap());
        c.on_links(vec![w2, t]);
        c.filters_applied(e.at + Duration::from_millis(5));
        assert_eq!(c.on_socket_event(e, game(), e.at + Duration::from_millis(6)), None);
        // Already on the default link: it must stay Default for life.
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default));
        assert_eq!(c.counters().redirected, 0);
        assert_eq!(c.counters().missed, 1);
        // A later connection from that address is captured, so redirected.
        let later = e.at + Duration::from_millis(10);
        let e2 = at(ev(1234, Proto::Tcp, "[2001:db8::77]:50001", "[2606:4700::1111]:443"), later);
        c.on_socket_event(e2, game(), later);
        assert!(matches!(route_of(&c, &e2.tuple), Some(Route::Redirect { .. })));
    }

    #[test]
    fn n4_address_known_to_the_engine_but_not_yet_to_the_filter_is_never_redirected() {
        // The link change is applied but the filter update failed (or has
        // not run): the address is known, its packets are not captured.
        let (w, t) = dual_stack();
        let mut c = core(cfg_game_to_tether(), vec![w.clone(), t.clone()]);
        let mut w2 = w;
        w2.v6_other.push("2001:db8::77".parse().unwrap());
        c.on_links(vec![w2, t]);
        let e = ev(1234, Proto::Udp, "[2001:db8::77]:5000", "[2606:4700::1111]:443");
        c.on_socket_event(e, game(), e.at);
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default));
        // Addresses the old filter already captured still redirect.
        let e = ev(1234, Proto::Udp, "[2001:db8::aaaa]:5001", "[2606:4700::1111]:443");
        c.on_socket_event(e, game(), e.at);
        assert!(matches!(route_of(&c, &e.tuple), Some(Route::Redirect { .. })));
    }

    #[test]
    fn connect_before_the_router_started_is_never_redirected() {
        let e = tcp("192.168.1.20:50000");
        let mut c = EngineCore::new(cfg_game_to_tether(), vec![wifi(), tether(true)], 1);
        c.on_socket_event(e, game(), e.at);
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default), "no router: nothing captured");
        c.filters_applied(e.at + Duration::from_millis(1));
        let e = at(tcp("192.168.1.20:50001"), e.at);
        c.on_socket_event(e, game(), e.at + Duration::from_millis(2));
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default), "connected before the start");
        c.reset_flows();
        let e = tcp("192.168.1.20:50002");
        c.on_socket_event(e, game(), e.at);
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default), "router gone: nothing captured");
    }

    #[test]
    fn event_without_a_driver_timestamp_never_switches_a_flow() {
        // Review R1: a missing timestamp used to give the receive time, which
        // can be after the router passed the first packet as Default; that
        // entry then looked like an earlier connection's and was replaced.
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let now = Instant::now();
        let e = at(tcp("192.168.1.20:50000"), crate::divert::captured_at(0));
        c.shared().flows.lock().unwrap().insert(e.tuple, Route::Default, now);
        c.on_socket_event(e, game(), now + Duration::from_millis(30));
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default));
        // With no entry yet it is handled as late: Default, counted missed.
        let e = at(tcp("192.168.1.20:50001"), crate::divert::captured_at(0));
        c.on_socket_event(e, game(), Instant::now());
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default));
        assert_eq!(c.counters().missed, 1);
        assert_eq!(c.counters().redirected, 0);
    }

    #[test]
    fn missed_counts_only_ruled_programs() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let e = tcp("192.168.1.20:50000");
        c.on_socket_event(e, Some(PathBuf::from(r"C:\Other\browser.exe")), e.at + LATE_EVENT);
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default));
        assert_eq!((c.counters().missed, c.counters().defaulted), (0, 1));
        let e = tcp("192.168.1.20:50001");
        c.on_socket_event(e, game(), e.at + LATE_EVENT);
        assert_eq!((c.counters().missed, c.counters().defaulted), (1, 1));
    }

    #[test]
    fn event_processed_a_second_late_is_never_redirected() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let e = tcp("192.168.1.20:50000");
        c.on_socket_event(e, game(), e.at + LATE_EVENT);
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default));
        assert_eq!(c.counters().missed, 1);
        let e = tcp("192.168.1.20:50001");
        c.on_socket_event(e, game(), e.at + LATE_EVENT - Duration::from_millis(1));
        assert!(matches!(route_of(&c, &e.tuple), Some(Route::Redirect { .. })));
    }

    #[test]
    fn n4_default_flow_seen_by_the_router_stays_default_when_its_event_is_processed_late() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        // Regression: the engine used to drop a Default entry 2 s or older
        // as "an earlier connection's" and redirect the live flow.
        let e = tcp("192.168.1.20:50000");
        let t0 = e.at;
        // The router held the SYN 15 ms, got no decision and passed it: Default.
        c.shared().flows.lock().unwrap().insert(e.tuple, Route::Default, t0 + Duration::from_millis(15));
        // The engine was stalled and only now processes the connect event.
        c.on_socket_event(e, game(), t0 + Duration::from_secs(3));
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default));
        assert_eq!(c.counters().redirected, 0);
    }

    #[test]
    fn combined_with_the_default_link_sends_some_flows_the_default_way() {
        // Live run: Combined [default Ethernet, Wi-Fi]. Picks of the default
        // link must be recorded Default (the router passes them unchanged out
        // of the default link), and from a fresh start both links get flows.
        let cfg = Config {
            rules: vec![Rule::new(
                GAME,
                Target::Combined { links: vec![id("{WIFI}"), id("{TETHER}")], sticky_by_destination: false },
            )],
            ..Default::default()
        };
        let mut c = core(cfg, vec![wifi(), tether(true)]);
        // Only the tether has been busy (and is measured), as in the live run.
        c.on_throughput(
            [(id("{TETHER}"), Throughput { max_seen_down_bps: 8_000_000, measured: true, ..Default::default() })].into(),
        );
        let (mut default, mut redirected) = (0, 0);
        for i in 0..100u16 {
            let e = tcp(&format!("192.168.1.20:{}", 40_000 + i));
            c.on_socket_event(e, game(), e.at);
            match route_of(&c, &e.tuple) {
                Some(Route::Default) => default += 1,
                Some(Route::Redirect { link, .. }) if link == id("{TETHER}") => redirected += 1,
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!((30..=70).contains(&default), "default {default}, redirected {redirected}");
        assert_eq!(c.counters().defaulted, default);
        assert_eq!(c.counters().redirected, redirected);
    }

    #[test]
    fn only_quick_fail_opens_in_a_row_stop_automatic_restarts() {
        // Review #30.
        let quick = Duration::from_secs(1);
        let mut n = 0;
        for _ in 0..MAX_QUICK_TRIPS {
            n = count_trip(n, quick);
        }
        assert_eq!(n, MAX_QUICK_TRIPS, "three quick trips block restarts");
        assert_eq!(count_trip(n, HEALTHY_FOR), 1, "a router that ran a while starts the count over");
        assert_eq!(count_trip(0, Duration::ZERO), 1);
        assert!(TRIPPED_TOO_OFTEN_TEXT.contains("Restart LanControl"));
    }

    #[test]
    fn a_peer_started_udp_flow_is_default_at_once_even_for_a_ruled_program() {
        // Review M13: no CONNECT comes for replies to such a peer.
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let mut e = ev(1234, Proto::Udp, "0.0.0.0:27015", "5.5.5.5:3478");
        e.accepted = true;
        assert_eq!(c.on_socket_event(e, game(), Instant::now()), None);
        let real = FiveTuple { local: "192.168.1.20:27015".parse().unwrap(), ..e.tuple };
        assert_eq!(route_of(&c, &real), Some(Route::Default));
        assert_eq!(c.counters().accepted, 1);
        assert_eq!(c.counters().redirected, 0);
        // An existing entry is left alone.
        let mut e2 = ev(1234, Proto::Udp, "192.168.1.20:27016", "5.5.5.5:3478");
        c.shared().flows.lock().unwrap().insert(
            e2.tuple,
            Route::Redirect { link: id("{TETHER}"), rewritten_local: "172.20.10.2".parse().unwrap() },
            Instant::now(),
        );
        e2.accepted = true;
        c.on_socket_event(e2, game(), Instant::now());
        assert!(matches!(route_of(&c, &e2.tuple), Some(Route::Redirect { .. })));
    }

    #[test]
    fn a_peer_that_reached_the_target_link_does_not_block_redirects_from_its_port() {
        // Review m1.
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let mut a = ev(1234, Proto::Udp, "172.20.10.2:27015", "5.5.5.5:3478");
        a.accepted = true;
        c.on_socket_event(a, game(), Instant::now());
        assert_eq!(route_of(&c, &a.tuple), Some(Route::Default));
        assert_eq!(c.counters().accepted, 1);
        let next = ev(1234, Proto::Udp, "0.0.0.0:27015", "6.6.6.6:3478");
        c.on_socket_event(next, game(), Instant::now());
        let real = FiveTuple { local: "192.168.1.20:27015".parse().unwrap(), ..next.tuple };
        assert!(matches!(route_of(&c, &real), Some(Route::Redirect { .. })));
    }

    #[test]
    fn every_peer_of_one_udp_socket_is_redirected() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let peers = ["5.5.5.5:3478", "6.6.6.6:3478", "6.6.6.6:3479", "7.7.7.7:443"];
        for p in peers {
            c.on_socket_event(ev(1234, Proto::Udp, "0.0.0.0:27015", p), game(), Instant::now());
        }
        assert_eq!(c.counters().redirected, peers.len() as u64);
        for p in peers {
            let t = |local: &str| FiveTuple { proto: Proto::Udp, local: local.parse().unwrap(), remote: p.parse().unwrap() };
            let orig = c.shared().flows.lock().unwrap().lookup_inbound(&t("172.20.10.2:27015"), Instant::now());
            assert_eq!(orig, Some(t("192.168.1.20:27015")));
        }
        // TCP: one flow per port, as before.
        let mut other = ev(1234, Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443");
        c.on_socket_event(other, game(), Instant::now());
        other.tuple.remote = "2.2.2.2:443".parse().unwrap();
        c.on_socket_event(other, game(), Instant::now());
        assert_eq!(route_of(&c, &other.tuple), Some(Route::Default));
    }

    #[test]
    fn lan_destinations_of_a_ruled_program_stay_default() {
        // Review M14: the outbound filter skips the default link's subnet.
        let mut w = wifi();
        w.v4_prefix = 24;
        let mut c = core(cfg_game_to_tether(), vec![w, tether(true)]);
        let lan = ev(1234, Proto::Tcp, "192.168.1.20:50000", "192.168.1.50:445");
        assert_eq!(c.on_socket_event(lan, game(), Instant::now()), None);
        assert_eq!(route_of(&c, &lan.tuple), Some(Route::Default));
        let mcast = ev(1234, Proto::Udp, "192.168.1.20:5353", "224.0.0.251:5353");
        c.on_socket_event(mcast, game(), Instant::now());
        assert_eq!(route_of(&c, &mcast.tuple), Some(Route::Default));
        let wan = tcp("192.168.1.20:50001");
        c.on_socket_event(wan, game(), Instant::now());
        assert!(matches!(route_of(&c, &wan.tuple), Some(Route::Redirect { .. })));
        assert_eq!((c.counters().defaulted, c.counters().redirected), (2, 1));
    }

    /// `wifi()` (the default) and `tether()` on the given IPv4 networks.
    fn lan_links(default: (&str, u8), other: (&str, u8), other_up: bool) -> Vec<Link> {
        let (mut w, mut t) = (wifi(), tether(other_up));
        (w.v4, w.v4_prefix) = (Some(default.0.parse().unwrap()), default.1);
        (t.v4, t.v4_prefix) = (Some(other.0.parse().unwrap()), other.1);
        vec![w, t]
    }

    #[test]
    fn a_rule_to_a_link_on_the_same_lan_covers_lan_hosts() {
        // Review I1: Ethernet and Wi-Fi both on 192.168.10.x.
        let mut c = core(cfg_game_to_tether(), lan_links(("192.168.10.20", 24), ("192.168.10.30", 24), true));
        let nas = ev(1234, Proto::Tcp, "192.168.10.20:50000", "192.168.10.5:445");
        c.on_socket_event(nas, game(), Instant::now());
        assert!(matches!(route_of(&c, &nas.tuple), Some(Route::Redirect { .. })));
        let mcast = ev(1234, Proto::Udp, "192.168.10.20:5353", "224.0.0.251:5353");
        c.on_socket_event(mcast, game(), Instant::now());
        assert_eq!(route_of(&c, &mcast.tuple), Some(Route::Default));
    }

    #[test]
    fn a_connection_from_before_the_lan_was_captured_is_never_redirected() {
        // Review m2, and the other link joining the LAN: the LAN was left
        // alone when this connection sent its first packet.
        let off = lan_links(("192.168.10.20", 24), ("172.20.10.2", 24), true);
        let on = lan_links(("192.168.10.20", 24), ("192.168.10.30", 24), true);
        let mut c = core(cfg_game_to_tether(), off);
        let before = ev(1234, Proto::Tcp, "192.168.10.20:50000", "192.168.10.5:445");
        std::thread::sleep(Duration::from_millis(2));
        c.on_links(on);
        c.filters_applied(Instant::now());
        c.on_socket_event(before, game(), Instant::now());
        assert_eq!(route_of(&c, &before.tuple), Some(Route::Default));
        let after = ev(1234, Proto::Tcp, "192.168.10.20:50001", "192.168.10.5:445");
        c.on_socket_event(after, game(), Instant::now());
        assert!(matches!(route_of(&c, &after.tuple), Some(Route::Redirect { .. })));
    }

    #[test]
    fn redirects_into_a_range_the_filter_starts_to_skip_are_retired() {
        // Review m2: the default link's prefix widens, its address stays.
        let mut c = core(cfg_game_to_tether(), lan_links(("192.168.10.20", 24), ("172.20.10.2", 28), true));
        let near = ev(1234, Proto::Tcp, "192.168.10.20:50000", "192.168.5.5:443");
        let far = tcp("192.168.10.20:50001");
        for e in [near, far] {
            c.on_socket_event(e, game(), Instant::now());
            assert!(matches!(route_of(&c, &e.tuple), Some(Route::Redirect { .. })));
        }
        c.on_links(lan_links(("192.168.10.20", 16), ("172.20.10.2", 28), true));
        assert_eq!(route_of(&c, &near.tuple), None);
        assert!(matches!(route_of(&c, &far.tuple), Some(Route::Redirect { .. })));
    }

    #[test]
    fn a_redirect_is_always_captured_by_the_filters_that_are_active() {
        // Review I1 and R1-1: three link states in a row. Each of the two
        // filter updates may swap the outbound handle, the inbound one,
        // both or neither; then a retry works. At every step, connections
        // from just before the update (handled after it) and from after it.
        // The filters are evaluated by WinDivert itself.
        let eth = ("192.168.10.20", 24);
        let mut flipped = lan_links(eth, ("192.168.10.30", 24), true);
        (flipped[0].is_default, flipped[1].is_default) = (false, true);
        let states = [
            lan_links(eth, ("192.168.10.30", 24), true),        // both on one LAN
            lan_links(eth, ("192.168.10.30", 24), false),       // the other one down
            lan_links(eth, ("172.20.10.2", 28), true),          // a tether
            lan_links((eth.0, 16), ("172.20.10.2", 28), true),  // wider LAN
            lan_links((eth.0, 16), ("192.168.10.30", 24), true), // partial overlap
            lan_links(eth, ("192.168.10.30", 0), true),         // prefix unknown
            flipped,                                            // the other one is the default
        ];
        let remotes = ["192.168.10.5", "192.168.5.5", "1.1.1.1", "224.0.0.251"];
        let both = [(true, true), (true, false), (false, true), (false, false)];
        let combined = Config {
            rules: vec![Rule::new(
                GAME,
                Target::Combined { links: vec![id("{WIFI}"), id("{TETHER}")], sticky_by_destination: false },
            )],
            ..Default::default()
        };
        let runs = states.iter().flat_map(|a| states.iter().map(move |b| (a, b)));
        let runs = runs.flat_map(|(a, b)| states.iter().map(move |c| (a, b, c)));
        let runs = runs.flat_map(|r| both.map(|x| (r, x))).flat_map(|(r, x)| both.map(|y| (r, x, y)));
        let mut redirected = 0;
        for (n, ((a, b, c3), first, second)) in runs.enumerate() {
            let cfg = if n % 2 == 0 { cfg_game_to_tether() } else { combined.clone() };
            let mut c = core(cfg, a.clone());
            // The links each active filter was built for.
            let (mut out, mut inb) = (a, a);
            let mut flows: Vec<FiveTuple> = Vec::new();
            let mut port = 50_000u16;
            for (links, (out_ok, in_ok)) in [(a, (true, true)), (b, first), (c3, second), (c3, (true, true))] {
                let what = || format!("{first:?} {second:?}: {a:?} -> {b:?} -> {c3:?}");
                let mut connect = |c: &EngineCore| {
                    let from = c.links().iter().find(|l| l.is_default).unwrap().v4.unwrap();
                    remotes.map(|r| {
                        port += 1;
                        ev(1234, Proto::Tcp, &format!("{from}:{port}"), &format!("{r}:443"))
                    })
                };
                let captured = |by: &[Link], t: &FiveTuple| {
                    let (l, r) = (t.local.ip().to_string(), t.remote.ip().to_string());
                    divert::outbound_filter_matches(by, &divert::Ports::default(), &crate::testutil::build_v4_tcp(&l, &r, t.local.port(), 443, b""))
                };
                let earlier = connect(&c);
                let was_out = out;
                // Later than the connects above by any clock.
                let at = earlier[3].at + Duration::from_nanos(100);
                c.on_links(links.clone());
                c.filters_updated(out_ok, in_ok, at);
                if out_ok {
                    out = links;
                }
                if in_ok {
                    inb = links;
                }
                for e in earlier {
                    c.on_socket_event(e, game(), e.at);
                    if matches!(route_of(&c, &e.tuple), Some(Route::Redirect { .. })) {
                        assert!(captured(was_out, &e.tuple), "its first packet passed by: {:?}, {}", e.tuple, what());
                        flows.push(e.tuple);
                    }
                }
                for mut e in connect(&c) {
                    e.at = e.at.max(at);
                    c.on_socket_event(e, game(), e.at);
                    flows.push(e.tuple);
                }
                // Every live redirect: its packets and its replies are seen.
                for t in &flows {
                    let Some(Route::Redirect { rewritten_local, .. }) = route_of(&c, t) else { continue };
                    redirected += 1;
                    assert!(captured(out, t), "outbound not captured: {t:?}, {}", what());
                    let (r, l) = (t.remote.ip().to_string(), rewritten_local.to_string());
                    let reply = crate::testutil::build_v4_tcp(&r, &l, 443, t.local.port(), b"");
                    assert!(divert::inbound_filter_matches(inb, &divert::Ports::default(), &reply), "replies not captured: {t:?}, {}", what());
                }
            }
        }
        assert!(redirected > 5000, "the check saw real redirects: {redirected}");
    }

    #[test]
    fn a_half_failed_filter_update_still_tells_which_lan_is_skipped() {
        // Review R1-1, the reviewer's sequence.
        let on = lan_links(("192.168.10.20", 24), ("192.168.10.30", 24), true);
        let off = lan_links(("192.168.10.20", 24), ("172.20.10.2", 28), true);
        let nas = |port: u16| ev(1234, Proto::Tcp, &format!("192.168.10.20:{port}"), "192.168.10.5:445");
        let mut c = core(cfg_game_to_tether(), on.clone());
        c.on_links(off);
        c.filters_updated(true, false, Instant::now()); // the LAN is skipped from now on
        // No redirect without its inbound capture.
        let wan = tcp("192.168.10.20:50001");
        c.on_socket_event(wan, game(), Instant::now());
        assert_eq!(route_of(&c, &wan.tuple), Some(Route::Default));
        c.on_links(on);
        c.filters_updated(false, true, Instant::now());
        let e = nas(50002);
        c.on_socket_event(e, game(), Instant::now());
        assert_eq!(route_of(&c, &e.tuple), Some(Route::Default), "the active filter skips it");
        // The retry works: connections from before it stay Default.
        let before = nas(50003);
        c.filters_updated(true, true, before.at + Duration::from_nanos(100));
        c.on_socket_event(before, game(), before.at);
        assert_eq!(route_of(&c, &before.tuple), Some(Route::Default));
        std::thread::sleep(Duration::from_millis(1));
        let after = nas(50004);
        c.on_socket_event(after, game(), Instant::now());
        assert!(matches!(route_of(&c, &after.tuple), Some(Route::Redirect { .. })));
    }

    #[test]
    fn a_peer_of_a_socket_on_the_target_link_is_never_taken_from_it() {
        // Review R1-2: program B has 172.20.10.2:5000 and Q contacted it.
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let mut b = ev(99, Proto::Udp, "172.20.10.2:5000", "6.6.6.6:3478");
        b.accepted = true;
        c.on_socket_event(b, None, Instant::now());
        let same = ev(1234, Proto::Udp, "192.168.1.20:5000", "6.6.6.6:3478");
        let other = ev(1234, Proto::Udp, "192.168.1.20:5000", "7.7.7.7:3478");
        for e in [same, other] {
            c.on_socket_event(e, game(), Instant::now());
        }
        assert_eq!(route_of(&c, &same.tuple), Some(Route::Default), "Q's packets stay B's");
        assert!(matches!(route_of(&c, &other.tuple), Some(Route::Redirect { .. })), "other peers are redirected");
        // It expires like any UDP flow.
        c.on_tick(Instant::now() + Duration::from_secs(61));
        assert_eq!(route_of(&c, &b.tuple), None);
    }

    #[test]
    fn a_connect_from_the_target_link_does_not_block_the_sockets_other_peers() {
        // Review R1-4: one socket, also used for a host on the tether's subnet.
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let near = ev(1234, Proto::Udp, "172.20.10.2:5000", "172.20.10.9:3478");
        let far = ev(1234, Proto::Udp, "0.0.0.0:5000", "7.7.7.7:3478");
        for e in [near, far] {
            c.on_socket_event(e, game(), Instant::now());
        }
        let real = FiveTuple { local: "192.168.1.20:5000".parse().unwrap(), ..far.tuple };
        assert!(matches!(route_of(&c, &real), Some(Route::Redirect { .. })));
    }

    #[test]
    fn subnet_broadcasts_stay_on_the_default_link() {
        // Review R1-3: both links on one LAN, so the filter captures it.
        let mut c = core(cfg_game_to_tether(), lan_links(("192.168.10.20", 24), ("192.168.10.30", 24), true));
        let b = ev(1234, Proto::Udp, "192.168.10.20:5000", "192.168.10.255:5000");
        c.on_socket_event(b, game(), Instant::now());
        assert_eq!(route_of(&c, &b.tuple), Some(Route::Default));
        // In a /31 the last address is a host.
        let mut c = core(cfg_game_to_tether(), lan_links(("192.168.10.2", 31), ("192.168.10.30", 24), true));
        let host = ev(1234, Proto::Udp, "192.168.10.2:5000", "192.168.10.3:5000");
        c.on_socket_event(host, game(), Instant::now());
        assert!(matches!(route_of(&c, &host.tuple), Some(Route::Redirect { .. })));
    }

    #[test]
    fn fail_open_text_is_the_promised_one() {
        assert_eq!(
            FAIL_OPEN_TEXT,
            "Routing stopped after an internal error; your connections are back to normal. Details in lancontrol.log."
        );
    }

    #[test]
    fn router_transitions() {
        use RouterAction::*;
        // Not running: start when rules appear.
        assert_eq!(router_action(false, true, false), Start);
        assert_eq!(router_action(false, false, false), Nothing);
        // Rules removed while redirected flows live: keep draining.
        assert_eq!(router_action(true, false, true), Nothing);
        // Drained: stop.
        assert_eq!(router_action(true, false, false), Stop);
        // A drain past DRAIN_MAX is passed as "no redirects": stop.
        let t0 = Instant::now();
        assert!(!drain_expired(None, t0 + DRAIN_MAX));
        assert!(!drain_expired(Some(t0), t0 + DRAIN_MAX - Duration::from_secs(1)));
        assert!(drain_expired(Some(t0), t0 + DRAIN_MAX));
        assert_eq!(router_action(true, false, !drain_expired(Some(t0), t0 + DRAIN_MAX)), Stop);
        // Rules back during draining: keep the router.
        assert_eq!(router_action(true, true, true), Nothing);
        assert_eq!(router_action(true, true, false), Nothing);
    }

    #[test]
    fn routing_state_table() {
        assert_eq!(routing_state(true, true, true), RoutingState::On);
        assert_eq!(routing_state(true, true, false), RoutingState::On, "draining");
        assert_eq!(routing_state(false, true, false), RoutingState::On, "all on the default link already");
        assert_eq!(routing_state(true, false, false), RoutingState::Idle, "draining after the last rule went");
        assert_eq!(routing_state(false, false, false), RoutingState::Idle);
        assert_eq!(routing_state(false, true, true), RoutingState::Stopped);
    }

    #[test]
    fn routing_state_is_sent_at_start_and_then_only_on_change() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let (sock_tx, _sock_rx) = unbounded();
        // A fake router that already tripped (no WinDivert handle opened).
        let router = Router::tripped_for_test(c.shared().clone(), "test");
        let mut routing = Routing { router: Some(router), ..Routing::new(sock_tx) };
        let (ui_tx, ui_rx) = unbounded();
        let send = move |e: UiEvent| {
            let _ = ui_tx.send(e);
        };
        routing.report_state(&c, &Mode::new(), &send);
        assert_eq!(ui_rx.try_recv(), Ok(UiEvent::Routing(RoutingState::On)));
        routing.report_state(&c, &Mode::new(), &send);
        assert!(ui_rx.try_recv().is_err(), "unchanged: not sent again");
        // Fail-open: the error, then the new state.
        assert!(routing.check_health(&mut c, &send));
        routing.report_state(&c, &Mode::new(), &send);
        assert_eq!(ui_rx.try_recv(), Ok(UiEvent::Error(FAIL_OPEN_TEXT.to_string())));
        assert_eq!(ui_rx.try_recv(), Ok(UiEvent::Routing(RoutingState::Stopped)));
        // The last rule goes away.
        c.set_config(Config::default());
        routing.report_state(&c, &Mode::new(), &send);
        assert_eq!(ui_rx.try_recv(), Ok(UiEvent::Routing(RoutingState::Idle)));
        assert!(ui_rx.try_recv().is_err());
    }

    #[test]
    fn has_redirects_follows_table() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        assert!(!c.has_redirects());
        c.on_socket_event(tcp("192.168.1.20:50000"), game(), Instant::now());
        assert!(c.has_redirects());
        let old = c.shared().clone();
        c.reset_flows();
        assert!(!c.has_redirects());
        assert!(!Arc::ptr_eq(&old, c.shared()), "a fresh table, the old one untouched");
        assert!(old.flows.lock().unwrap().has_redirects());
    }

    #[test]
    fn throughput_is_kept_and_forwarded() {
        let mut c = core(Config::default(), vec![wifi()]);
        let tp: HashMap<LinkId, Throughput> =
            [(id("{WIFI}"), Throughput { down_bps: 5, up_bps: 1, max_seen_down_bps: 9, ..Default::default() })].into();
        assert_eq!(c.on_throughput(tp.clone()), UiEvent::Throughput(tp));
    }

    // ---- never blocking on router state (C1) ----

    /// Holds `shared.flows` on another thread (a stuck router thread) until
    /// the returned sender is used or dropped.
    fn hold_flows(shared: &Arc<Shared>) -> (std::sync::mpsc::Sender<()>, JoinHandle<()>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let s = shared.clone();
        let t = thread::spawn(move || {
            let _g = s.flows.lock().unwrap();
            tx.send(()).unwrap();
            let _ = go_rx.recv();
        });
        rx.recv().unwrap();
        (go_tx, t)
    }

    #[test]
    fn failed_filter_update_is_reported_once_and_retried() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        let (sock_tx, _sock_rx) = unbounded();
        // A tripped router refuses every update (no WinDivert handle opened).
        let router = Router::tripped_for_test(c.shared().clone(), "test");
        let mut routing = Routing { router: Some(router), ..Routing::new(sock_tx) };
        let (ui_tx, ui_rx) = unbounded();
        let send = move |e: UiEvent| {
            let _ = ui_tx.send(e);
        };
        routing.update_filters(&mut c, &send);
        assert!(routing.filters_failed);
        assert!(matches!(ui_rx.try_recv(), Ok(UiEvent::Error(t)) if t.starts_with("Couldn't update routing")));
        // The retry fails again: no second banner.
        routing.update_filters(&mut c, &send);
        assert!(ui_rx.try_recv().is_err());
        // Without a router there is nothing to retry.
        routing.router = None;
        routing.update_filters(&mut c, &send);
        assert!(!routing.filters_failed);
    }

    #[test]
    fn fail_open_banner_is_sent_while_a_router_thread_holds_flows() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        c.flows_wait = Duration::from_millis(50);
        let old = c.shared().clone();
        let (release, holder) = hold_flows(&old);
        let (sock_tx, _sock_rx) = unbounded();
        let router = Router::tripped_for_test(old.clone(), "watchdog: divert-out stuck for 1100 ms");
        let mut routing = Routing { router: Some(router), ..Routing::new(sock_tx) };
        let (ui_tx, ui_rx) = unbounded();
        let send = move |e: UiEvent| {
            let _ = ui_tx.send(e);
        };
        let t0 = Instant::now();
        assert!(routing.check_health(&mut c, &send));
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
        assert_eq!(ui_rx.try_recv(), Ok(UiEvent::Error(FAIL_OPEN_TEXT.to_string())));
        assert!(routing.router.is_none());
        assert!(!Arc::ptr_eq(&old, c.shared()), "switched to a fresh flow table");
        // The engine carries on, on the fresh table, without waiting (with a
        // restarted router capturing again).
        c.filters_applied(Instant::now());
        let t0 = Instant::now();
        c.on_tick(Instant::now());
        c.on_socket_event(tcp("192.168.1.20:50000"), game(), Instant::now());
        assert!(c.has_redirects());
        assert_eq!(c.counters().lock_busy, 0);
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
        assert!(!routing.check_health(&mut c, &send), "reported once");
        release.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn phone_data_counts_for_the_program_whose_connection_goes_over_the_phone() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        c.on_socket_event(tcp("192.168.1.20:50000"), game(), Instant::now());
        assert!(c.has_redirects());
        let phone = tether(true).v4.unwrap().to_string();
        let remote = tcp("192.168.1.20:50000").tuple.remote;
        let seen = |pid, local: String, flip: bool| {
            let mut ends = [local.parse().unwrap(), remote];
            if flip {
                ends.reverse();
            }
            Seen { pid, proto: Proto::Tcp, ends }
        };
        let counted = HashMap::from([
            // Redirected to the phone; received and sent.
            (seen(1, "192.168.1.20:50000".into(), false), 10),
            (seen(1, "192.168.1.20:50000".into(), true), 5),
            // Not redirected.
            (seen(1, "192.168.1.20:50001".into(), false), 100),
            // Uses the phone by itself; two processes of one program.
            (seen(2, format!("{phone}:7"), true), 3),
            (seen(3, format!("{phone}:8"), true), 4),
            // Not a connection of this PC; a process that is gone.
            (seen(2, "10.9.9.9:7".into(), true), 1000),
            (seen(4, format!("{phone}:9"), true), 1000),
        ]);
        let apps = c.phone_apps(counted, |pid| match pid {
            1 => game(),
            2 | 3 => Some(r"C:\b\browser.exe".into()),
            _ => None,
        });
        assert_eq!(apps, HashMap::from([(game().unwrap(), 15), (r"C:\b\browser.exe".into(), 7)]));
    }

    #[test]
    fn connections_on_the_wrong_link_are_found() {
        let home = Link { v4_prefix: 24, ..wifi() };
        let mut c = core(cfg_game_to_tether(), vec![home, tether(true)]);
        c.on_socket_event(tcp("192.168.1.20:50000"), game(), Instant::now());
        let conn = |pid, local: &str, remote: &str| Conn { local: local.parse().unwrap(), remote: remote.parse().unwrap(), pid, open: true };
        let redirected = conn(1, "192.168.1.20:50000", "1.1.1.1:443");
        let old = conn(1, "192.168.1.20:50001", "1.1.1.1:443");
        let opening = Conn { open: false, ..conn(1, "192.168.1.20:50002", "1.1.1.1:443") };
        let lan = conn(1, "192.168.1.20:50003", "192.168.1.9:443");
        let browser = conn(2, "192.168.1.20:50004", "1.1.1.1:443");
        let all = [redirected, old, opening, lan, browser];
        let program = |pid| (pid == 1).then(|| GAME.into()).or(Some(r"C:\b\browser.exe".into()));
        let none = HashSet::new();
        assert_eq!(c.misplaced(&all, program, &none), [old]);
        // No rule now: the redirected one goes back.
        c.set_config(Config::default());
        assert_eq!(c.misplaced(&all, program, &none), [redirected]);
        // Paused: the same. A rule whose link is down: nothing can be done.
        let mut paused = cfg_game_to_tether();
        paused.rules[0].paused = true;
        c.set_config(paused);
        assert_eq!(c.misplaced(&all, program, &none), [redirected]);
        let mut down = core(cfg_game_to_tether(), vec![wifi(), tether(false)]);
        assert_eq!(down.misplaced(&all, program, &none), []);
        down.set_config(Config { rules: vec![Rule::new(GAME, Target::Link(id("{GONE}")))], ..Default::default() });
        assert_eq!(down.misplaced(&all, program, &none), []);
    }

    /// As when a cable is plugged in: what programs without a rule have open
    /// on the phone, which was the default until then, goes on there.
    #[test]
    fn connections_without_a_rule_are_not_closed_when_the_default_changes() {
        let mut c = core(cfg_game_to_tether(), vec![main_phone()]);
        c.on_links(vec![wifi(), tether(true)]);
        c.filters_applied(Instant::now());
        let call = Conn { local: "172.20.10.2:50000".parse().unwrap(), remote: "1.1.1.1:443".parse().unwrap(), pid: 2, open: true };
        let other = |_| Some(r"C:\b\browser.exe".into());
        assert_eq!(c.misplaced(&[call], other, &HashSet::new()), []);
    }

    #[test]
    fn a_rule_changed_to_combined_spreads_what_is_running() {
        let home = Link { v4_prefix: 24, ..wifi() };
        let both = Target::Combined { links: vec![id("{WIFI}"), id("{TETHER}")], sticky_by_destination: false };
        let c = core(Config { rules: vec![Rule::new(GAME, both)], ..Default::default() }, vec![home, tether(true)]);
        let conn = |pid, local: &str| Conn { local: local.parse().unwrap(), remote: "1.1.1.1:443".parse().unwrap(), pid, open: true };
        let (download, other) = (conn(1, "192.168.1.20:50001"), conn(2, "192.168.1.20:50002"));
        let program = |pid| (pid == 1).then(|| GAME.into()).or(Some(r"C:\b\browser.exe".into()));
        let all = [download, other];
        assert_eq!(c.misplaced(&all, program, &HashSet::new()), [], "home is one of its connections");
        let changed: HashSet<String> = [Rule::new(GAME, Target::Link(id("{WIFI}"))).key()].into();
        assert_eq!(c.misplaced(&all, program, &changed), [download], "only the program of the changed rule");
        let only_home = core(cfg_game_to_tether(), vec![wifi(), tether(false)]);
        assert_eq!(only_home.misplaced(&all, program, &changed), [], "one usable connection: nothing to spread");
    }

    #[test]
    fn engine_skips_work_while_flows_stay_locked() {
        let mut c = core(cfg_game_to_tether(), vec![wifi(), tether(true)]);
        c.flows_wait = Duration::from_millis(30);
        let shared = c.shared().clone();
        let (release, holder) = hold_flows(&shared);
        let t0 = Instant::now();
        assert_eq!(c.on_socket_event(tcp("192.168.1.20:50000"), game(), Instant::now()), None);
        c.on_tick(Instant::now());
        assert!(c.has_redirects(), "busy table: keep a running router");
        let events = c.on_links(vec![wifi()]);
        assert_eq!(events.last(), Some(&UiEvent::Links(vec![wifi()])));
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        assert_eq!(c.counters().lock_busy, 4);
        release.send(()).unwrap();
        holder.join().unwrap();
        assert!(!c.has_redirects(), "nothing was inserted while busy");
    }

    fn fake_engine(ignore_quit: bool) -> EngineHandle {
        let (cmd_tx, cmd_rx) = unbounded::<Command>();
        let join = thread::spawn(move || {
            if ignore_quit {
                // Wedged (e.g. on a lock): never reads its commands.
                thread::sleep(Duration::from_secs(30));
            }
            while let Ok(c) = cmd_rx.recv() {
                if matches!(c, Command::Quit) {
                    return;
                }
            }
        });
        EngineHandle { cmd_tx, join }
    }

    #[test]
    fn quit_joins_a_responsive_engine() {
        assert!(fake_engine(false).quit_within(Duration::from_secs(5)));
    }

    #[test]
    fn quit_gives_up_on_a_wedged_engine() {
        let t0 = Instant::now();
        assert!(!fake_engine(true).quit_within(Duration::from_millis(100)));
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    }
}
