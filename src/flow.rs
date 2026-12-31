//! Per-connection flow table: remembers whether a connection was redirected
//! and, if so, to which link and address. Pure logic; time is passed in.

use crate::links::LinkId;
use crate::net::{FiveTuple, Proto};
use crate::packet::TcpFlags;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

const UDP_IDLE: Duration = Duration::from_secs(60);
const TCP_IDLE: Duration = Duration::from_secs(2 * 60 * 60);
const TCP_CLOSING: Duration = Duration::from_secs(2);
/// After [`FlowTable::switch`], replies to the address left behind are still
/// the flow's until none came for this long.
const LINGER: Duration = Duration::from_secs(15);
/// How long an expired UDP flow's route is kept for its next packet. Games
/// send to some servers every two minutes only, and Windows tells of a flow
/// just once.
const ASLEEP: Duration = Duration::from_secs(5 * 60);
/// Most routes kept so.
const ASLEEP_MAX: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Default,
    Redirect { link: LinkId, rewritten_local: IpAddr },
}

#[derive(Debug)]
struct Entry {
    route: Route,
    /// The source port the redirect gives it, if not its own.
    port: Option<u16>,
    /// After a switch, until the peer answers at the new address.
    trial: Option<Trial>,
    history: Option<Box<History>>,
    created: Instant,
    last_seen: Instant,
    fin_out: bool,
    fin_in: bool,
    closing_since: Option<Instant>,
}

type InboundKey = (Proto, SocketAddr, SocketAddr);

/// A switched flow whose peer has not answered at the new address yet.
#[derive(Clone, Debug)]
struct Trial {
    /// The last route it was answered on, and its source port there.
    from: Route,
    from_port: Option<u16>,
    /// The first packet sent on the new route.
    sent: Option<Instant>,
    /// The last answer that still came to the old address.
    old_answer: Option<Instant>,
}

/// An address that a switched flow left.
#[derive(Clone, Copy, Debug)]
struct Old {
    flow: FiveTuple,
    /// When a packet last came there.
    seen: Instant,
    left: Instant,
}

/// What was on its way at a switch still arrives. After that the old address
/// is dead, as when a cable is pulled: a game that goes on hearing its server
/// there does not notice that the server no longer hears it, and is dropped
/// after some seconds instead of asking the server to go on.
const CUT_AFTER: Duration = Duration::from_millis(250);

/// Packets of a switched flow, in each second since.
#[derive(Clone, Debug)]
struct History {
    began: Instant,
    sent: [u16; HISTORY],
    answered: [u16; HISTORY],
    old: [u16; HISTORY],
}

const HISTORY: usize = 15;

impl History {
    fn new(began: Instant) -> Box<History> {
        Box::new(History { began, sent: [0; HISTORY], answered: [0; HISTORY], old: [0; HISTORY] })
    }

    fn count(began: Instant, row: &mut [u16; HISTORY], now: Instant) {
        if let Some(n) = row.get_mut(now.saturating_duration_since(began).as_secs() as usize) {
            *n = n.saturating_add(1);
        }
    }

    /// `None` for a flow that was silent.
    fn text(&self) -> Option<String> {
        let some = [&self.sent, &self.answered, &self.old].into_iter().flatten().any(|n| *n > 0);
        some.then(|| format!("sent {:?}, answered {:?}, old address {:?}", self.sent, self.answered, self.old))
    }
}

/// A peer that this long after a switch still answers the old address only
/// does not follow. Games give up after about 10 s.
const TRIAL: Duration = Duration::from_secs(4);

#[derive(Default)]
pub struct FlowTable {
    flows: HashMap<FiveTuple, Entry>,
    inbound: HashMap<InboundKey, FiveTuple>,
    /// Who uses each local address (original, and rewritten for redirects).
    occupied: HashMap<(Proto, SocketAddr), Holders>,
    redirects: usize,
    /// Reply tuples that switched flows had before, and when a packet last
    /// came there: a peer goes on sending to the old address for a while.
    lingering: HashMap<InboundKey, Old>,
    /// Expired UDP flows, and when they did: see [`ASLEEP`].
    asleep: HashMap<FiveTuple, (Route, Option<u16>, Instant)>,
    /// What became of switches, for the log.
    reports: Vec<String>,
    /// A UDP flow was made Default because nobody decided it in time.
    undecided: bool,
    /// How long peers took to answer switched flows at the new address.
    answered: Vec<Duration>,
    /// IPv6 addresses redirected flows use (either end), with counts.
    redirect_v6: HashMap<Ipv6Addr, usize>,
    /// When each flow may next be due to expire, earliest first (review M4:
    /// `expire` looks only at due entries instead of scanning every flow).
    /// Lazy: an entry is re-checked when it comes up (the flow may have been
    /// seen since, removed, or replaced), and every flow has at least one
    /// entry no later than its real expiry.
    due: BinaryHeap<Reverse<(Instant, FiveTuple)>>,
}

/// The flows that use one local `(ip, port)`.
#[derive(Debug, Default)]
struct Holders {
    /// Flows whose own (original) local address it is.
    own: usize,
    /// Redirected flows rewritten to it, counted per original local address.
    /// One entry in practice: [`FlowTable::can_rewrite_to`] lets only flows
    /// of one socket share it.
    rewritten: Vec<(SocketAddr, usize)>,
}

/// Rebuild the expiry heap when it holds this many more entries than twice
/// the flow count (stale entries of removed or re-inserted flows).
const DUE_SLACK: usize = 1024;

fn idle_limit(proto: Proto) -> Duration {
    match proto {
        Proto::Udp => UDP_IDLE,
        Proto::Tcp => TCP_IDLE,
    }
}

impl Entry {
    /// When this flow expires if nothing more is seen.
    fn expires_at(&self, proto: Proto) -> Instant {
        let idle = self.last_seen + idle_limit(proto);
        match self.closing_since {
            Some(c) if proto == Proto::Tcp => idle.min(c + TCP_CLOSING),
            _ => idle,
        }
    }
}

/// Where the peer sees a flow with this route.
fn route_addr(key: &FiveTuple, route: &Route, port: Option<u16>) -> SocketAddr {
    match route {
        Route::Redirect { rewritten_local, .. } => rewritten_addr(key, *rewritten_local, port),
        Route::Default => key.local,
    }
}

fn rewritten_addr(key: &FiveTuple, ip: IpAddr, port: Option<u16>) -> SocketAddr {
    SocketAddr::new(ip, port.unwrap_or(key.local.port()))
}

impl FlowTable {
    pub fn new() -> FlowTable {
        FlowTable::default()
    }

    pub fn insert(&mut self, key: FiveTuple, route: Route, now: Instant) {
        self.insert_as(key, route, None, now);
    }

    fn insert_as(&mut self, key: FiveTuple, route: Route, port: Option<u16>, now: Instant) {
        self.remove(&key);
        self.asleep.remove(&key);
        if route == Route::Default {
            self.lingering.remove(&(key.proto, key.local, key.remote));
        }
        self.occupied.entry((key.proto, key.local)).or_default().own += 1;
        if let Route::Redirect { rewritten_local, .. } = &route {
            let rw = rewritten_addr(&key, *rewritten_local, port);
            let holders = &mut self.occupied.entry((key.proto, rw)).or_default().rewritten;
            match holders.iter_mut().find(|(from, _)| *from == key.local) {
                Some((_, n)) => *n += 1,
                None => holders.push((key.local, 1)),
            }
            // The picker never takes an address that `can_rewrite_to` refuses,
            // so a reply tuple belongs to one flow. Should two ever collide, the
            // older flow goes (review #9): its replies would otherwise be
            // mapped back to the newer one's address.
            if let Some(other) = self.inbound.get(&(key.proto, rw, key.remote)).copied() {
                self.remove(&other);
            }
            self.inbound.insert((key.proto, rw, key.remote), key);
            self.lingering.remove(&(key.proto, rw, key.remote));
            for ip in [key.local.ip(), *rewritten_local] {
                if let IpAddr::V6(a) = ip {
                    *self.redirect_v6.entry(a).or_insert(0) += 1;
                }
            }
            self.redirects += 1;
        }
        let e = Entry { route, port, trial: None, history: None, created: now, last_seen: now, fin_out: false, fin_in: false, closing_since: None };
        self.due.push(Reverse((e.expires_at(key.proto), key)));
        self.flows.insert(key, e);
        if self.due.len() > 2 * self.flows.len() + DUE_SLACK {
            self.rebuild_due();
        }
    }

    /// Gives a running flow another route. What its peer still sends to the
    /// address it had keeps reaching the program. `port`: the source port of
    /// a redirect, if not the flow's own.
    pub fn switch(&mut self, key: FiveTuple, route: Route, port: Option<u16>, now: Instant) {
        let mut trial = None;
        if let Some(e) = self.flows.get_mut(&key) {
            // Not answered since the last switch: that route is no way back.
            trial = e.trial.take().or_else(|| {
                Some(Trial { from: e.route.clone(), from_port: e.port, sent: None, old_answer: None })
            });
            self.reports.extend(e.history.take().and_then(|h| h.text()));
            let old = (key.proto, route_addr(&key, &e.route, e.port), key.remote);
            self.lingering.insert(old, Old { flow: key, seen: now, left: now });
        }
        self.insert_as(key, route, port, now);
        if let Some(e) = self.flows.get_mut(&key) {
            e.trial = trial.map(|t| Trial { sent: None, old_answer: None, ..t });
            e.history = Some(History::new(now));
        }
    }

    /// Switched flows whose peer goes on answering the old address only.
    pub fn failed_trials(&self, now: Instant) -> Vec<FiveTuple> {
        let failed = |t: &Trial| {
            t.sent.is_some_and(|sent| {
                now.saturating_duration_since(sent) >= TRIAL && t.old_answer.is_some_and(|a| a >= sent + TRIAL / 2)
            })
        };
        self.flows.iter().filter(|(_, e)| e.trial.as_ref().is_some_and(failed)).map(|(k, _)| *k).collect()
    }

    /// Puts such a flow back where its peer answers. Returns that route.
    pub fn undo_switch(&mut self, key: FiveTuple, now: Instant) -> Option<Route> {
        let t = self.flows.get_mut(&key)?.trial.take()?;
        if t.from != Route::Default && !self.can_rewrite_to(&key, route_addr(&key, &t.from, t.from_port)) {
            return None;
        }
        self.switch(key, t.from.clone(), t.from_port, now);
        self.flows.get_mut(&key)?.trial = None;
        Some(t.from)
    }

    /// What became of the last switches: packets in each second after, without
    /// addresses. Each is given once, when there is no more to come.
    pub fn take_reports(&mut self, now: Instant) -> Vec<String> {
        let whole = Duration::from_secs(HISTORY as u64);
        for e in self.flows.values_mut() {
            if e.history.as_ref().is_some_and(|h| now.saturating_duration_since(h.began) >= whole) {
                self.reports.extend(e.history.take().and_then(|h| h.text()));
            }
        }
        std::mem::take(&mut self.reports)
    }

    /// Whether this UDP packet came to an address that its flow left and
    /// must not reach the program any more. See [`CUT_AFTER`].
    pub fn cut_off(&mut self, seen: &FiveTuple, now: Instant) -> bool {
        let at = (seen.proto, seen.local, seen.remote);
        if self.inbound.contains_key(&at) {
            return false;
        }
        let Some(old) = self.lingering.get_mut(&at) else { return false };
        if old.flow != *seen && self.flows.contains_key(seen) || now.saturating_duration_since(old.left) < CUT_AFTER {
            return false;
        }
        old.seen = now;
        let flow = old.flow;
        self.old_answer(&flow, seen.local, now);
        true
    }

    fn old_answer(&mut self, flow: &FiveTuple, at: SocketAddr, now: Instant) {
        let Some(e) = self.flows.get_mut(flow) else { return };
        if let Some(h) = &mut e.history {
            History::count(h.began, &mut h.old, now);
        }
        if let Some(t) = &mut e.trial
            && route_addr(flow, &t.from, t.from_port) == at
        {
            t.old_answer = Some(now);
        }
    }

    /// The ports of sockets whose flows left the default link: what still
    /// comes to them there must be captured. Also of flows that were put back
    /// there, for a while: the log says whether they are answered.
    pub fn left_ports(&self) -> Vec<u16> {
        let left = self.lingering.iter().filter(|((_, at, _), old)| *at == old.flow.local).map(|((_, at, _), _)| at.port());
        let back = self.flows.iter().filter(|(_, e)| e.route == Route::Default && e.history.is_some()).map(|(k, _)| k.local.port());
        let mut ports: Vec<u16> = left.chain(back).collect();
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    /// How long peers took to answer at the new address, since the last call.
    pub fn take_answered(&mut self) -> Vec<Duration> {
        std::mem::take(&mut self.answered)
    }

    /// The source port that flows of the socket `local` were given at `ip`,
    /// if `flow` can have it too: not one its peer knows already.
    pub fn sibling_port(&self, flow: &FiveTuple, ip: IpAddr) -> Option<u16> {
        self.flows
            .iter()
            .filter(|(k, e)| {
                k.proto == flow.proto
                    && k.local == flow.local
                    && matches!(&e.route, Route::Redirect { rewritten_local, .. } if *rewritten_local == ip)
            })
            .filter_map(|(_, e)| e.port)
            .find(|p| {
                let at = SocketAddr::new(ip, *p);
                self.can_rewrite_to(flow, at) && !self.lingering.contains_key(&(flow.proto, at, flow.remote))
            })
    }

    /// The sockets' ports of the UDP flows that stay at their own address,
    /// but with another source port: they need the router even when there is
    /// no other connection.
    pub fn held_ports(&self) -> Vec<u16> {
        let own = |(k, e): (&FiveTuple, &Entry)| {
            let at_home = matches!(&e.route, Route::Redirect { rewritten_local, .. } if *rewritten_local == k.local.ip());
            (k.proto == Proto::Udp && at_home && e.port.is_some()).then_some(k.local.port())
        };
        let mut ports: Vec<u16> = self.flows.iter().filter_map(own).collect();
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    /// Forgets a flow whose program sends from another address now.
    pub fn forget(&mut self, key: &FiveTuple) {
        self.remove(key);
        self.lingering.retain(|_, old| old.flow != *key);
    }

    /// Brings an expired UDP flow back as it was. Returns whether it did.
    pub fn wake(&mut self, key: &FiveTuple, now: Instant) -> bool {
        let Some((route, port, since)) = self.asleep.remove(key) else { return false };
        let fits = route == Route::Default || self.can_rewrite_to(key, route_addr(key, &route, port));
        if !fits || now.saturating_duration_since(since) >= ASLEEP {
            return false;
        }
        self.insert_as(*key, route, port, now);
        true
    }

    /// When rules or links changed: what was decided may be wrong now.
    pub fn forget_asleep(&mut self) {
        self.asleep.clear();
    }

    /// The source port a redirected flow gets, if not its own.
    pub fn port(&self, key: &FiveTuple) -> Option<u16> {
        self.flows.get(key)?.port
    }

    /// Whether replies to `at` may still come for some flow that left it.
    pub fn is_lingering(&self, at: SocketAddr) -> bool {
        self.lingering.keys().any(|(_, old, _)| *old == at)
    }

    /// Makes a flow Default that nobody decided in time.
    pub fn insert_undecided(&mut self, key: FiveTuple, now: Instant) {
        self.insert(key, Route::Default, now);
        self.undecided |= key.proto == Proto::Udp;
    }

    /// Whether there were undecided UDP flows since the last call.
    pub fn take_undecided(&mut self) -> bool {
        std::mem::take(&mut self.undecided)
    }

    fn rebuild_due(&mut self) {
        self.due = self.flows.iter().map(|(k, e)| Reverse((e.expires_at(k.proto), *k))).collect();
    }

    pub fn lookup_outbound(&mut self, key: &FiveTuple, now: Instant) -> Option<&Route> {
        let e = self.flows.get_mut(key)?;
        e.last_seen = now;
        if let Some(t) = &mut e.trial {
            t.sent.get_or_insert(now);
        }
        if let Some(h) = &mut e.history {
            History::count(h.began, &mut h.sent, now);
        }
        Some(&e.route)
    }

    /// Like [`lookup_outbound`](Self::lookup_outbound), without counting as
    /// traffic of the flow.
    pub fn route(&self, key: &FiveTuple) -> Option<&Route> {
        self.flows.get(key).map(|e| &e.route)
    }

    /// All UDP flows and their routes.
    pub fn udp_flows(&self) -> Vec<(FiveTuple, Route)> {
        self.flows.iter().filter(|(k, _)| k.proto == Proto::Udp).map(|(k, e)| (*k, e.route.clone())).collect()
    }

    /// `seen.local` is the rewritten address; returns the original key.
    pub fn lookup_inbound(&mut self, seen: &FiveTuple, now: Instant) -> Option<FiveTuple> {
        let at = (seen.proto, seen.local, seen.remote);
        let mut new = false;
        let orig = match self.inbound.get(&at) {
            Some(orig) => {
                new = true;
                *orig
            }
            // A socket of its own at that address comes first.
            None => {
                let old = self.lingering.get_mut(&at)?;
                if old.flow != *seen && self.flows.contains_key(seen) {
                    return None;
                }
                old.seen = now;
                old.flow
            }
        };
        if let Some(e) = self.flows.get_mut(&orig) {
            e.last_seen = now;
            if new {
                self.answered.extend(e.trial.take().map(|t| now.saturating_duration_since(t.sent.unwrap_or(now))));
                if let Some(h) = &mut e.history {
                    History::count(h.began, &mut h.answered, now);
                }
            }
        }
        if !new {
            self.old_answer(&orig, seen.local, now);
        }
        Some(orig)
    }

    /// True if the local address is in use: by any flow's original local
    /// address, or as a redirected flow's rewritten `(ip, port)`.
    #[cfg(test)]
    pub fn is_taken(&self, proto: Proto, local: SocketAddr) -> bool {
        self.occupied.contains_key(&(proto, local))
    }

    /// Whether `flow` may be redirected with `rewritten` as its source.
    ///
    /// TCP: if no other flow uses that address. UDP: replies are told apart
    /// by the remote, so only what would confuse them is refused:
    /// - a flow between that address and the same remote, redirected or a
    ///   real socket's own (its packets would go to the wrong program);
    /// - a redirect to that address from another socket (another original
    ///   local address).
    ///
    /// So a program that talks to many peers from one socket (QUIC,
    /// torrents, games) is redirected for all of them.
    /// Constant time: it runs for every new flow of a ruled program, and a
    /// torrent client has thousands of peers on one port.
    pub fn can_rewrite_to(&self, flow: &FiveTuple, rewritten: SocketAddr) -> bool {
        let Some(h) = self.occupied.get(&(flow.proto, rewritten)) else { return true };
        flow.proto == Proto::Udp
            && h.rewritten.iter().all(|(from, _)| *from == flow.local)
            && !self.inbound.contains_key(&(flow.proto, rewritten, flow.remote))
            && !self.flows.contains_key(&FiveTuple { local: rewritten, ..*flow })
    }

    /// An inbound UDP packet that is no redirected flow's reply: keeps the
    /// entry of the socket it is for, if there is one, from expiring. (Its
    /// outbound packets are never captured.)
    pub fn touch_own(&mut self, seen: &FiveTuple, now: Instant) {
        if seen.proto == Proto::Udp
            && let Some(e) = self.flows.get_mut(seen)
        {
            e.last_seen = now;
            if let Some(h) = &mut e.history {
                History::count(h.began, &mut h.answered, now);
            }
        }
    }

    /// `key` is the original key; `outbound` is the packet's direction.
    pub fn observe_tcp(&mut self, key: &FiveTuple, flags: TcpFlags, outbound: bool, now: Instant) {
        if key.proto != Proto::Tcp {
            return;
        }
        if flags.rst {
            self.remove(key);
            return;
        }
        let Some(e) = self.flows.get_mut(key) else { return };
        e.last_seen = now;
        if flags.fin {
            if outbound {
                e.fin_out = true;
            } else {
                e.fin_in = true;
            }
            // Default flows' inbound packets are never captured, so their
            // outbound FIN alone starts the close.
            let closed = (e.fin_out && e.fin_in) || (e.route == Route::Default && e.fin_out);
            if closed && e.closing_since.is_none() {
                e.closing_since = Some(now);
                // Due sooner than its idle entry says.
                self.due.push(Reverse((now + TCP_CLOSING, *key)));
            }
        }
    }

    /// Removes flows idle too long (UDP 60 s, TCP 2 h) and TCP flows closed
    /// 2 s ago. Looks only at flows that may be due.
    pub fn expire(&mut self, now: Instant) -> usize {
        self.lingering.retain(|_, old| now.saturating_duration_since(old.seen) < LINGER);
        self.asleep.retain(|_, (_, _, since)| now.saturating_duration_since(*since) < ASLEEP);
        let mut n = 0;
        while let Some(Reverse((at, k))) = self.due.peek().copied() {
            if at > now {
                break;
            }
            self.due.pop();
            let Some(e) = self.flows.get(&k) else { continue }; // removed already
            let real = e.expires_at(k.proto);
            if real <= now {
                if k.proto == Proto::Udp && self.asleep.len() < ASLEEP_MAX {
                    self.asleep.insert(k, (e.route.clone(), e.port, now));
                }
                self.remove(&k);
                n += 1;
            } else if real > at {
                // Seen since (or re-inserted): check again when it may be due.
                self.due.push(Reverse((real, k)));
            }
            // real in (now, at]: cannot happen (expiry only moves later),
            // except for a duplicate entry; another one covers it.
        }
        n
    }

    /// No switch is undone to a route that is gone.
    fn end_trials(&mut self, gone: impl Fn(&LinkId, IpAddr) -> bool) {
        for e in self.flows.values_mut() {
            if e.trial.as_ref().is_some_and(|t| matches!(&t.from, Route::Redirect { link, rewritten_local } if gone(link, *rewritten_local))) {
                e.trial = None;
            }
        }
    }

    pub fn retire_link(&mut self, link: &LinkId) -> usize {
        self.end_trials(|l, _| l == link);
        let dead: Vec<FiveTuple> = self
            .flows
            .iter()
            .filter(|(_, e)| matches!(&e.route, Route::Redirect { link: l, .. } if l == link))
            .map(|(k, _)| *k)
            .collect();
        for k in &dead {
            self.remove(k);
        }
        dead.len()
    }

    /// Removes redirects whose rewritten local is `addr`, and any flow whose
    /// original local IP is `addr`.
    pub fn retire_address(&mut self, addr: IpAddr) -> usize {
        self.end_trials(|_, a| a == addr);
        self.lingering.retain(|(_, at, _), old| at.ip() != addr && old.flow.local.ip() != addr);
        let dead: Vec<FiveTuple> = self
            .flows
            .iter()
            .filter(|(k, e)| {
                k.local.ip() == addr
                    || matches!(&e.route, Route::Redirect { rewritten_local, .. } if *rewritten_local == addr)
            })
            .map(|(k, _)| *k)
            .collect();
        for k in &dead {
            self.remove(k);
        }
        dead.len()
    }

    /// Removes redirects to any remote address `gone` accepts.
    pub fn retire_remotes(&mut self, gone: &dyn Fn(IpAddr) -> bool) -> usize {
        let dead: Vec<FiveTuple> = self
            .flows
            .iter()
            .filter(|(k, e)| e.route != Route::Default && gone(k.remote.ip()))
            .map(|(k, _)| *k)
            .collect();
        for k in &dead {
            self.remove(k);
        }
        dead.len()
    }

    /// Removes a `Route::Default` TCP entry that cannot belong to a new
    /// connection on the same tuple: it is closing, or older than 2 s (past
    /// any SYN retransmit of its own start). Returns true if removed.
    pub fn take_stale_default(&mut self, key: &FiveTuple, now: Instant) -> bool {
        let stale = self.flows.get(key).is_some_and(|e| {
            e.route == Route::Default
                && (e.closing_since.is_some() || now.saturating_duration_since(e.created) >= TCP_CLOSING)
        });
        if stale {
            self.remove(key);
        }
        stale
    }

    /// Removes a `Route::Default` entry created before `t`: when `t` is a new
    /// connection's connect time, that entry belongs to an earlier connection
    /// on the same tuple (every entry of this connection is made after its
    /// connect, from its packets). Returns true if removed.
    pub fn take_default_created_before(&mut self, key: &FiveTuple, t: Instant) -> bool {
        let old = self.flows.get(key).is_some_and(|e| e.route == Route::Default && e.created < t);
        if old {
            self.remove(key);
        }
        old
    }

    /// IPv6 addresses live redirected flows use: their original local
    /// address (on the default link) and the rewritten one.
    pub fn redirect_v6_addrs(&self) -> HashSet<Ipv6Addr> {
        self.redirect_v6.keys().copied().collect()
    }

    /// Those of TCP can stay open for hours without a packet.
    pub fn has_udp_redirects(&self) -> bool {
        self.flows.iter().any(|(k, e)| k.proto == Proto::Udp && e.route != Route::Default)
    }

    /// Also while replies may still come for a redirect that is gone.
    pub fn has_redirects(&self) -> bool {
        self.redirects > 0 || !self.lingering.is_empty()
    }

    /// Undoes one holder of `addr`: an original one, or the one rewritten
    /// from `from`.
    fn release_addr(&mut self, proto: Proto, addr: SocketAddr, from: Option<SocketAddr>) {
        let Some(h) = self.occupied.get_mut(&(proto, addr)) else { return };
        match from {
            None => h.own -= 1,
            Some(from) => {
                if let Some(i) = h.rewritten.iter().position(|(a, _)| *a == from) {
                    h.rewritten[i].1 -= 1;
                    if h.rewritten[i].1 == 0 {
                        h.rewritten.swap_remove(i);
                    }
                }
            }
        }
        if h.own == 0 && h.rewritten.is_empty() {
            self.occupied.remove(&(proto, addr));
        }
    }

    fn remove(&mut self, key: &FiveTuple) {
        let Some(e) = self.flows.remove(key) else { return };
        self.release_addr(key.proto, key.local, None);
        if let Route::Redirect { rewritten_local, .. } = e.route {
            let rw = rewritten_addr(key, rewritten_local, e.port);
            self.release_addr(key.proto, rw, Some(key.local));
            if self.inbound.get(&(key.proto, rw, key.remote)) == Some(key) {
                self.inbound.remove(&(key.proto, rw, key.remote));
            }
            for ip in [key.local.ip(), rewritten_local] {
                if let IpAddr::V6(a) = ip
                    && let Some(n) = self.redirect_v6.get_mut(&a)
                {
                    *n -= 1;
                    if *n == 0 {
                        self.redirect_v6.remove(&a);
                    }
                }
            }
            self.redirects -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_to_the_old_address_reach_a_switched_flow_while_they_come() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let key = ft(Proto::Udp, "192.168.1.20:27015", "155.133.1.1:27020");
        let old = ft(Proto::Udp, "172.20.10.2:27015", "155.133.1.1:27020");
        let mut t = FlowTable::new();
        t.insert(key, redirect(tether(), "172.20.10.2"), t0);
        t.switch(key, Route::Default, None, t0);
        assert_eq!(t.route(&key), Some(&Route::Default));
        for n in 0..5 {
            t.expire(t0 + s(10 * n));
            assert_eq!(t.lookup_inbound(&old, t0 + s(10 * n)), Some(key), "after {} s", 10 * n);
        }
        assert!(t.has_redirects(), "keeps the router");
        t.expire(t0 + s(40) + LINGER);
        assert_eq!(t.lookup_inbound(&old, t0 + s(56)), None);
        assert!(!t.has_redirects());

        // To a third connection, and back: one entry each.
        t.insert(key, redirect(tether(), "172.20.10.2"), t0);
        t.switch(key, redirect(eth(), "10.0.0.7"), None, t0);
        let other = FiveTuple { local: sa("10.0.0.7:27015"), ..old };
        assert_eq!((t.lookup_inbound(&old, t0), t.lookup_inbound(&other, t0)), (Some(key), Some(key)));
        t.switch(key, redirect(tether(), "172.20.10.2"), None, t0);
        assert_eq!((t.lookup_inbound(&old, t0), t.lookup_inbound(&other, t0)), (Some(key), Some(key)));
        // A socket at that address gets its own.
        t.insert(other, Route::Default, t0);
        assert_eq!(t.lookup_inbound(&other, t0), None);
        t.retire_address("10.0.0.7".parse().unwrap());
        assert_eq!(t.lookup_inbound(&other, t0), None);
        assert_eq!(t.lookup_inbound(&old, t0), Some(key));
    }

    #[test]
    fn undecided_udp_flows_are_told_of_once() {
        let mut t = FlowTable::new();
        t.insert_undecided(ft(Proto::Tcp, "192.168.1.20:5000", "1.1.1.1:443"), Instant::now());
        assert!(!t.take_undecided());
        t.insert_undecided(ft(Proto::Udp, "192.168.1.20:5000", "1.1.1.1:443"), Instant::now());
        assert!(t.take_undecided() && !t.take_undecided());
    }

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }
    fn ft(proto: Proto, local: &str, remote: &str) -> FiveTuple {
        FiveTuple { proto, local: sa(local), remote: sa(remote) }
    }
    fn tether() -> LinkId {
        LinkId("{tether}".into())
    }
    fn eth() -> LinkId {
        LinkId("{eth}".into())
    }
    fn redirect(link: LinkId, ip: &str) -> Route {
        Route::Redirect { link, rewritten_local: ip.parse().unwrap() }
    }
    fn fin() -> TcpFlags {
        TcpFlags { fin: true, ..Default::default() }
    }

    #[test]
    fn inbound_lookup_maps_back_to_original() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, redirect(tether(), "172.20.10.2"), t0);
        let seen = ft(Proto::Tcp, "172.20.10.2:50000", "1.1.1.1:443");
        assert_eq!(t.lookup_inbound(&seen, t0), Some(key));
        assert!(matches!(t.lookup_outbound(&key, t0), Some(Route::Redirect { .. })));
    }

    #[test]
    fn udp_expires_after_60s_idle() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        t.insert(ft(Proto::Udp, "192.168.1.5:5000", "8.8.8.8:53"), Route::Default, t0);
        assert_eq!(t.expire(t0 + Duration::from_secs(59)), 0);
        assert_eq!(t.expire(t0 + Duration::from_secs(61)), 1);
    }

    #[test]
    fn touch_extends_udp_lifetime() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Udp, "192.168.1.5:5000", "8.8.8.8:53");
        t.insert(key, Route::Default, t0);
        t.lookup_outbound(&key, t0 + Duration::from_secs(50));
        assert_eq!(t.expire(t0 + Duration::from_secs(100)), 0);
        assert_eq!(t.expire(t0 + Duration::from_secs(111)), 1);
    }

    #[test]
    fn tcp_idle_timeout_is_2h() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        t.insert(ft(Proto::Tcp, "192.168.1.5:5000", "8.8.8.8:80"), Route::Default, t0);
        assert_eq!(t.expire(t0 + Duration::from_secs(7199)), 0);
        assert_eq!(t.expire(t0 + Duration::from_secs(7201)), 1);
    }

    #[test]
    fn tcp_rst_removes_immediately() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, redirect(tether(), "172.20.10.2"), t0);
        t.observe_tcp(&key, TcpFlags { rst: true, ..Default::default() }, false, t0);
        assert!(t.lookup_outbound(&key, t0).is_none());
        assert!(!t.has_redirects());
        assert!(!t.is_taken(Proto::Tcp, sa("172.20.10.2:50000")));
        let seen = ft(Proto::Tcp, "172.20.10.2:50000", "1.1.1.1:443");
        assert!(t.lookup_inbound(&seen, t0).is_none());
    }

    #[test]
    fn tcp_fin_both_ways_removed_after_2s() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, redirect(tether(), "172.20.10.2"), t0);
        t.observe_tcp(&key, fin(), true, t0);
        assert_eq!(t.expire(t0 + Duration::from_secs(5)), 0, "one FIN is not a close");
        t.observe_tcp(&key, fin(), false, t0 + Duration::from_secs(10));
        assert_eq!(t.expire(t0 + Duration::from_millis(11_900)), 0);
        assert_eq!(t.expire(t0 + Duration::from_millis(12_100)), 1);
    }

    // ---- lazy expiry (review M4) ----

    #[test]
    fn expiry_looks_only_at_due_flows_and_matches_a_full_scan() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let s = Duration::from_secs;
        let busy = ft(Proto::Udp, "192.168.1.5:5000", "8.8.8.8:53");
        let quiet = ft(Proto::Udp, "192.168.1.5:5001", "8.8.8.8:53");
        let tcp = ft(Proto::Tcp, "192.168.1.5:5002", "8.8.8.8:443");
        t.insert(busy, Route::Default, t0);
        t.insert(quiet, Route::Default, t0);
        t.insert(tcp, Route::Default, t0);
        // `busy` is seen every 30 s for 5 minutes: never expires meanwhile.
        for n in 1..=10 {
            t.lookup_outbound(&busy, t0 + s(30 * n));
            let gone = t.expire(t0 + s(30 * n));
            assert_eq!(gone, usize::from(n == 2), "at {} s", 30 * n);
        }
        assert!(t.lookup_outbound(&quiet, t0 + s(300)).is_none(), "quiet one went at 60 s");
        assert!(t.lookup_outbound(&busy, t0 + s(300)).is_some());
        // The busy one's stale entries were re-queued, not piled up.
        assert!(t.due.len() <= 2 * t.flows.len() + 2, "{} entries for {} flows", t.due.len(), t.flows.len());
        assert_eq!(t.expire(t0 + s(361)), 1, "busy idle for 61 s");
        assert_eq!(t.expire(t0 + s(7201)), 1, "tcp idle 2 h");
        assert!(t.flows.is_empty());
        assert!(t.due.is_empty(), "nothing left to look at");
    }

    #[test]
    fn a_closing_flow_is_due_at_its_close_time_not_its_idle_time() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, Route::Default, t0);
        t.observe_tcp(&key, fin(), true, t0 + Duration::from_secs(100));
        // Still found while closing (a late retransmit keeps its route).
        assert_eq!(t.lookup_outbound(&key, t0 + Duration::from_secs(101)), Some(&Route::Default));
        assert_eq!(t.expire(t0 + Duration::from_secs(101)), 0);
        assert_eq!(t.expire(t0 + Duration::from_secs(102)), 1);
    }

    #[test]
    fn a_reinserted_flow_keeps_its_own_lifetime() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Udp, "192.168.1.5:5000", "8.8.8.8:53");
        t.insert(key, Route::Default, t0);
        t.insert(key, redirect(tether(), "172.20.10.2"), t0 + Duration::from_secs(50));
        // The first insert's entry comes due at 60 s; the flow is newer.
        assert_eq!(t.expire(t0 + Duration::from_secs(61)), 0);
        assert!(t.has_redirects());
        assert_eq!(t.expire(t0 + Duration::from_secs(111)), 1);
        assert!(!t.has_redirects());
    }

    #[test]
    fn the_expiry_heap_is_compacted() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Udp, "192.168.1.5:5000", "8.8.8.8:53");
        for _ in 0..10_000 {
            t.insert(key, Route::Default, t0);
        }
        assert!(t.due.len() <= 2 + DUE_SLACK + 1, "{}", t.due.len());
        assert_eq!(t.expire(t0 + Duration::from_secs(61)), 1);
    }

    // ---- test gaps (review #10) and #9 ----

    #[test]
    fn tcp_fin_in_either_order_and_repeated_fins_close_once() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, redirect(tether(), "172.20.10.2"), t0);
        // Server closes first.
        t.observe_tcp(&key, fin(), false, t0);
        t.observe_tcp(&key, fin(), false, t0 + Duration::from_secs(1)); // retransmitted FIN
        assert_eq!(t.expire(t0 + Duration::from_secs(5)), 0, "inbound FIN alone is not a close");
        t.observe_tcp(&key, fin(), true, t0 + Duration::from_secs(10));
        // A repeated FIN does not restart the 2 s close timer.
        t.observe_tcp(&key, fin(), true, t0 + Duration::from_millis(11_500));
        assert_eq!(t.expire(t0 + Duration::from_millis(11_900)), 0);
        assert_eq!(t.expire(t0 + Duration::from_millis(12_000)), 1);
    }

    #[test]
    fn outbound_rst_on_a_redirect_removes_it_and_its_reply_mapping() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, redirect(tether(), "172.20.10.2"), t0);
        t.observe_tcp(&key, TcpFlags { rst: true, ..Default::default() }, true, t0);
        assert!(t.lookup_outbound(&key, t0).is_none());
        assert!(t.lookup_inbound(&ft(Proto::Tcp, "172.20.10.2:50000", "1.1.1.1:443"), t0).is_none());
        assert!(!t.is_taken(Proto::Tcp, sa("192.168.1.5:50000")));
    }

    #[test]
    fn reinserting_on_another_address_drops_the_stale_reply_mapping() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Udp, "192.168.1.5:5000", "1.1.1.1:443");
        t.insert(key, redirect(tether(), "172.20.10.2"), t0);
        t.insert(key, redirect(eth(), "10.0.0.7"), t0);
        assert!(t.lookup_inbound(&ft(Proto::Udp, "172.20.10.2:5000", "1.1.1.1:443"), t0).is_none());
        assert_eq!(t.lookup_inbound(&ft(Proto::Udp, "10.0.0.7:5000", "1.1.1.1:443"), t0), Some(key));
    }

    #[test]
    fn colliding_reply_tuples_never_map_to_two_flows() {
        // Review #9: two original flows rewritten to the same (ip, port) and
        // remote. The picker prevents it; the table still stays consistent.
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let a = ft(Proto::Udp, "192.168.1.5:5000", "1.1.1.1:443");
        let b = ft(Proto::Udp, "192.168.1.6:5000", "1.1.1.1:443");
        t.insert(a, redirect(tether(), "172.20.10.2"), t0);
        t.insert(b, redirect(tether(), "172.20.10.2"), t0);
        let seen = ft(Proto::Udp, "172.20.10.2:5000", "1.1.1.1:443");
        assert_eq!(t.lookup_inbound(&seen, t0), Some(b));
        assert!(t.lookup_outbound(&a, t0).is_none(), "the older flow went");
        assert_eq!(t.redirects, 1);
        t.insert(b, Route::Default, t0);
        assert!(t.lookup_inbound(&seen, t0).is_none());
        assert!(!t.is_taken(Proto::Udp, sa("172.20.10.2:5000")));
    }

    #[test]
    fn redirect_v6_addrs_follow_live_redirects() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let a = ft(Proto::Tcp, "[2001:db8::20]:50000", "[2606:4700::1111]:443");
        let b = ft(Proto::Tcp, "[2001:db8::20]:50001", "[2606:4700::1111]:443");
        t.insert(a, redirect(tether(), "2a00:1::cccc"), t0);
        t.insert(b, redirect(tether(), "2a00:1::2"), t0);
        t.insert(ft(Proto::Tcp, "192.168.1.5:1", "1.1.1.1:443"), redirect(tether(), "172.20.10.2"), t0);
        let want = |v: &[&str]| v.iter().map(|s| s.parse().unwrap()).collect::<HashSet<Ipv6Addr>>();
        assert_eq!(t.redirect_v6_addrs(), want(&["2001:db8::20", "2a00:1::cccc", "2a00:1::2"]));
        t.observe_tcp(&b, TcpFlags { rst: true, ..Default::default() }, true, t0);
        assert_eq!(t.redirect_v6_addrs(), want(&["2001:db8::20", "2a00:1::cccc"]));
        t.insert(a, Route::Default, t0);
        assert!(t.redirect_v6_addrs().is_empty());
    }

    #[test]
    fn retire_link_removes_its_flows() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let a = ft(Proto::Tcp, "192.168.1.5:50001", "1.1.1.1:443");
        let b = ft(Proto::Udp, "192.168.1.5:50002", "1.1.1.1:443");
        let c = ft(Proto::Tcp, "192.168.1.5:50003", "1.1.1.1:443");
        t.insert(a, redirect(tether(), "172.20.10.2"), t0);
        t.insert(b, redirect(tether(), "172.20.10.2"), t0);
        t.insert(c, redirect(eth(), "10.0.0.7"), t0);
        assert_eq!(t.retire_link(&tether()), 2);
        assert!(t.lookup_outbound(&a, t0).is_none());
        assert!(t.lookup_outbound(&c, t0).is_some());
        assert!(!t.is_taken(Proto::Tcp, sa("172.20.10.2:50001")));
        assert!(t.is_taken(Proto::Tcp, sa("10.0.0.7:50003")));
        assert!(t.has_redirects());
    }

    #[test]
    fn retire_address_removes_redirects_and_original_local_flows() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let redir = ft(Proto::Tcp, "192.168.1.5:50001", "1.1.1.1:443");
        let on_addr = ft(Proto::Tcp, "172.20.10.2:50002", "1.1.1.1:443");
        let other = ft(Proto::Tcp, "192.168.1.5:50003", "1.1.1.1:443");
        t.insert(redir, redirect(tether(), "172.20.10.2"), t0);
        t.insert(on_addr, Route::Default, t0);
        t.insert(other, Route::Default, t0);
        assert_eq!(t.retire_address("172.20.10.2".parse().unwrap()), 2);
        assert!(t.lookup_outbound(&other, t0).is_some());
        assert!(!t.is_taken(Proto::Tcp, sa("172.20.10.2:50001")));
        assert!(!t.is_taken(Proto::Tcp, sa("172.20.10.2:50002")));
    }

    #[test]
    fn is_taken_detects_port_in_use() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        t.insert(
            ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443"),
            redirect(tether(), "172.20.10.2"),
            t0,
        );
        assert!(t.is_taken(Proto::Tcp, sa("172.20.10.2:50000")));
        assert!(!t.is_taken(Proto::Udp, sa("172.20.10.2:50000")));
        assert!(!t.is_taken(Proto::Tcp, sa("172.20.10.2:50001")));
    }

    #[test]
    fn is_taken_detects_real_socket_on_link() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        t.insert(ft(Proto::Tcp, "172.20.10.2:50000", "1.1.1.1:443"), Route::Default, t0);
        assert!(t.is_taken(Proto::Tcp, sa("172.20.10.2:50000")));
        assert!(!t.is_taken(Proto::Udp, sa("172.20.10.2:50000")));
    }

    // ---- one UDP socket, many peers ----

    #[test]
    fn udp_peers_of_one_socket_share_the_rewritten_address_and_replies_map_back() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let rw = sa("172.20.10.2:27015");
        // As many as a torrent client may have; each insert and check is O(1).
        let peers: Vec<FiveTuple> = (0..5000u32)
            .map(|n| ft(Proto::Udp, "192.168.1.5:27015", &format!("9.9.{}.{}:{}", n / 250, n % 250, 1000 + n)))
            .collect();
        for k in &peers {
            assert!(t.can_rewrite_to(k, rw), "{k:?}");
            t.insert(*k, redirect(tether(), "172.20.10.2"), t0);
            assert!(!t.can_rewrite_to(k, rw), "the same peer only once");
        }
        assert_eq!(t.occupied[&(Proto::Udp, rw)].rewritten.len(), 1);
        for k in &peers {
            let reply = FiveTuple { local: rw, ..*k };
            assert_eq!(t.lookup_inbound(&reply, t0), Some(*k));
        }
        t.retire_link(&tether());
        assert!(!t.is_taken(Proto::Udp, rw));
        assert!(t.occupied.is_empty());
    }

    #[test]
    fn only_udp_flows_of_the_same_socket_share() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let rw = sa("172.20.10.2:5000");
        t.insert(ft(Proto::Udp, "192.168.1.5:5000", "1.1.1.1:443"), redirect(tether(), "172.20.10.2"), t0);
        assert!(t.can_rewrite_to(&ft(Proto::Udp, "192.168.1.5:5000", "2.2.2.2:443"), rw));
        // Another socket with the same port, on another local address.
        assert!(!t.can_rewrite_to(&ft(Proto::Udp, "192.168.1.6:5000", "2.2.2.2:443"), rw));
        // A socket that really has that address keeps its own peer only.
        t.insert(ft(Proto::Udp, "172.20.10.2:5000", "3.3.3.3:443"), Route::Default, t0);
        assert!(!t.can_rewrite_to(&ft(Proto::Udp, "192.168.1.5:5000", "3.3.3.3:443"), rw));
        assert!(t.can_rewrite_to(&ft(Proto::Udp, "192.168.1.5:5000", "3.3.3.3:444"), rw));
        assert!(t.can_rewrite_to(&ft(Proto::Udp, "192.168.1.5:5000", "2.2.2.2:443"), rw));
        // TCP never shares.
        t.insert(ft(Proto::Tcp, "192.168.1.5:5000", "1.1.1.1:443"), redirect(tether(), "172.20.10.2"), t0);
        assert!(!t.can_rewrite_to(&ft(Proto::Tcp, "192.168.1.5:5000", "2.2.2.2:443"), rw));
    }

    #[test]
    fn expiry_of_one_udp_peer_leaves_the_others_working() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let mut t = FlowTable::new();
        let rw = sa("172.20.10.2:5000");
        let a = ft(Proto::Udp, "192.168.1.5:5000", "1.1.1.1:443");
        let b = ft(Proto::Udp, "192.168.1.5:5000", "2.2.2.2:443");
        t.insert(a, redirect(tether(), "172.20.10.2"), t0);
        t.insert(b, redirect(tether(), "172.20.10.2"), t0);
        t.lookup_outbound(&b, t0 + s(50));
        assert_eq!(t.expire(t0 + s(61)), 1);
        let reply = |k: FiveTuple| FiveTuple { local: rw, ..k };
        assert_eq!(t.lookup_inbound(&reply(a), t0 + s(61)), None);
        assert_eq!(t.lookup_inbound(&reply(b), t0 + s(61)), Some(b));
        assert!(t.can_rewrite_to(&a, rw), "the peer that went can come back");
        assert!(!t.can_rewrite_to(&ft(Proto::Udp, "192.168.1.6:5000", "1.1.1.1:443"), rw), "still b's");
        assert_eq!(t.expire(t0 + s(200)), 1);
        assert!(t.can_rewrite_to(&ft(Proto::Udp, "192.168.1.6:5000", "1.1.1.1:443"), rw));
    }

    #[test]
    fn default_routes_are_not_in_inbound_index() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, Route::Default, t0);
        assert!(t.lookup_inbound(&key, t0).is_none());
        assert!(!t.has_redirects());
    }

    #[test]
    fn reinsert_keeps_indexes_consistent() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, redirect(tether(), "172.20.10.2"), t0);
        t.insert(key, redirect(eth(), "10.0.0.7"), t0);
        assert!(!t.is_taken(Proto::Tcp, sa("172.20.10.2:50000")));
        assert!(t.is_taken(Proto::Tcp, sa("10.0.0.7:50000")));
        assert_eq!(t.retire_link(&tether()), 0);
        t.insert(key, Route::Default, t0);
        assert!(!t.has_redirects());
        assert!(!t.is_taken(Proto::Tcp, sa("10.0.0.7:50000")));
        assert!(t.is_taken(Proto::Tcp, sa("192.168.1.5:50000")));
    }

    #[test]
    fn default_tcp_outbound_fin_alone_closes_after_2s() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, Route::Default, t0);
        t.observe_tcp(&key, fin(), true, t0);
        assert_eq!(t.expire(t0 + Duration::from_millis(1900)), 0);
        assert_eq!(t.expire(t0 + Duration::from_millis(2100)), 1);
    }

    #[test]
    fn redirect_tcp_outbound_fin_alone_does_not_close() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, redirect(tether(), "172.20.10.2"), t0);
        t.observe_tcp(&key, fin(), true, t0);
        assert_eq!(t.expire(t0 + Duration::from_secs(5)), 0);
    }

    #[test]
    fn default_tcp_outbound_rst_removes() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, Route::Default, t0);
        t.observe_tcp(&key, TcpFlags { rst: true, ..Default::default() }, true, t0);
        assert!(t.lookup_outbound(&key, t0).is_none());
        assert!(!t.is_taken(Proto::Tcp, sa("192.168.1.5:50000")));
    }

    #[test]
    fn stale_default_is_taken_out_when_closing_or_old() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, Route::Default, t0);
        assert!(!t.take_stale_default(&key, t0 + Duration::from_millis(1900)), "young, open");
        assert!(t.lookup_outbound(&key, t0).is_some());
        assert!(t.take_stale_default(&key, t0 + Duration::from_millis(2100)), "older than 2 s");
        assert!(t.lookup_outbound(&key, t0).is_none());
        assert!(!t.is_taken(Proto::Tcp, sa("192.168.1.5:50000")));

        t.insert(key, Route::Default, t0);
        t.observe_tcp(&key, fin(), true, t0);
        assert!(t.take_stale_default(&key, t0 + Duration::from_millis(10)), "closing");
        assert!(!t.take_stale_default(&key, t0), "already gone");
    }

    #[test]
    fn default_created_before_a_connect_is_taken_out_one_created_since_is_kept() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, Route::Default, t0 + Duration::from_millis(15));
        assert!(!t.take_default_created_before(&key, t0), "made after the connect: this connection's");
        assert!(!t.take_default_created_before(&key, t0 + Duration::from_millis(15)), "same instant: kept");
        assert!(t.lookup_outbound(&key, t0).is_some());
        assert!(t.take_default_created_before(&key, t0 + Duration::from_secs(1)), "an earlier connection's");
        assert!(t.lookup_outbound(&key, t0).is_none());
        assert!(!t.is_taken(Proto::Tcp, sa("192.168.1.5:50000")));
        t.insert(key, redirect(tether(), "172.20.10.2"), t0);
        assert!(!t.take_default_created_before(&key, t0 + Duration::from_secs(60)), "never a redirect");
    }

    /// A switch that failed, as in a real match: the log must say whether
    /// the peer answers after the way back.
    #[test]
    fn a_flow_that_was_put_back_is_watched_for_a_while() {
        let (t0, s) = (Instant::now(), Duration::from_secs);
        let mut t = FlowTable::new();
        let key = ft(Proto::Udp, "192.168.1.5:50000", "1.1.1.1:27015");
        t.insert(key, Route::Default, t0);
        t.switch(key, redirect(tether(), "172.20.10.2"), Some(47001), t0);
        for n in 0..5 {
            t.lookup_outbound(&key, t0 + s(n));
            assert_eq!(t.cut_off(&key, t0 + s(n)), n > 0);
        }
        assert_eq!(t.failed_trials(t0 + s(4)), [key]);
        assert_eq!(t.undo_switch(key, t0 + s(5)), Some(Route::Default));
        assert_eq!(t.left_ports(), [50000], "captured, to be counted");
        assert!(!t.cut_off(&key, t0 + s(6)));
        t.touch_own(&key, t0 + s(6));
        let reports = t.take_reports(t0 + s(21));
        assert_eq!(reports.len(), 2, "{reports:?}");
        assert!(reports[1].contains("answered [0, 1, 0"), "{reports:?}");
        t.expire(t0 + s(21));
        assert_eq!(t.left_ports(), [0; 0], "not for ever");
        assert!(t.take_answered().is_empty());
    }

    #[test]
    fn a_switch_is_not_undone_to_a_connection_that_is_gone() {
        let (t0, s) = (Instant::now(), Duration::from_secs);
        let key = ft(Proto::Udp, "192.168.1.5:50000", "1.1.1.1:27015");
        let old = ft(Proto::Udp, "172.20.10.2:50000", "1.1.1.1:27015");
        for by_link in [true, false, true] {
            let mut t = FlowTable::new();
            t.insert(key, redirect(tether(), "172.20.10.2"), t0);
            t.switch(key, redirect(eth(), "192.168.1.5"), Some(47001), t0);
            t.lookup_outbound(&key, t0);
            assert!(t.cut_off(&old, t0 + s(3)));
            assert_eq!(t.failed_trials(t0 + s(4)), [key]);
            if by_link { t.retire_link(&tether()) } else { t.retire_address("172.20.10.2".parse().unwrap()) };
            assert!(t.failed_trials(t0 + s(4)).is_empty());
            assert!(t.route(&key).is_some());
        }
    }

    /// How long the peer took, not how long the program was silent.
    #[test]
    fn a_quiet_flow_is_not_reported_as_slow() {
        let (t0, s) = (Instant::now(), Duration::from_secs);
        let mut t = FlowTable::new();
        let key = ft(Proto::Udp, "192.168.1.5:50000", "1.1.1.1:27015");
        t.insert(key, Route::Default, t0);
        t.switch(key, redirect(tether(), "172.20.10.2"), Some(47001), t0);
        assert!(t.take_reports(t0 + s(20)).is_empty(), "nothing to tell");
        t.lookup_outbound(&key, t0 + s(50));
        t.lookup_inbound(&ft(Proto::Udp, "172.20.10.2:47001", "1.1.1.1:27015"), t0 + s(51));
        assert_eq!(t.take_answered(), [s(1)]);
    }

    #[test]
    fn an_expired_flow_does_not_take_an_address_that_another_one_got() {
        let (t0, s) = (Instant::now(), Duration::from_secs);
        let mut t = FlowTable::new();
        let key = ft(Proto::Udp, "192.168.1.5:50000", "1.1.1.1:27015");
        let other = ft(Proto::Udp, "192.168.1.5:50001", "1.1.1.1:27015");
        t.insert(key, Route::Default, t0);
        t.switch(key, redirect(tether(), "172.20.10.2"), Some(47001), t0);
        assert_eq!(t.expire(t0 + s(61)), 1);
        t.insert(other, Route::Default, t0 + s(62));
        t.switch(other, redirect(tether(), "172.20.10.2"), Some(47001), t0 + s(62));
        assert!(!t.wake(&key, t0 + s(63)));
        assert_eq!(t.route(&key), None, "decided anew");
        // Nor after a long time.
        assert_eq!(t.expire(t0 + s(130)), 1);
        assert!(!t.wake(&other, t0 + s(431)));
    }

    #[test]
    fn redirect_is_never_stale_default() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let key = ft(Proto::Tcp, "192.168.1.5:50000", "1.1.1.1:443");
        t.insert(key, redirect(tether(), "172.20.10.2"), t0);
        assert!(!t.take_stale_default(&key, t0 + Duration::from_secs(60)));
        assert!(t.lookup_outbound(&key, t0).is_some());
    }
}
