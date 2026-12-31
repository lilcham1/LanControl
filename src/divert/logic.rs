//! Pure per-packet decisions for the packet loop. No driver calls: the
//! router owns WinDivert, these functions only look at and edit bytes.

use crate::flow::{FlowTable, Route};
use crate::links::LinkId;
use crate::net::{FiveTuple, Proto};
use crate::packet::{
    clamp_mss, inbound_tuple, is_tcp_syn, outbound_tuple, rewrite_destination, rewrite_port, rewrite_source, tcp_flags,
};

/// Largest TCP segment a moved connection is set up for: small enough for
/// the networks of phones and most other links (1400 bytes a packet).
pub const MOVED_MSS_V4: u16 = 1360;
pub const MOVED_MSS_V6: u16 = 1340;

/// Lowers the MSS of a moved connection's SYN or SYN-ACK.
fn clamp_moved(pkt: &mut [u8], v6: bool) {
    clamp_mss(pkt, if v6 { MOVED_MSS_V6 } else { MOVED_MSS_V4 });
}
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// What the packet loop does with a packet after the decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Reinject unchanged (no rewrite, address untouched).
    Pass,
    /// The packet was rewritten: recompute checksums and reinject. `if_index`
    /// is the interface to send out of (outbound redirects only).
    Send { if_index: Option<u32> },
    /// Do not reinject. Only for a packet of a redirected flow that could
    /// not be rewritten: sent unchanged it would leave the default link with
    /// the default source and get the redirected connection reset. TCP
    /// retransmits it.
    Drop,
    /// Do not reinject: it came to an address that its flow left (see
    /// [`FlowTable::cut_off`]).
    Cut,
}

/// Outbound decision that tells a known flow from an unknown one, so the
/// router can hold the first packet of a new flow until its socket event lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outbound {
    Known(Action),
    /// No flow entry. `hold` is true for a TCP SYN (no ACK) or any UDP packet:
    /// the start of a flow whose decision may still be on its way.
    Unknown { hold: bool },
}

/// Like [`on_outbound`], but reports unknown tuples instead of passing them.
/// One flow-table lookup; the packet is only touched for a redirect.
pub fn classify_outbound(
    table: &mut FlowTable,
    pkt: &mut [u8],
    now: Instant,
    if_for: &dyn Fn(&LinkId) -> Option<u32>,
) -> Outbound {
    let Some(key) = outbound_tuple(pkt) else { return Outbound::Known(Action::Pass) };
    let flags = if key.proto == Proto::Tcp { tcp_flags(pkt) } else { None };
    // A new connection reusing the tuple of a finished Default flow: drop the
    // stale entry so the new connection waits for its own decision.
    if flags.is_some_and(|f| f.syn) && is_tcp_syn(pkt) {
        table.take_stale_default(&key, now);
    }
    let action = match table.lookup_outbound(&key, now) {
        None => {
            if key.proto == Proto::Udp && table.wake(&key, now) {
                return classify_outbound(table, pkt, now, if_for);
            }
            let hold = match key.proto {
                Proto::Udp => true,
                Proto::Tcp => is_tcp_syn(pkt),
            };
            return Outbound::Unknown { hold };
        }
        Some(Route::Default) => Action::Pass,
        Some(Route::Redirect { link, rewritten_local }) => {
            let (link, ip) = (link.clone(), *rewritten_local);
            let port = table.port(&key);
            if rewrite_source(pkt, ip).is_err() || port.is_some_and(|p| rewrite_port(pkt, p, true).is_err()) {
                // Never out the default link unchanged (see `Action::Drop`).
                return Outbound::Known(Action::Drop);
            }
            if flags.is_some_and(|f| f.syn) {
                clamp_moved(pkt, key.local.is_ipv6());
            }
            Action::Send { if_index: if_for(&link) }
        }
    };
    if let Some(flags) = flags {
        table.observe_tcp(&key, flags, true, now);
    }
    Outbound::Known(action)
}

/// Outbound packet: unknown tuple or `Route::Default` → `Pass`; `Redirect` →
/// source rewritten, TCP flags observed, `Send { if_index }` (or `Drop` if
/// the rewrite failed).
pub fn on_outbound(
    table: &mut FlowTable,
    pkt: &mut [u8],
    now: Instant,
    if_for: &dyn Fn(&LinkId) -> Option<u32>,
) -> Action {
    match classify_outbound(table, pkt, now, if_for) {
        Outbound::Known(a) => a,
        Outbound::Unknown { .. } => Action::Pass,
    }
}

/// Inbound packet to a non-default link's address: if it is a reply to a
/// redirected flow, restore the original destination and `Send { None }`.
/// A reply that cannot be restored is dropped: delivered unchanged it would
/// find no socket and the stack would answer with a reset.
pub fn on_inbound(table: &mut FlowTable, pkt: &mut [u8], now: Instant) -> Action {
    let Some(seen) = inbound_tuple(pkt) else { return Action::Pass };
    if table.cut_off(&seen, now) {
        return Action::Cut;
    }
    let Some(orig) = table.lookup_inbound(&seen, now) else {
        table.touch_own(&seen, now);
        return Action::Pass;
    };
    let port = (seen.local.port() != orig.local.port()).then_some(orig.local.port());
    if rewrite_destination(pkt, orig.local.ip()).is_err() || port.is_some_and(|p| rewrite_port(pkt, p, false).is_err()) {
        return Action::Drop;
    }
    if let Some(flags) = tcp_flags(pkt) {
        if flags.syn {
            clamp_moved(pkt, orig.local.is_ipv6());
        }
        table.observe_tcp(&orig, flags, false, now);
    }
    Action::Send { if_index: None }
}

/// Longest time the first packet of an unknown flow waits for its decision.
pub const HOLD_MAX: Duration = Duration::from_millis(15);
/// Most first packets held at once. Beyond this a new flow is decided at once
/// (its route if known, else `Route::Default`). Packets queued behind an
/// already-held packet of their flow are always held, whatever the count.
pub const PENDING_CAP: usize = 256;
/// Most packets in the queue in all (first packets plus packets queued
/// behind them). A packet that would go past it is still queued behind its
/// flow (never reordered), but an undecided flow is decided now
/// (`Route::Default`) and the queue released at once, so a fast sender cannot
/// pile up memory for the whole hold time (review #21). Only reached by
/// thousands of packets within [`HOLD_MAX`].
pub const QUEUE_MAX: usize = 4096;

/// One held outbound packet and its WinDivert address (`A`).
pub struct Held<A> {
    pub data: Vec<u8>,
    pub addr: A,
    key: FiveTuple,
    since: Instant,
}

impl<A> Held<A> {
    pub fn key(&self) -> &FiveTuple {
        &self.key
    }
}

/// Result of [`Pending::admit`].
pub enum Admit<A> {
    /// The packet is in the queue.
    Held,
    /// The packet is in the queue, which reached [`QUEUE_MAX`]: release now.
    HeldFull,
    /// Not held: send it now with this action (the bytes may be rewritten).
    Emit(Vec<u8>, A, Action),
}

/// First packets of unknown flows, waiting (≤ [`HOLD_MAX`]) for the engine
/// to insert their route. FIFO per flow, so a flow's packets keep their order.
///
/// Released packets are sent by the caller after it drops its locks; until it
/// calls [`Pending::sent`], their flows count as "in flight": later packets
/// of those flows are held and not released, so nothing overtakes them.
pub struct Pending<A> {
    q: VecDeque<Held<A>>,
    /// Packets per flow in `q` and released-but-unsent ones per flow, so
    /// [`contains`](Self::contains) is one lookup, not a scan (review #19).
    queued: HashMap<FiveTuple, u32>,
    in_flight: HashMap<FiveTuple, u32>,
    in_flight_len: usize,
    /// Held packets that got `Route::Default` because their decision did not
    /// arrive in time (or the queue was flushed), since the last
    /// [`take_timed_out`](Self::take_timed_out).
    timed_out: u64,
}

impl<A> Default for Pending<A> {
    fn default() -> Self {
        Pending { q: VecDeque::new(), queued: HashMap::new(), in_flight: HashMap::new(), in_flight_len: 0, timed_out: 0 }
    }
}

impl<A> Pending<A> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Held packets plus packets released but not yet sent.
    pub fn len(&self) -> usize {
        self.q.len() + self.in_flight_len
    }

    /// Returns and resets the count of held packets that timed out to Default.
    pub fn take_timed_out(&mut self) -> u64 {
        std::mem::take(&mut self.timed_out)
    }

    /// No packet is waiting in the queue (in-flight ones aside).
    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    /// True if a packet of this flow is waiting or being sent; later packets
    /// of the flow must queue behind it.
    pub fn contains(&self, key: &FiveTuple) -> bool {
        self.in_flight.contains_key(key) || self.queued.contains_key(key)
    }

    fn push(&mut self, h: Held<A>) {
        *self.queued.entry(h.key).or_insert(0) += 1;
        self.q.push_back(h);
    }

    /// Takes a packet the router decided to hold (an unknown first packet, or
    /// one whose flow [`contains`](Self::contains)). A packet behind one of
    /// its flow is always queued. A first packet that finds the queue full is
    /// decided now: by its route if one arrived meanwhile, else it gets
    /// `Route::Default` (so the flow never changes link later) and passes.
    pub fn admit(
        &mut self,
        table: &mut FlowTable,
        mut data: Vec<u8>,
        addr: A,
        now: Instant,
        if_for: &dyn Fn(&LinkId) -> Option<u32>,
    ) -> Admit<A> {
        let Some(key) = outbound_tuple(&data) else { return Admit::Emit(data, addr, Action::Pass) };
        if self.contains(&key) {
            self.push(Held { data, addr, key, since: now });
            if self.q.len() < QUEUE_MAX {
                return Admit::Held;
            }
            if table.lookup_outbound(&key, now).is_none() {
                table.insert_undecided(key, now);
                self.timed_out += 1;
            }
            return Admit::HeldFull;
        }
        if self.q.len() < PENDING_CAP {
            self.push(Held { data, addr, key, since: now });
            return Admit::Held;
        }
        let action = match classify_outbound(table, &mut data, now, if_for) {
            Outbound::Known(a) => a,
            Outbound::Unknown { .. } => {
                table.insert_undecided(key, now);
                Action::Pass
            }
        };
        Admit::Emit(data, addr, action)
    }

    /// Re-checks held packets in order and returns those to send now, with
    /// their actions, in queue order. A packet whose route arrived is handled
    /// like any outbound packet; one held for [`HOLD_MAX`] gets
    /// `Route::Default` (so later packets of that flow pass without waiting)
    /// and passes. With `flush`, nothing keeps waiting except packets behind
    /// an in-flight one. The returned flows are in flight until [`sent`](Self::sent).
    pub fn release(
        &mut self,
        table: &mut FlowTable,
        now: Instant,
        flush: bool,
        if_for: &dyn Fn(&LinkId) -> Option<u32>,
    ) -> Vec<(Held<A>, Action)> {
        let mut out = Vec::new();
        let mut keep = VecDeque::new();
        // Flows with a packet kept in this pass: their later packets stay too.
        let mut kept: HashSet<FiveTuple> = HashSet::new();
        while let Some(mut h) = self.q.pop_front() {
            // Behind a packet still waiting or still being sent: keep waiting.
            if self.in_flight.contains_key(&h.key) || kept.contains(&h.key) {
                keep.push_back(h);
                continue;
            }
            let action = match classify_outbound(table, &mut h.data, now, if_for) {
                Outbound::Known(a) => a,
                Outbound::Unknown { .. } if flush || now.saturating_duration_since(h.since) >= HOLD_MAX => {
                    table.insert_undecided(h.key, now);
                    self.timed_out += 1;
                    Action::Pass
                }
                Outbound::Unknown { .. } => {
                    kept.insert(h.key);
                    keep.push_back(h);
                    continue;
                }
            };
            out.push((h, action));
        }
        self.q = keep;
        for (h, _) in &out {
            if let Some(n) = self.queued.get_mut(&h.key) {
                *n -= 1;
                if *n == 0 {
                    self.queued.remove(&h.key);
                }
            }
            *self.in_flight.entry(h.key).or_insert(0) += 1;
        }
        self.in_flight_len += out.len();
        out
    }

    /// The caller has sent the packets of these flows (one entry per packet
    /// returned by [`release`](Self::release)).
    pub fn sent<'k>(&mut self, keys: impl IntoIterator<Item = &'k FiveTuple>) {
        for k in keys {
            if let Some(n) = self.in_flight.get_mut(k) {
                *n -= 1;
                self.in_flight_len -= 1;
                if *n == 0 {
                    self.in_flight.remove(k);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::{checksums_valid, inbound_tuple, outbound_tuple, TcpFlags};
    use crate::testutil::*;
    use std::net::IpAddr;

    const HOME: &str = "192.168.1.20";
    const TETHER: &str = "172.20.10.2";
    const TETHER_IF: u32 = 16;

    fn tether() -> LinkId {
        LinkId("{tether}".into())
    }
    fn if_for(l: &LinkId) -> Option<u32> {
        (l == &tether()).then_some(TETHER_IF)
    }
    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }
    fn key(proto: Proto, local: &str, remote: &str) -> FiveTuple {
        FiveTuple { proto, local: local.parse().unwrap(), remote: remote.parse().unwrap() }
    }
    fn redirect() -> Route {
        Route::Redirect { link: tether(), rewritten_local: ip(TETHER) }
    }
    /// v4 TCP with only SYN set (the builder always sets ACK).
    fn v4_syn(src: &str, dst: &str, sport: u16, dport: u16) -> Vec<u8> {
        let mut p = build_v4_tcp_flags(src, dst, sport, dport, TcpFlags { syn: true, ..Default::default() }, b"");
        p[20 + 13] &= !0x10;
        p
    }

    #[test]
    fn unknown_established_flow_passes_unchanged() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut p = build_v4_tcp(HOME, "1.1.1.1", 50000, 443, b"data");
        let before = p.clone();
        assert_eq!(on_outbound(&mut t, &mut p, t0, &if_for), Action::Pass);
        assert_eq!(p, before);
        assert_eq!(classify_outbound(&mut t, &mut p, t0, &if_for), Outbound::Unknown { hold: false });
        assert_eq!(p, before);
    }

    #[test]
    fn redirected_outbound_gets_new_source() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        t.insert(key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443"), redirect(), t0);
        let mut p = build_v4_tcp(HOME, "1.1.1.1", 50000, 443, b"data");
        assert_eq!(on_outbound(&mut t, &mut p, t0, &if_for), Action::Send { if_index: Some(TETHER_IF) });
        assert_eq!(outbound_tuple(&p).unwrap().local.ip(), ip(TETHER));
        assert_eq!(outbound_tuple(&p).unwrap().local.port(), 50000);
        assert!(checksums_valid(&p));
    }

    /// Back on the default link with another port, so that the peer takes it
    /// for somebody new.
    #[test]
    fn a_flow_with_a_port_of_ours_is_changed_both_ways() {
        let t0 = Instant::now();
        let k = key(Proto::Udp, "192.168.1.20:27015", "155.133.1.1:27020");
        let mut t = FlowTable::new();
        t.insert(k, redirect(), t0);
        t.switch(k, Route::Redirect { link: tether(), rewritten_local: ip(HOME) }, Some(47001), t0);
        let mut p = build_v4_udp(HOME, "155.133.1.1", 27015, 27020, b"x");
        assert_eq!(on_outbound(&mut t, &mut p, t0, &if_for), Action::Send { if_index: Some(TETHER_IF) });
        assert_eq!(outbound_tuple(&p).unwrap().local, "192.168.1.20:47001".parse().unwrap());
        assert!(checksums_valid(&p));
        // The answer, and one still sent to the phone.
        for (to, port) in [(HOME, 47001), (TETHER, 27015)] {
            let mut p = build_v4_udp("155.133.1.1", to, 27020, port, b"y");
            assert_eq!(on_inbound(&mut t, &mut p, t0), Action::Send { if_index: None });
            assert_eq!(inbound_tuple(&p), Some(k));
            assert!(checksums_valid(&p));
        }
    }

    #[test]
    fn redirected_outbound_v6_and_udp() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        t.insert(
            key(Proto::Udp, "[2001:db8::20]:5000", "[2001:db8::99]:53"),
            Route::Redirect { link: tether(), rewritten_local: ip("2001:db8:aa::2") },
            t0,
        );
        let mut p = build_v6_udp("2001:db8::20", "2001:db8::99", 5000, 53, b"q");
        assert_eq!(on_outbound(&mut t, &mut p, t0, &if_for), Action::Send { if_index: Some(TETHER_IF) });
        assert_eq!(outbound_tuple(&p).unwrap().local.ip(), ip("2001:db8:aa::2"));
        assert!(checksums_valid(&p));
    }

    #[test]
    fn redirect_to_unknown_link_sends_without_if_index() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        t.insert(
            key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443"),
            Route::Redirect { link: LinkId("{gone}".into()), rewritten_local: ip(TETHER) },
            t0,
        );
        let mut p = build_v4_tcp(HOME, "1.1.1.1", 50000, 443, b"");
        assert_eq!(on_outbound(&mut t, &mut p, t0, &if_for), Action::Send { if_index: None });
    }

    /// IP length 0, as a large-send (LSO/TSO) packet carries.
    fn lso(mut p: Vec<u8>) -> Vec<u8> {
        if p[0] >> 4 == 4 {
            p[2..4].copy_from_slice(&[0, 0]);
        } else {
            p[4..6].copy_from_slice(&[0, 0]);
        }
        p
    }

    #[test]
    fn redirected_lso_packet_is_rewritten_not_passed() {
        // Regression (final review I4): an LSO packet used to be unparseable
        // and passed unchanged, leaving the default link with the default
        // source and getting the redirected upload reset.
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        t.insert(key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443"), redirect(), t0);
        let mut p = lso(build_v4_tcp(HOME, "1.1.1.1", 50000, 443, &vec![7u8; 20_000]));
        assert_eq!(on_outbound(&mut t, &mut p, t0, &if_for), Action::Send { if_index: Some(TETHER_IF) });
        assert_eq!(outbound_tuple(&p).unwrap().local.ip(), ip(TETHER));

        t.insert(
            key(Proto::Tcp, "[2001:db8::20]:50001", "[2001:db8::99]:443"),
            Route::Redirect { link: tether(), rewritten_local: ip("2001:db8:aa::2") },
            t0,
        );
        let mut p6 = lso(build_v6_tcp("2001:db8::20", "2001:db8::99", 50001, 443, &vec![7u8; 30_000]));
        assert_eq!(on_outbound(&mut t, &mut p6, t0, &if_for), Action::Send { if_index: Some(TETHER_IF) });
        assert_eq!(outbound_tuple(&p6).unwrap().local.ip(), ip("2001:db8:aa::2"));
    }

    #[test]
    fn unrewritable_packet_of_a_redirected_flow_is_dropped() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        // A route whose address cannot be written into this packet.
        t.insert(
            key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443"),
            Route::Redirect { link: tether(), rewritten_local: ip("2001:db8:aa::2") },
            t0,
        );
        let mut p = build_v4_tcp(HOME, "1.1.1.1", 50000, 443, b"data");
        let before = p.clone();
        assert_eq!(classify_outbound(&mut t, &mut p, t0, &if_for), Outbound::Known(Action::Drop));
        assert_eq!(p, before, "a failed rewrite leaves the bytes alone");
        // Unruled traffic is never dropped.
        let mut other = build_v4_tcp(HOME, "1.1.1.1", 50001, 443, b"data");
        assert_eq!(on_outbound(&mut t, &mut other, t0, &if_for), Action::Pass);
    }

    #[test]
    fn unrestorable_reply_of_a_redirected_flow_is_dropped() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        // Original local is v6, the reply is v4: cannot be restored.
        t.insert(
            key(Proto::Udp, "[2001:db8::20]:5000", "1.1.1.1:53"),
            Route::Redirect { link: tether(), rewritten_local: ip(TETHER) },
            t0,
        );
        let mut p = build_v4_udp("1.1.1.1", TETHER, 53, 5000, b"a");
        assert_eq!(on_inbound(&mut t, &mut p, t0), Action::Drop);
    }

    #[test]
    fn redirected_inbound_restored() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        t.insert(key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443"), redirect(), t0);
        let mut p = build_v4_tcp("1.1.1.1", TETHER, 443, 50000, b"reply");
        assert_eq!(on_inbound(&mut t, &mut p, t0), Action::Send { if_index: None });
        let seen = inbound_tuple(&p).unwrap();
        assert_eq!(seen.local, "192.168.1.20:50000".parse().unwrap());
        assert_eq!(seen.remote, "1.1.1.1:443".parse().unwrap());
        assert!(checksums_valid(&p));
    }

    #[test]
    fn unknown_inbound_passes_unchanged() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut p = build_v4_tcp("1.1.1.1", TETHER, 443, 50000, b"reply");
        let before = p.clone();
        assert_eq!(on_inbound(&mut t, &mut p, t0), Action::Pass);
        assert_eq!(p, before);
    }

    #[test]
    fn inbound_packets_keep_a_real_sockets_udp_entry_alive() {
        // Review R1-2: otherwise its peer could be taken over after 60 s.
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let mut t = FlowTable::new();
        let real = key(Proto::Udp, &format!("{TETHER}:5000"), "6.6.6.6:3478");
        let ruled = key(Proto::Udp, "192.168.1.20:5000", "6.6.6.6:3478");
        t.insert(real, Route::Default, t0);
        let mut p = build_v4_udp("6.6.6.6", TETHER, 3478, 5000, b"x");
        assert_eq!(on_inbound(&mut t, &mut p, t0 + s(50)), Action::Pass);
        t.expire(t0 + s(100));
        assert!(!t.can_rewrite_to(&ruled, real.local), "still talking");
        t.expire(t0 + s(111));
        assert!(t.can_rewrite_to(&ruled, real.local), "quiet for 60 s");
    }

    #[test]
    fn default_route_passes() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let k = key(Proto::Udp, "192.168.1.20:7000", "8.8.8.8:53");
        t.insert(k, Route::Default, t0);
        let mut p = build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"q");
        let before = p.clone();
        assert_eq!(on_outbound(&mut t, &mut p, t0, &if_for), Action::Pass);
        assert_eq!(classify_outbound(&mut t, &mut p, t0, &if_for), Outbound::Known(Action::Pass));
        assert_eq!(p, before);
    }

    #[test]
    fn rst_outbound_removes_flow() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let k = key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443");
        t.insert(k, redirect(), t0);
        let rst = TcpFlags { rst: true, ..Default::default() };
        let mut p = build_v4_tcp_flags(HOME, "1.1.1.1", 50000, 443, rst, b"");
        assert_eq!(on_outbound(&mut t, &mut p, t0, &if_for), Action::Send { if_index: Some(TETHER_IF) });
        assert_eq!(outbound_tuple(&p).unwrap().local.ip(), ip(TETHER), "the RST itself is still rewritten");
        assert!(t.lookup_outbound(&k, t0).is_none());
        assert!(!t.has_redirects());
    }

    #[test]
    fn rst_outbound_removes_default_flow() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let k = key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443");
        t.insert(k, Route::Default, t0);
        let rst = TcpFlags { rst: true, ..Default::default() };
        let mut p = build_v4_tcp_flags(HOME, "1.1.1.1", 50000, 443, rst, b"");
        assert_eq!(on_outbound(&mut t, &mut p, t0, &if_for), Action::Pass);
        assert!(t.lookup_outbound(&k, t0).is_none());
    }

    #[test]
    fn rst_inbound_removes_flow() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let k = key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443");
        t.insert(k, redirect(), t0);
        let rst = TcpFlags { rst: true, ..Default::default() };
        let mut p = build_v4_tcp_flags("1.1.1.1", TETHER, 443, 50000, rst, b"");
        assert_eq!(on_inbound(&mut t, &mut p, t0), Action::Send { if_index: None });
        assert_eq!(inbound_tuple(&p).unwrap().local.ip(), ip(HOME));
        assert!(t.lookup_outbound(&k, t0).is_none());
    }

    #[test]
    fn unknown_syn_and_udp_are_held() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut syn = v4_syn(HOME, "1.1.1.1", 50000, 443);
        let before = syn.clone();
        assert_eq!(classify_outbound(&mut t, &mut syn, t0, &if_for), Outbound::Unknown { hold: true });
        assert_eq!(syn, before);
        let mut udp = build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"q");
        assert_eq!(classify_outbound(&mut t, &mut udp, t0, &if_for), Outbound::Unknown { hold: true });
        let mut udp6 = build_v6_udp("2001:db8::20", "2001:db8::99", 5000, 53, b"q");
        assert_eq!(classify_outbound(&mut t, &mut udp6, t0, &if_for), Outbound::Unknown { hold: true });
    }

    #[test]
    fn unknown_syn_ack_is_not_held() {
        // A local server answering a connection: no socket CONNECT event will come.
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let synack = TcpFlags { syn: true, ..Default::default() };
        let mut p = build_v4_tcp_flags(HOME, "1.1.1.1", 8080, 50000, synack, b"");
        assert_eq!(classify_outbound(&mut t, &mut p, t0, &if_for), Outbound::Unknown { hold: false });
    }

    #[test]
    fn unparseable_packet_passes() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut p = build_v4_tcp(HOME, "1.1.1.1", 50000, 443, b"")[..12].to_vec();
        assert_eq!(classify_outbound(&mut t, &mut p, t0, &if_for), Outbound::Known(Action::Pass));
        assert_eq!(on_inbound(&mut t, &mut p, t0), Action::Pass);
    }

    #[test]
    fn held_syn_resolves_once_route_is_inserted() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut syn = v4_syn(HOME, "1.1.1.1", 50000, 443);
        assert_eq!(classify_outbound(&mut t, &mut syn, t0, &if_for), Outbound::Unknown { hold: true });
        t.insert(key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443"), redirect(), t0);
        assert_eq!(
            classify_outbound(&mut t, &mut syn, t0, &if_for),
            Outbound::Known(Action::Send { if_index: Some(TETHER_IF) })
        );
        assert_eq!(outbound_tuple(&syn).unwrap().local.ip(), ip(TETHER));
    }

    #[test]
    fn rewrite_failure_drops_and_leaves_bytes() {
        // Route says rewrite to an IPv6 address but the packet is IPv4.
        // Passing it would send the default source out the default link.
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        t.insert(
            key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443"),
            Route::Redirect { link: tether(), rewritten_local: ip("2001:db8::2") },
            t0,
        );
        let mut p = build_v4_tcp(HOME, "1.1.1.1", 50000, 443, b"");
        let before = p.clone();
        assert_eq!(on_outbound(&mut t, &mut p, t0, &if_for), Action::Drop);
        assert_eq!(p, before);
    }

    /// Releases, marks everything sent, and returns (addr, action, bytes).
    fn release_all(q: &mut Pending<u32>, t: &mut FlowTable, now: Instant, flush: bool) -> Vec<(u32, Action, Vec<u8>)> {
        let out = q.release(t, now, flush, &if_for);
        q.sent(out.iter().map(|(h, _)| h.key()));
        out.into_iter().map(|(h, a)| (h.addr, a, h.data)).collect()
    }

    fn hold(q: &mut Pending<u32>, t: &mut FlowTable, data: Vec<u8>, addr: u32, now: Instant) {
        assert!(matches!(q.admit(t, data, addr, now, &if_for), Admit::Held));
    }

    fn fill(q: &mut Pending<u32>, t: &mut FlowTable, now: Instant) {
        for i in 0..PENDING_CAP {
            hold(q, t, build_v4_udp(HOME, "8.8.8.8", 1000 + i as u16, 53, b""), 0, now);
        }
    }

    #[test]
    fn pending_waits_then_resolves_with_route() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut q = Pending::new();
        hold(&mut q, &mut t, v4_syn(HOME, "1.1.1.1", 50000, 443), 1, t0);
        assert!(release_all(&mut q, &mut t, t0 + Duration::from_millis(2), false).is_empty());
        assert_eq!(q.len(), 1);
        t.insert(key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443"), redirect(), t0);
        let out = release_all(&mut q, &mut t, t0 + Duration::from_millis(4), false);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, Action::Send { if_index: Some(TETHER_IF) });
        assert_eq!(outbound_tuple(&out[0].2).unwrap().local.ip(), ip(TETHER));
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn pending_times_out_to_default_and_passes_unchanged() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut q = Pending::new();
        let pkt = build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"q");
        hold(&mut q, &mut t, pkt.clone(), 7, t0);
        assert!(release_all(&mut q, &mut t, t0 + Duration::from_millis(14), false).is_empty());
        let out = release_all(&mut q, &mut t, t0 + HOLD_MAX, false);
        assert_eq!(out, vec![(7, Action::Pass, pkt.clone())]);
        // The flow is now decided: later packets are known and pass at once.
        let mut next = pkt.clone();
        assert_eq!(
            classify_outbound(&mut t, &mut next, t0 + HOLD_MAX, &if_for),
            Outbound::Known(Action::Pass)
        );
    }

    #[test]
    fn pending_counts_timeouts() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut q = Pending::new();
        hold(&mut q, &mut t, build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"q"), 1, t0);
        hold(&mut q, &mut t, v4_syn(HOME, "1.1.1.1", 50000, 443), 2, t0);
        t.insert(key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443"), redirect(), t0);
        assert_eq!(release_all(&mut q, &mut t, t0 + HOLD_MAX, false).len(), 2);
        assert_eq!(q.take_timed_out(), 1, "only the UDP packet timed out");
        assert_eq!(q.take_timed_out(), 0);
    }

    #[test]
    fn pending_keeps_flow_order_and_flush_releases_everything() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut q = Pending::new();
        hold(&mut q, &mut t, build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"a"), 1, t0);
        hold(&mut q, &mut t, build_v4_udp(HOME, "9.9.9.9", 7001, 53, b"b"), 2, t0 + Duration::from_millis(10));
        hold(&mut q, &mut t, build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"c"), 3, t0 + Duration::from_millis(10));
        assert!(q.contains(&key(Proto::Udp, "192.168.1.20:7000", "8.8.8.8:53")));
        assert!(!q.contains(&key(Proto::Udp, "192.168.1.20:7002", "8.8.8.8:53")));
        // Only the first packet timed out; the third follows it since its flow is now decided.
        let out = release_all(&mut q, &mut t, t0 + Duration::from_millis(16), false);
        assert_eq!(out.iter().map(|o| o.0).collect::<Vec<_>>(), vec![1, 3]);
        let out = release_all(&mut q, &mut t, t0 + Duration::from_millis(17), true);
        assert_eq!(out.iter().map(|o| (o.0, o.1)).collect::<Vec<_>>(), vec![(2, Action::Pass)]);
        assert!(q.is_empty());
    }

    #[test]
    fn pending_unparseable_is_emitted_as_pass() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut q: Pending<u32> = Pending::new();
        assert!(matches!(q.admit(&mut t, vec![0x45, 0], 0, t0, &if_for), Admit::Emit(_, 0, Action::Pass)));
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn pending_overflow_first_packet_gets_default_route() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut q = Pending::new();
        fill(&mut q, &mut t, t0);
        let pkt = build_v4_udp(HOME, "8.8.8.8", 9, 53, b"x");
        match q.admit(&mut t, pkt.clone(), 5, t0, &if_for) {
            Admit::Emit(d, 5, Action::Pass) => assert_eq!(d, pkt),
            _ => panic!("overflowing first packet must be emitted as Pass"),
        }
        assert_eq!(q.len(), PENDING_CAP);
        // Decided for life: a late Redirect would be an overwrite the engine must not do,
        // and the next packet passes as a known Default flow.
        let mut next = pkt.clone();
        assert_eq!(classify_outbound(&mut t, &mut next, t0, &if_for), Outbound::Known(Action::Pass));
    }

    #[test]
    fn pending_overflow_uses_route_that_arrived_meanwhile() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut q = Pending::new();
        fill(&mut q, &mut t, t0);
        t.insert(key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443"), redirect(), t0);
        match q.admit(&mut t, v4_syn(HOME, "1.1.1.1", 50000, 443), 5, t0, &if_for) {
            Admit::Emit(d, 5, Action::Send { if_index: Some(TETHER_IF) }) => {
                assert_eq!(outbound_tuple(&d).unwrap().local.ip(), ip(TETHER));
            }
            _ => panic!("expected the redirect to apply"),
        }
    }

    #[test]
    fn pending_overflow_never_lets_a_packet_jump_its_flow() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut q = Pending::new();
        hold(&mut q, &mut t, build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"first"), 1, t0);
        for i in 1..PENDING_CAP {
            hold(&mut q, &mut t, build_v4_udp(HOME, "8.8.8.8", 1000 + i as u16, 53, b""), 0, t0);
        }
        // Queue is full, but this packet is behind a held one of its flow: held too.
        hold(&mut q, &mut t, build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"second"), 2, t0);
        assert_eq!(q.len(), PENDING_CAP + 1);
        let out = release_all(&mut q, &mut t, t0 + HOLD_MAX, false);
        let ours: Vec<u32> = out.iter().map(|o| o.0).filter(|a| *a != 0).collect();
        assert_eq!(ours, vec![1, 2]);
    }

    #[test]
    fn in_flight_flow_holds_later_packets_until_sent() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut q = Pending::new();
        let k = key(Proto::Udp, "192.168.1.20:7000", "8.8.8.8:53");
        hold(&mut q, &mut t, build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"a"), 1, t0);
        let out = q.release(&mut t, t0 + HOLD_MAX, false, &if_for);
        assert_eq!(out.len(), 1);
        // Not sent yet: the flow is still in flight.
        assert!(q.contains(&k));
        assert_eq!(q.len(), 1);
        hold(&mut q, &mut t, build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"b"), 2, t0 + HOLD_MAX);
        assert!(q.release(&mut t, t0 + HOLD_MAX, true, &if_for).is_empty(), "must not overtake");
        q.sent(out.iter().map(|(h, _)| h.key()));
        let out = release_all(&mut q, &mut t, t0 + HOLD_MAX, false);
        assert_eq!(out.iter().map(|o| o.0).collect::<Vec<_>>(), vec![2]);
        assert!(!q.contains(&k));
    }

    #[test]
    fn contains_tracks_counts_through_admit_release_and_sent() {
        // Review #19: per-flow counts instead of a scan.
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut q = Pending::new();
        let k = key(Proto::Udp, "192.168.1.20:7000", "8.8.8.8:53");
        for i in 0..3 {
            hold(&mut q, &mut t, build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"x"), i, t0);
        }
        assert!(q.contains(&k));
        t.insert(k, Route::Default, t0);
        let out = q.release(&mut t, t0, false, &if_for);
        assert_eq!(out.len(), 3);
        assert!(q.is_empty() && q.contains(&k), "all in flight");
        assert_eq!(q.len(), 3);
        q.sent(out[..2].iter().map(|(h, _)| h.key()));
        assert!(q.contains(&k) && q.len() == 1, "one still in flight");
        q.sent(out[2..].iter().map(|(h, _)| h.key()));
        assert!(!q.contains(&k));
        assert_eq!(q.len(), 0);
        // A stray `sent` for an unknown flow changes nothing.
        q.sent([k].iter());
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn a_full_queue_decides_the_flow_now_but_never_reorders_it() {
        // Review #21: packets behind a held one are bounded by QUEUE_MAX.
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let mut q = Pending::new();
        let k = key(Proto::Udp, "192.168.1.20:7000", "8.8.8.8:53");
        for i in 0..QUEUE_MAX - 1 {
            hold(&mut q, &mut t, build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"x"), i as u32, t0);
        }
        assert!(t.lookup_outbound(&k, t0).is_none(), "still undecided");
        let r = q.admit(&mut t, build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"x"), 9999, t0, &if_for);
        assert!(matches!(r, Admit::HeldFull));
        assert_eq!(t.lookup_outbound(&k, t0), Some(&Route::Default), "decided now");
        assert_eq!(q.take_timed_out(), 1);
        // Everything goes out in order on the next release, without waiting.
        let out = release_all(&mut q, &mut t, t0, false);
        assert_eq!(out.len(), QUEUE_MAX);
        assert!(out.iter().map(|o| o.0).eq((0..QUEUE_MAX as u32 - 1).chain([9999])));
        assert!(out.iter().all(|o| o.1 == Action::Pass));
        // A decided flow keeps its route when the queue fills.
        let mut q = Pending::new();
        let mut t = FlowTable::new();
        for i in 0..QUEUE_MAX - 1 {
            hold(&mut q, &mut t, build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"x"), i as u32, t0);
        }
        t.insert(k, redirect(), t0);
        assert!(matches!(q.admit(&mut t, build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"x"), 1, t0, &if_for), Admit::HeldFull));
        assert_eq!(t.lookup_outbound(&k, t0), Some(&redirect()));
    }

    #[test]
    fn syn_on_stale_default_tuple_waits_for_its_own_decision() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let k = key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443");
        t.insert(k, Route::Default, t0);
        // Young entry: a SYN (retransmit of its own start) is the known Default flow.
        let mut syn = v4_syn(HOME, "1.1.1.1", 50000, 443);
        assert_eq!(classify_outbound(&mut t, &mut syn, t0 + Duration::from_secs(1), &if_for), Outbound::Known(Action::Pass));
        // Older than 2 s: non-SYN traffic still belongs to it...
        let mut ack = build_v4_tcp(HOME, "1.1.1.1", 50000, 443, b"");
        assert_eq!(classify_outbound(&mut t, &mut ack, t0 + Duration::from_secs(3), &if_for), Outbound::Known(Action::Pass));
        // ...but a new SYN on that tuple is a new connection.
        assert_eq!(
            classify_outbound(&mut t, &mut syn, t0 + Duration::from_secs(3), &if_for),
            Outbound::Unknown { hold: true }
        );
        assert!(t.lookup_outbound(&k, t0).is_none());
    }

    #[test]
    fn syn_on_closing_default_tuple_waits_for_its_own_decision() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        let k = key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443");
        t.insert(k, Route::Default, t0);
        let fin = TcpFlags { fin: true, ..Default::default() };
        let mut p = build_v4_tcp_flags(HOME, "1.1.1.1", 50000, 443, fin, b"");
        assert_eq!(classify_outbound(&mut t, &mut p, t0, &if_for), Outbound::Known(Action::Pass));
        let mut syn = v4_syn(HOME, "1.1.1.1", 50000, 443);
        assert_eq!(
            classify_outbound(&mut t, &mut syn, t0 + Duration::from_millis(100), &if_for),
            Outbound::Unknown { hold: true }
        );
        // Then the rule's redirect applies to the new connection.
        t.insert(k, redirect(), t0);
        assert_eq!(
            classify_outbound(&mut t, &mut syn, t0 + Duration::from_millis(101), &if_for),
            Outbound::Known(Action::Send { if_index: Some(TETHER_IF) })
        );
    }

    #[test]
    fn a_moved_connection_is_set_up_for_smaller_packets() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        t.insert(key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443"), redirect(), t0);
        let syn = TcpFlags { syn: true, ..Default::default() };
        let mss = |p: &[u8]| u16::from_be_bytes([p[42], p[43]]);
        let mut out = build_v4_tcp_options(HOME, "1.1.1.1", 50000, 443, syn, &[2, 4, 0x05, 0xB4]);
        assert_eq!(classify_outbound(&mut t, &mut out, t0, &if_for), Outbound::Known(Action::Send { if_index: Some(TETHER_IF) }));
        assert_eq!(mss(&out), MOVED_MSS_V4);
        assert!(checksums_valid(&out));
        // The answer, so that this PC also sends small ones.
        let mut back = build_v4_tcp_options("1.1.1.1", TETHER, 443, 50000, syn, &[2, 4, 0x05, 0xB4]);
        assert_eq!(on_inbound(&mut t, &mut back, t0), Action::Send { if_index: None });
        assert_eq!(mss(&back), MOVED_MSS_V4);
        assert!(checksums_valid(&back));
        // A connection that is not moved keeps its size.
        let mut own = build_v4_tcp_options(HOME, "1.1.1.1", 50001, 443, syn, &[2, 4, 0x05, 0xB4]);
        t.insert(key(Proto::Tcp, "192.168.1.20:50001", "1.1.1.1:443"), Route::Default, t0);
        classify_outbound(&mut t, &mut own, t0, &if_for);
        assert_eq!(mss(&own), 1460);
    }

    #[test]
    fn syn_never_evicts_a_redirect() {
        let t0 = Instant::now();
        let mut t = FlowTable::new();
        t.insert(key(Proto::Tcp, "192.168.1.20:50000", "1.1.1.1:443"), redirect(), t0);
        let mut syn = v4_syn(HOME, "1.1.1.1", 50000, 443);
        assert_eq!(
            classify_outbound(&mut t, &mut syn, t0 + Duration::from_secs(30), &if_for),
            Outbound::Known(Action::Send { if_index: Some(TETHER_IF) })
        );
    }
}
