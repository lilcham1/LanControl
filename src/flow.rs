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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Default,
    Redirect { link: LinkId, rewritten_local: IpAddr },
}

#[derive(Debug)]
struct Entry {
    route: Route,
    created: Instant,
    last_seen: Instant,
    fin_out: bool,
    fin_in: bool,
    closing_since: Option<Instant>,
}

type InboundKey = (Proto, SocketAddr, SocketAddr);

#[derive(Default)]
pub struct FlowTable {
    flows: HashMap<FiveTuple, Entry>,
    inbound: HashMap<InboundKey, FiveTuple>,
    /// Who uses each local address (original, and rewritten for redirects).
    occupied: HashMap<(Proto, SocketAddr), Holders>,
    redirects: usize,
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

fn rewritten_addr(key: &FiveTuple, ip: IpAddr) -> SocketAddr {
    SocketAddr::new(ip, key.local.port())
}

impl FlowTable {
    pub fn new() -> FlowTable {
        FlowTable::default()
    }

    pub fn insert(&mut self, key: FiveTuple, route: Route, now: Instant) {
        self.remove(&key);
        self.occupied.entry((key.proto, key.local)).or_default().own += 1;
        if let Route::Redirect { rewritten_local, .. } = &route {
            let rw = rewritten_addr(&key, *rewritten_local);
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
            for ip in [key.local.ip(), *rewritten_local] {
                if let IpAddr::V6(a) = ip {
                    *self.redirect_v6.entry(a).or_insert(0) += 1;
                }
            }
            self.redirects += 1;
        }
        let e = Entry { route, created: now, last_seen: now, fin_out: false, fin_in: false, closing_since: None };
        self.due.push(Reverse((e.expires_at(key.proto), key)));
        self.flows.insert(key, e);
        if self.due.len() > 2 * self.flows.len() + DUE_SLACK {
            self.rebuild_due();
        }
    }

    fn rebuild_due(&mut self) {
        self.due = self.flows.iter().map(|(k, e)| Reverse((e.expires_at(k.proto), *k))).collect();
    }

    pub fn lookup_outbound(&mut self, key: &FiveTuple, now: Instant) -> Option<&Route> {
        let e = self.flows.get_mut(key)?;
        e.last_seen = now;
        Some(&e.route)
    }

    /// Like [`lookup_outbound`](Self::lookup_outbound), without counting as
    /// traffic of the flow.
    pub fn route(&self, key: &FiveTuple) -> Option<&Route> {
        self.flows.get(key).map(|e| &e.route)
    }

    /// `seen.local` is the rewritten address; returns the original key.
    pub fn lookup_inbound(&mut self, seen: &FiveTuple, now: Instant) -> Option<FiveTuple> {
        let orig = *self.inbound.get(&(seen.proto, seen.local, seen.remote))?;
        if let Some(e) = self.flows.get_mut(&orig) {
            e.last_seen = now;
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
        let mut n = 0;
        while let Some(Reverse((at, k))) = self.due.peek().copied() {
            if at > now {
                break;
            }
            self.due.pop();
            let Some(e) = self.flows.get(&k) else { continue }; // removed already
            let real = e.expires_at(k.proto);
            if real <= now {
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

    pub fn retire_link(&mut self, link: &LinkId) -> usize {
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

    pub fn has_redirects(&self) -> bool {
        self.redirects > 0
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
            let rw = rewritten_addr(key, rewritten_local);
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
