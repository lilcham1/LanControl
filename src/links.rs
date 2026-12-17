//! Network links (adapters): enumeration, change watching and throughput.

use serde::{Deserialize, Serialize};

/// Adapter GUID string, e.g. `{3F2A...}`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LinkId(pub String);

use crossbeam_channel::{RecvTimeoutError, Sender};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKind {
    Ethernet,
    WiFi,
    Tether,
    Other,
}

/// One network adapter that traffic can be routed out of.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub id: LinkId,
    pub name: String,
    pub kind: LinkKind,
    pub if_index: u32,
    pub v4: Option<Ipv4Addr>,
    /// On-link prefix length of `v4` (its subnet); 0 = unknown.
    pub v4_prefix: u8,
    /// The IPv6 source for flows redirected to this link: its newest
    /// temporary (privacy) address if it has one, else a stable one. Global
    /// unicast and not deprecated. See [`select_v6`].
    pub v6: Option<Ipv6Addr>,
    /// The link's other global IPv6 addresses: further temporaries, the
    /// stable one, and deprecated ones that existing connections may still
    /// use. Captured and matched like `v6`, never chosen as a new source.
    pub v6_other: Vec<Ipv6Addr>,
    pub has_gateway: bool,
    pub up: bool,
    pub is_default: bool,
}

impl Link {
    /// Up and able to reach beyond its own subnet.
    pub fn usable(&self) -> bool {
        self.up && self.has_gateway
    }

    /// The first and last address of `v4`'s subnet, if known (a /32 or an
    /// unknown prefix has none).
    pub fn v4_subnet(&self) -> Option<(Ipv4Addr, Ipv4Addr)> {
        let a = u32::from(self.v4?);
        if !(1..=31).contains(&self.v4_prefix) {
            return None;
        }
        let mask = u32::MAX << (32 - u32::from(self.v4_prefix));
        Some((Ipv4Addr::from(a & mask), Ipv4Addr::from(a | !mask)))
    }

    /// Whether `ip` is in `v4`'s subnet: reachable from this link directly.
    pub fn on_link(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(a) => self.v4_subnet().is_some_and(|(lo, hi)| (lo..=hi).contains(&a)),
            IpAddr::V6(_) => false,
        }
    }

    /// Whether `ip` is the broadcast address of `v4`'s subnet (a /31 has none).
    pub fn is_broadcast(&self, ip: IpAddr) -> bool {
        self.v4_prefix <= 30 && self.v4_subnet().is_some_and(|(_, last)| ip == IpAddr::V4(last))
    }

    /// The link's address in the same IP family as `family_of`, if it has
    /// one: the source to give a flow redirected here.
    pub fn addr_for(&self, family_of: IpAddr) -> Option<IpAddr> {
        match family_of {
            IpAddr::V4(_) => self.v4.map(IpAddr::V4),
            IpAddr::V6(_) => self.v6.map(IpAddr::V6),
        }
    }

    /// Every address of the link that traffic may carry: IPv4, the
    /// preferred IPv6, then the other IPv6 addresses.
    pub fn addrs(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.v4
            .map(IpAddr::V4)
            .into_iter()
            .chain(self.v6.map(IpAddr::V6))
            .chain(self.v6_other.iter().copied().map(IpAddr::V6))
    }

    /// True if `ip` is one of [`addrs`](Self::addrs).
    pub fn has_addr(&self, ip: IpAddr) -> bool {
        self.addrs().any(|a| a == ip)
    }
}

/// One IPv6 unicast address of an adapter, as `GetAdaptersAddresses`
/// reports it (only the fields [`select_v6`] needs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct V6Candidate {
    pub addr: Ipv6Addr,
    /// Random suffix: a temporary (privacy) address. Windows sources most
    /// outbound IPv6 from these.
    pub temporary: bool,
    /// Past its preferred lifetime: still valid for existing connections,
    /// not used for new ones.
    pub deprecated: bool,
    /// Seconds; a newer temporary address has a longer one.
    pub preferred_lifetime: u32,
    pub valid_lifetime: u32,
}

/// At most this many IPv6 addresses per link (`v6` plus `v6_other`), so the
/// WinDivert filters stay well inside their size limit. Windows keeps up
/// to about seven days of daily temporaries plus the stable address.
pub const MAX_V6_PER_LINK: usize = 8;
/// Addresses live redirected flows still use are kept beyond
/// [`MAX_V6_PER_LINK`] (review N3), up to this many in all.
pub const MAX_V6_PER_LINK_PINNED: usize = 2 * MAX_V6_PER_LINK;

/// IPv6 addresses in use by live redirected flows (either end of the
/// rewrite). The engine keeps it current; the link monitor never drops one
/// of them from a link while the adapter still has it. A leaf lock.
pub type PinnedV6 = Arc<Mutex<HashSet<Ipv6Addr>>>;

/// Global unicast (2000::/3): routable on the internet. Link-local,
/// unique-local, site-local, multicast and the like are left out: they never
/// reach a server, so there is nothing to redirect.
pub fn is_v6_global(a: Ipv6Addr) -> bool {
    (a.segments()[0] & 0xe000) == 0x2000
}

/// Picks a link's IPv6 addresses: the preferred source (`Link::v6`) and the
/// rest (`Link::v6_other`). Only global unicast addresses count. The
/// preferred source is the non-deprecated temporary address with the
/// longest preferred lifetime (the newest), else the non-deprecated stable
/// one with the longest; `None` if every address is deprecated. Of the
/// rest, non-deprecated ones and then those with the most valid lifetime
/// left are kept, so the total is at most [`MAX_V6_PER_LINK`]; they are
/// returned sorted by address, so the filters built from them only change
/// when the set does.
///
/// `pinned` addresses (used by live redirected flows) are kept first, even
/// past the cap (up to [`MAX_V6_PER_LINK_PINNED`]): dropping one would take
/// it out of the filters and break those flows mid-life (review N3).
pub fn select_v6(cands: &[V6Candidate], pinned: &HashSet<Ipv6Addr>) -> (Option<Ipv6Addr>, Vec<Ipv6Addr>) {
    let mut list: Vec<V6Candidate> = Vec::new();
    for c in cands.iter().filter(|c| is_v6_global(c.addr)) {
        if !list.iter().any(|x| x.addr == c.addr) {
            list.push(*c);
        }
    }
    let best = list
        .iter()
        .filter(|c| !c.deprecated)
        .max_by_key(|c| (c.temporary, c.preferred_lifetime, c.valid_lifetime))
        .map(|c| c.addr);
    let mut rest: Vec<&V6Candidate> = list.iter().filter(|c| Some(c.addr) != best).collect();
    rest.sort_by_key(|c| (!pinned.contains(&c.addr), c.deprecated, std::cmp::Reverse(c.valid_lifetime)));
    let own = usize::from(best.is_some());
    let n_pinned = rest.iter().filter(|c| pinned.contains(&c.addr)).count();
    let room = (MAX_V6_PER_LINK - own).max(n_pinned.min(MAX_V6_PER_LINK_PINNED - own));
    let mut kept: Vec<Ipv6Addr> = rest.into_iter().take(room).map(|c| c.addr).collect();
    kept.sort();
    (best, kept)
}

/// Current and peak download/upload rates of a link, in bits per second.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Throughput {
    pub down_bps: u64,
    pub up_bps: u64,
    /// Highest 1 s download rate seen since the app started. Only a lower
    /// bound on the link's capacity: an idle link shows 0.
    pub max_seen_down_bps: u64,
    /// The link has carried sustained traffic ([`MEASURED_AFTER`] busy
    /// samples, see [`RateTracker::sample`]), so `max_seen_down_bps` is taken
    /// as its capacity. Until then the capacity counts as unknown, not as slow.
    pub measured: bool,
    /// Receive link speed the adapter reports; 0 if unknown. An upper bound
    /// on capacity, never an estimate (Wi-Fi reports its radio rate).
    pub link_speed_bps: u64,
    /// Bytes that Windows has counted, both ways, since the adapter appeared.
    pub total_bytes: u64,
}

/// A 1 s download sample at or above this counts as the link being busy.
pub const BUSY_BPS: u64 = 2_000_000;
/// On a non-default link, a sample at or above this and at
/// [`PLATEAU_PCT`]% or more of the link's peak is busy too: the link is
/// running at its own ceiling, however low that is.
pub const PLATEAU_FLOOR_BPS: u64 = 100_000;
pub const PLATEAU_PCT: u64 = 80;
/// Busy samples after which a link's peak rate counts as measured.
pub const MEASURED_AFTER: u32 = 5;

/// Turns per-link octet counters, sampled about once a second, into
/// [`Throughput`]s. Pure: the counters and the time are passed in.
#[derive(Default)]
pub struct RateTracker {
    links: HashMap<LinkId, RateState>,
}

struct RateState {
    rx: u64,
    tx: u64,
    at: Instant,
    max_down: u64,
    busy: u32,
}

impl RateTracker {
    pub fn new() -> RateTracker {
        RateTracker::default()
    }

    /// Forgets what was learned about `id` (peak, busy samples, counters).
    /// For a link that went down or changed address: it may now be on
    /// another network. Otherwise the peak only ever rises.
    pub fn forget(&mut self, id: &LinkId) {
        self.links.remove(id);
    }

    /// Forgets every link in `old` that is gone from `new`, went down, or
    /// changed address or interface index (a new index is a new interface,
    /// with counters of its own: review R7).
    pub fn forget_changed(&mut self, old: &[Link], new: &[Link]) {
        for o in old {
            let same = new.iter().any(|n| {
                n.id == o.id
                    && n.usable() == o.usable()
                    && n.if_index == o.if_index
                    && n.v4 == o.v4
                    && n.v6 == o.v6
                    && n.v6_other == o.v6_other
            });
            if !same || !o.usable() {
                self.forget(&o.id);
            }
        }
    }

    /// One sample of `id`'s counters (`rx`/`tx` octets) at `at`, with the
    /// adapter's reported receive speed (0 or `u64::MAX`: unknown).
    ///
    /// A sample is busy at [`BUSY_BPS`] or more. On a link that is not the
    /// Windows default (`is_default` false) it is also busy at its plateau:
    /// at least [`PLATEAU_PCT`]% of the peak seen and [`PLATEAU_FLOOR_BPS`].
    /// Such a link only carries the flows LanControl sends there (and sockets
    /// bound to it), so sustained traffic at its own ceiling is a measurement,
    /// and a slow saturated tether is learned as slow. The default link also
    /// carries every other program's background traffic, which says nothing
    /// about its capacity, so there only the absolute level counts.
    pub fn sample(
        &mut self,
        id: &LinkId,
        rx: u64,
        tx: u64,
        link_speed: u64,
        is_default: bool,
        at: Instant,
    ) -> Throughput {
        let (down, up) = match self.links.get(id) {
            Some(prev) => {
                let secs = at.saturating_duration_since(prev.at).as_secs_f64().max(0.001);
                // New < old means the counters were reset: delta 0.
                let d = rx.saturating_sub(prev.rx) as f64 * 8.0 / secs;
                let u = tx.saturating_sub(prev.tx) as f64 * 8.0 / secs;
                (d as u64, u as u64)
            }
            None => (0, 0),
        };
        let st = self
            .links
            .entry(id.clone())
            .or_insert(RateState { rx, tx, at, max_down: 0, busy: 0 });
        st.rx = rx;
        st.tx = tx;
        st.at = at;
        st.max_down = st.max_down.max(down);
        let plateau = !is_default
            && down >= PLATEAU_FLOOR_BPS
            && u128::from(down) * 100 >= u128::from(st.max_down) * u128::from(PLATEAU_PCT);
        if down >= BUSY_BPS || plateau {
            st.busy = st.busy.saturating_add(1);
        }
        Throughput {
            down_bps: down,
            up_bps: up,
            max_seen_down_bps: st.max_down,
            measured: st.busy >= MEASURED_AFTER,
            link_speed_bps: if link_speed == u64::MAX { 0 } else { link_speed },
            total_bytes: rx.saturating_add(tx),
        }
    }
}

const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const IF_TYPE_IEEE80211: u32 = 71;
const IF_TYPE_TUNNEL: u32 = 131;

/// Guess what kind of adapter this is from its IANA ifType and description.
pub fn classify(if_type: u32, description: &str) -> LinkKind {
    if if_type == IF_TYPE_IEEE80211 {
        return LinkKind::WiFi;
    }
    let d = description.to_lowercase();
    const TETHER_HINTS: [&str; 7] = [
        "rndis",
        "remote ndis",
        "apple mobile device",
        "iphone",
        "android",
        "usb tether",
        "mobile broadband",
    ];
    if TETHER_HINTS.iter().any(|h| d.contains(h)) {
        return LinkKind::Tether;
    }
    if if_type == IF_TYPE_ETHERNET_CSMACD {
        LinkKind::Ethernet
    } else {
        LinkKind::Other
    }
}

/// Events produced by [`spawn_monitor`].
#[derive(Clone, Debug)]
pub enum LinkEvent {
    /// The set of links (or any of their fields) changed.
    Changed(Vec<Link>),
    /// Current rates for every known link.
    Throughput(HashMap<LinkId, Throughput>),
}

/// List all usable-looking adapters (loopback and tunnels skipped).
pub fn enumerate(pinned: &HashSet<Ipv6Addr>) -> windows::core::Result<Vec<Link>> {
    let mut links = sys::adapters(pinned)?;
    let default_index = sys::best_interface_v4(Ipv4Addr::new(1, 1, 1, 1));
    for l in &mut links {
        l.is_default = default_index == Some(l.if_index);
    }
    Ok(links)
}

/// The adapter's interface index: the IPv4 one, or for an IPv6-only
/// adapter (whose IPv4 index is 0) the IPv6 one (review #13).
fn if_index(v4: u32, v6: u32) -> u32 {
    if v4 != 0 { v4 } else { v6 }
}

fn is_apipa(a: Ipv4Addr) -> bool {
    a.octets()[0] == 169 && a.octets()[1] == 254
}

fn is_v6_link_local(a: Ipv6Addr) -> bool {
    (a.segments()[0] & 0xffc0) == 0xfe80
}

/// Start the monitor thread. It sends `Changed` at once, then on every
/// (debounced) change, plus `Throughput` once a second. It exits when `tx`'s
/// receiver is dropped.
pub fn spawn_monitor(tx: Sender<LinkEvent>, pinned: PinnedV6) -> JoinHandle<()> {
    std::thread::spawn(move || monitor_loop(tx, pinned))
}

/// The link list to send, if it differs from the last one sent (a change
/// notification that changed nothing we track is not passed on).
fn to_send(last_sent: &mut Option<Vec<Link>>, links: &[Link]) -> Option<Vec<Link>> {
    if last_sent.as_deref() == Some(links) {
        return None;
    }
    *last_sent = Some(links.to_vec());
    Some(links.to_vec())
}

/// Without change notifications the monitor re-reads the adapters this often.
const POLL_EVERY: Duration = Duration::from_secs(5);

fn monitor_loop(tx: Sender<LinkEvent>, pinned: PinnedV6) {
    const DEBOUNCE: Duration = Duration::from_millis(500);
    const TP_EVERY: Duration = Duration::from_secs(1);

    let (tick_tx, tick_rx) = crossbeam_channel::unbounded::<()>();
    let guard = sys::Notifications::register(tick_tx);
    // Review #13: if Windows would not notify us, poll instead of missing
    // every change.
    let polling = !guard.complete();
    if polling {
        crate::log_warn!("link change notifications unavailable; re-reading adapters every {} s", POLL_EVERY.as_secs());
    }
    let mut next_poll = Instant::now() + POLL_EVERY;

    let mut last_sent: Option<Vec<Link>> = None;
    let mut links: Vec<Link> = Vec::new();
    let mut change_due: Option<Instant> = Some(Instant::now());
    let mut next_tp = Instant::now() + TP_EVERY;
    let mut rates = RateTracker::new();

    loop {
        let now = Instant::now();
        let wake = change_due.map_or(next_tp, |d| d.min(next_tp));
        match tick_rx.recv_timeout(wake.saturating_duration_since(now)) {
            Ok(()) => {
                if change_due.is_none() {
                    change_due = Some(Instant::now() + DEBOUNCE);
                }
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let now = Instant::now();
        if change_due.is_some_and(|d| now >= d) {
            change_due = None;
            let keep = pinned.lock().unwrap_or_else(|e| e.into_inner()).clone();
            match enumerate(&keep) {
                Ok(list) => {
                    rates.forget_changed(&links, &list);
                    links = list;
                    if let Some(l) = to_send(&mut last_sent, &links)
                        && tx.send(LinkEvent::Changed(l)).is_err()
                    {
                        return;
                    }
                }
                // Retry shortly rather than staying stale.
                Err(_) => change_due = Some(now + Duration::from_secs(1)),
            }
        }
        if polling && now >= next_poll {
            next_poll = now + POLL_EVERY;
            change_due.get_or_insert(now);
        }
        if now >= next_tp {
            next_tp = now + TP_EVERY;
            let mut out = HashMap::new();
            for l in &links {
                let Some((rx, txo, speed)) = sys::octets(l.if_index) else { continue };
                out.insert(l.id.clone(), rates.sample(&l.id, rx, txo, speed, l.is_default, Instant::now()));
            }
            if tx.send(LinkEvent::Throughput(out)).is_err() {
                return;
            }
        }
    }
}

/// All raw Windows calls live here.
mod sys {
    use super::*;
    use windows::Win32::Foundation::{
        ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, ERROR_SUCCESS, HANDLE, NO_ERROR, WIN32_ERROR,
    };
    use windows::Win32::NetworkManagement::IpHelper::*;
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, IpDadStateDeprecated, IpDadStatePreferred, IpSuffixOriginRandom, SOCKADDR,
        SOCKADDR_IN, SOCKADDR_IN6, SOCKET_ADDRESS,
    };

    /// Read the sockaddr inside a SOCKET_ADDRESS as an IP address.
    fn sockaddr_ip(sa: &SOCKET_ADDRESS) -> Option<IpAddr> {
        if sa.lpSockaddr.is_null() {
            return None;
        }
        // SAFETY: lpSockaddr is non-null and points to a sockaddr owned by the
        // adapter buffer, which outlives this call; the family field says which
        // concrete struct it is, and iSockaddrLength covers it.
        unsafe {
            let family = (*sa.lpSockaddr).sa_family;
            if family == AF_INET && sa.iSockaddrLength as usize >= size_of::<SOCKADDR_IN>() {
                let p = sa.lpSockaddr as *const SOCKADDR_IN;
                let b = (*p).sin_addr.S_un.S_addr.to_ne_bytes();
                Some(IpAddr::V4(Ipv4Addr::from(b)))
            } else if family == AF_INET6
                && sa.iSockaddrLength as usize >= size_of::<SOCKADDR_IN6>()
            {
                let p = sa.lpSockaddr as *const SOCKADDR_IN6;
                Some(IpAddr::V6(Ipv6Addr::from((*p).sin6_addr.u.Byte)))
            } else {
                None
            }
        }
    }

    /// SAFETY contract: `p` is null or a PWSTR into a live adapter buffer.
    unsafe fn pwstr_to_string(p: windows::core::PWSTR) -> String {
        if p.is_null() {
            return String::new();
        }
        // SAFETY: per the contract, p is a valid NUL-terminated wide string.
        unsafe { p.to_string().unwrap_or_default() }
    }

    pub fn adapters(pinned: &HashSet<Ipv6Addr>) -> windows::core::Result<Vec<Link>> {
        let flags = GAA_FLAG_INCLUDE_GATEWAYS;
        // u64 backing keeps the buffer 8-byte aligned for IP_ADAPTER_ADDRESSES.
        let mut size: u32 = 16 * 1024;
        let mut buf: Vec<u64>;
        let mut tries = 0;
        loop {
            tries += 1;
            buf = vec![0u64; (size as usize).div_ceil(8)];
            // SAFETY: buf is at least `size` bytes and writable; size is updated
            // by the call when the buffer is too small.
            let rc = unsafe {
                GetAdaptersAddresses(
                    AF_UNSPEC.0 as u32,
                    flags,
                    None,
                    Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                    &mut size,
                )
            };
            // The list can grow between calls; a few retries are plenty
            // (review #13: never loop for ever).
            if rc == ERROR_BUFFER_OVERFLOW.0 && tries < 5 {
                continue;
            }
            // No adapters at all (review #12): an empty list, not an error,
            // so "no links" reaches the UI.
            if rc == ERROR_NO_DATA.0 {
                return Ok(Vec::new());
            }
            if rc != ERROR_SUCCESS.0 {
                return Err(windows::core::Error::from(WIN32_ERROR(rc)));
            }
            break;
        }
        let mut out = Vec::new();
        let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            // SAFETY: cur is the head of, or a Next link within, the list the
            // OS just wrote into `buf`, which stays alive for this loop.
            let a = unsafe { &*cur };
            cur = a.Next;
            if let Some(l) = link_from(a, pinned) {
                out.push(l);
            }
        }
        Ok(out)
    }

    fn link_from(a: &IP_ADAPTER_ADDRESSES_LH, pinned: &HashSet<Ipv6Addr>) -> Option<Link> {
        let if_type = a.IfType;
        if if_type == super::IF_TYPE_SOFTWARE_LOOPBACK || if_type == super::IF_TYPE_TUNNEL {
            return None;
        }
        // SAFETY: string pointers come from the live adapter buffer.
        let (guid, name, desc) = unsafe {
            (
                if a.AdapterName.is_null() {
                    String::new()
                } else {
                    a.AdapterName.to_string().unwrap_or_default()
                },
                pwstr_to_string(a.FriendlyName),
                pwstr_to_string(a.Description),
            )
        };
        if guid.is_empty() {
            return None;
        }
        let mut v4 = None;
        let mut v4_prefix = 0;
        let mut v6: Vec<V6Candidate> = Vec::new();
        let mut u = a.FirstUnicastAddress;
        while !u.is_null() {
            // SAFETY: list node inside the live adapter buffer.
            let ua = unsafe { &*u };
            u = ua.Next;
            match sockaddr_ip(&ua.Address) {
                Some(IpAddr::V4(ip)) if v4.is_none() && !is_apipa(ip) => {
                    v4 = Some(ip);
                    v4_prefix = ua.OnLinkPrefixLength;
                }
                // Tentative, duplicate and invalid addresses carry no traffic.
                Some(IpAddr::V6(ip))
                    if !is_v6_link_local(ip)
                        && (ua.DadState == IpDadStatePreferred || ua.DadState == IpDadStateDeprecated) =>
                {
                    v6.push(V6Candidate {
                        addr: ip,
                        temporary: ua.SuffixOrigin == IpSuffixOriginRandom,
                        deprecated: ua.DadState == IpDadStateDeprecated,
                        preferred_lifetime: ua.PreferredLifetime,
                        valid_lifetime: ua.ValidLifetime,
                    });
                }
                _ => {}
            }
        }
        let (v6, v6_other) = select_v6(&v6, pinned);
        Some(Link {
            id: LinkId(guid),
            name,
            kind: classify(if_type, &desc),
            // SAFETY: reading a plain u32 from the union is always valid;
            // the IfIndex arm is the one populated by GetAdaptersAddresses.
            if_index: super::if_index(unsafe { a.Anonymous1.Anonymous.IfIndex }, a.Ipv6IfIndex),
            v4,
            v4_prefix,
            v6,
            v6_other,
            has_gateway: !a.FirstGatewayAddress.is_null(),
            up: a.OperStatus == IfOperStatusUp,
            is_default: false,
        })
    }

    /// Interface index Windows would use to reach `dest`, if routable.
    pub fn best_interface_v4(dest: Ipv4Addr) -> Option<u32> {
        let mut sa = SOCKADDR_IN { sin_family: AF_INET, ..Default::default() };
        sa.sin_addr.S_un.S_addr = u32::from_ne_bytes(dest.octets());
        let mut idx: u32 = 0;
        // SAFETY: sa is a valid SOCKADDR_IN living across the call, passed as a
        // SOCKADDR pointer as the API requires; idx is a valid out pointer.
        let rc = unsafe {
            GetBestInterfaceEx(&sa as *const SOCKADDR_IN as *const SOCKADDR, &mut idx)
        };
        (rc == NO_ERROR.0).then_some(idx)
    }

    /// (in octets, out octets, receive link speed in bit/s) for an
    /// interface index.
    pub fn octets(if_index: u32) -> Option<(u64, u64, u64)> {
        let mut row = MIB_IF_ROW2 { InterfaceIndex: if_index, ..Default::default() };
        // SAFETY: row is a valid zero-initialised MIB_IF_ROW2 with the index set.
        let rc = unsafe { GetIfEntry2(&mut row) };
        (rc == NO_ERROR).then_some((row.InOctets, row.OutOctets, row.ReceiveLinkSpeed))
    }

    /// Callback context: leaked box holding the tick sender, reclaimed only
    /// after the registrations are cancelled (which waits for in-flight calls).
    struct Ctx(Sender<()>);

    unsafe extern "system" fn on_interface_change(
        ctx: *const core::ffi::c_void,
        _row: *const MIB_IPINTERFACE_ROW,
        _kind: MIB_NOTIFICATION_TYPE,
    ) {
        // SAFETY: ctx is the leaked Ctx from `register`, alive until cancel.
        let ctx = unsafe { &*(ctx as *const Ctx) };
        let _ = ctx.0.send(());
    }

    unsafe extern "system" fn on_address_change(
        ctx: *const core::ffi::c_void,
        _row: *const MIB_UNICASTIPADDRESS_ROW,
        _kind: MIB_NOTIFICATION_TYPE,
    ) {
        // SAFETY: as above.
        let ctx = unsafe { &*(ctx as *const Ctx) };
        let _ = ctx.0.send(());
    }

    /// Live registrations; cancels them on drop.
    pub struct Notifications {
        ctx: *mut Ctx,
        iface: HANDLE,
        addr: HANDLE,
    }

    impl Notifications {
        pub fn register(tick: Sender<()>) -> Notifications {
            let ctx = Box::into_raw(Box::new(Ctx(tick)));
            let mut iface = HANDLE::default();
            let mut addr = HANDLE::default();
            // SAFETY: ctx is a valid leaked pointer that outlives the
            // registrations (freed in Drop after cancelling); the handle
            // out-pointers are valid locals. If registration fails the handle
            // stays null and Drop skips it; `complete` reports it so the
            // monitor polls instead.
            unsafe {
                let r1 = NotifyIpInterfaceChange(
                    AF_UNSPEC,
                    Some(on_interface_change),
                    Some(ctx as *const core::ffi::c_void),
                    0,
                    &mut iface,
                );
                let r2 = NotifyUnicastIpAddressChange(
                    AF_UNSPEC,
                    Some(on_address_change),
                    Some(ctx as *const core::ffi::c_void),
                    0,
                    &mut addr,
                );
                if r1 != NO_ERROR {
                    iface = HANDLE::default();
                }
                if r2 != NO_ERROR {
                    addr = HANDLE::default();
                }
            }
            Notifications { ctx, iface, addr }
        }

        /// Both registrations are live.
        pub fn complete(&self) -> bool {
            !self.iface.is_invalid() && !self.addr.is_invalid()
        }
    }

    impl Drop for Notifications {
        fn drop(&mut self) {
            // SAFETY: handles are either null (skipped) or from the Notify*
            // calls above; CancelMibChangeNotify2 blocks until callbacks in
            // flight finish, after which freeing ctx cannot race a callback.
            unsafe {
                if !self.iface.is_invalid() {
                    let _ = CancelMibChangeNotify2(self.iface);
                }
                if !self.addr.is_invalid() {
                    let _ = CancelMibChangeNotify2(self.addr);
                }
                drop(Box::from_raw(self.ctx));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net_link(id: &str, if_index: u32) -> Link {
        Link {
            id: LinkId(id.into()),
            name: id.into(),
            kind: LinkKind::Other,
            if_index,
            v4: Some(Ipv4Addr::new(10, 0, 0, 2)),
            v4_prefix: 0,
            v6: None,
            v6_other: Vec::new(),
            has_gateway: true,
            up: true,
            is_default: false,
        }
    }

    #[test]
    fn a_new_interface_index_forgets_the_peak() {
        // Review R7: same id and addresses, new interface (driver reload).
        let id = LinkId("{L}".into());
        let t0 = Instant::now();
        let mut r = RateTracker::new();
        r.sample(&id, 0, 0, 0, false, t0);
        r.sample(&id, 10_000_000, 0, 0, false, t0 + Duration::from_secs(1));
        let (a, b) = (net_link("{L}", 7), net_link("{L}", 9));
        r.forget_changed(std::slice::from_ref(&a), std::slice::from_ref(&a));
        assert!(r.links.contains_key(&id), "unchanged: kept");
        r.forget_changed(&[a], &[b]);
        assert!(!r.links.contains_key(&id), "new index: forgotten");
    }

    #[test]
    fn v6_only_adapters_use_their_v6_interface_index() {
        assert_eq!(if_index(12, 12), 12);
        assert_eq!(if_index(0, 15), 15);
        assert_eq!(if_index(7, 0), 7);
    }

    #[test]
    fn apipa_and_v6_link_local_are_recognised() {
        assert!(is_apipa(Ipv4Addr::new(169, 254, 3, 4)));
        assert!(!is_apipa(Ipv4Addr::new(169, 253, 3, 4)));
        assert!(!is_apipa(Ipv4Addr::new(192, 168, 1, 2)));
        assert!(is_v6_link_local("fe80::1".parse().unwrap()));
        assert!(is_v6_link_local("febf::1".parse().unwrap()));
        assert!(!is_v6_link_local("fec0::1".parse().unwrap()));
        assert!(!is_v6_link_local("2001:db8::1".parse().unwrap()));
    }

    #[test]
    fn an_unchanged_link_list_is_not_sent_again() {
        let mut last = None;
        let l = vec![net_link("{A}", 1)];
        assert_eq!(to_send(&mut last, &l), Some(l.clone()));
        assert_eq!(to_send(&mut last, &l), None);
        let mut l2 = l.clone();
        l2[0].up = false;
        assert_eq!(to_send(&mut last, &l2), Some(l2.clone()));
        assert_eq!(to_send(&mut last, &[]), Some(vec![]), "no links at all is a change too");
    }

    #[test]
    fn wifi_type_is_wifi() {
        assert_eq!(classify(71, "Intel Wi-Fi 6 AX201"), LinkKind::WiFi);
    }

    #[test]
    fn rndis_is_tether() {
        assert_eq!(classify(6, "Remote NDIS based Internet Sharing Device"), LinkKind::Tether);
    }

    #[test]
    fn plain_ethernet() {
        assert_eq!(classify(6, "Intel Ethernet"), LinkKind::Ethernet);
    }

    #[test]
    fn apple_device_is_tether() {
        assert_eq!(classify(6, "Apple Mobile Device Ethernet"), LinkKind::Tether);
    }

    #[test]
    fn unknown_is_other() {
        assert_eq!(classify(131, "Teredo"), LinkKind::Other);
    }

    fn v6c(addr: &str, temporary: bool, deprecated: bool, preferred: u32, valid: u32) -> V6Candidate {
        V6Candidate {
            addr: addr.parse().unwrap(),
            temporary,
            deprecated,
            preferred_lifetime: preferred,
            valid_lifetime: valid,
        }
    }

    fn a6(s: &str) -> Ipv6Addr {
        s.parse().unwrap()
    }

    fn none() -> HashSet<Ipv6Addr> {
        HashSet::new()
    }

    #[test]
    fn v6_prefers_the_newest_temporary_address() {
        let (best, rest) = select_v6(&[
            v6c("2001:db8::1", false, false, 600_000, 2_000_000), // stable
            v6c("2001:db8::aaaa", true, false, 3_000, 500_000), // older temporary
            v6c("2001:db8::bbbb", true, false, 80_000, 600_000), // newest temporary
        ], &none());
        assert_eq!(best, Some(a6("2001:db8::bbbb")));
        assert_eq!(rest, vec![a6("2001:db8::1"), a6("2001:db8::aaaa")]);
    }

    #[test]
    fn v6_falls_back_to_the_stable_address() {
        let (best, rest) = select_v6(&[
            v6c("2001:db8::aaaa", true, true, 0, 400_000), // deprecated temporary
            v6c("2001:db8::1", false, false, 600_000, 2_000_000),
        ], &none());
        assert_eq!(best, Some(a6("2001:db8::1")));
        // The deprecated one is still matched (existing connections), never chosen.
        assert_eq!(rest, vec![a6("2001:db8::aaaa")]);
    }

    #[test]
    fn v6_never_picks_a_deprecated_source() {
        let (best, rest) = select_v6(&[v6c("2001:db8::aaaa", true, true, 0, 400_000)], &none());
        assert_eq!(best, None);
        assert_eq!(rest, vec![a6("2001:db8::aaaa")]);
    }

    #[test]
    fn v6_ignores_non_global_addresses() {
        let (best, rest) = select_v6(&[
            v6c("fe80::1", false, false, 9, 9),
            v6c("fd00::1", true, false, 9, 9), // unique-local
            v6c("fec0::1", false, false, 9, 9), // site-local
            v6c("ff02::1", false, false, 9, 9),
            v6c("::1", false, false, 9, 9),
        ], &none());
        assert_eq!((best, rest), (None, vec![]));
        assert!(is_v6_global(a6("2a02:1234::1")));
        assert!(is_v6_global(a6("3fff::1")));
        assert!(!is_v6_global(a6("4000::1")));
    }

    #[test]
    fn v6_dedupes_and_caps_the_list() {
        let mut cands = vec![v6c("2001:db8::1", false, false, 600_000, 2_000_000)];
        cands.push(cands[0]);
        for i in 0..12u32 {
            cands.push(v6c(&format!("2001:db8::{:x}", 0x100 + i), true, i > 0, 0, 10_000 + i));
        }
        let (best, rest) = select_v6(&cands, &none());
        // The only non-deprecated temporary is the first one.
        assert_eq!(best, Some(a6("2001:db8::100")));
        // The stable one (not deprecated), then the six deprecated ones with
        // the most valid lifetime left, sorted by address.
        let want: Vec<Ipv6Addr> =
            ["::1", "::106", "::107", "::108", "::109", "::10a", "::10b"].iter().map(|s| a6(&format!("2001:db8{s}"))).collect();
        assert_eq!(rest, want);
        assert_eq!(rest.len(), MAX_V6_PER_LINK - 1);
    }

    #[test]
    fn v6_keeps_addresses_live_redirected_flows_use_past_the_cap() {
        // Review N3: 12 temporaries, two old ones still carrying redirected
        // flows. Without pinning, both fall off the list.
        let mut cands = vec![v6c("2001:db8::1", false, false, 600_000, 2_000_000)];
        for i in 0..12u32 {
            cands.push(v6c(&format!("2001:db8::{:x}", 0x100 + i), true, i > 0, 0, 10_000 + i));
        }
        let old: HashSet<Ipv6Addr> = [a6("2001:db8::101"), a6("2001:db8::102")].into();
        let (_, unpinned) = select_v6(&cands, &none());
        assert!(old.iter().all(|a| !unpinned.contains(a)));
        let (best, rest) = select_v6(&cands, &old);
        assert_eq!(best, Some(a6("2001:db8::100")));
        assert!(old.iter().all(|a| rest.contains(a)), "{rest:?}");
        assert_eq!(rest.len(), MAX_V6_PER_LINK - 1, "pinned ones take the place of others while there is room");
        // Many pinned: all kept up to the hard limit.
        let many: HashSet<Ipv6Addr> = (0..12u32).map(|i| a6(&format!("2001:db8::{:x}", 0x100 + i))).collect();
        let (_, rest) = select_v6(&cands, &many);
        assert_eq!(rest.len(), 11, "every pinned one besides the preferred");
        assert!(rest.len() < MAX_V6_PER_LINK_PINNED);
        // A pinned address the adapter no longer has is not invented.
        let gone: HashSet<Ipv6Addr> = [a6("2001:db8::dead")].into();
        assert!(!select_v6(&cands, &gone).1.contains(&a6("2001:db8::dead")));
    }

    #[test]
    fn rate_tracker_measures_only_after_sustained_traffic() {
        let id = LinkId("{L}".into());
        let t0 = Instant::now();
        let sec = |n: u64| t0 + Duration::from_secs(n);
        let mut r = RateTracker::new();
        let first = r.sample(&id, 1_000, 0, 1_000_000_000, true, sec(0));
        assert_eq!((first.down_bps, first.max_seen_down_bps, first.measured), (0, 0, false));
        assert_eq!(first.link_speed_bps, 1_000_000_000);
        // 1 MB/s = 8 Mbit/s, busy; one spike is not a measurement.
        let mut rx = 1_000;
        let mut last = first;
        for n in 1..MEASURED_AFTER as u64 {
            rx += 1_000_000;
            last = r.sample(&id, rx, 0, 0, true, sec(n));
            assert_eq!(last.down_bps, 8_000_000);
            assert!(!last.measured, "after {n} busy samples");
        }
        assert_eq!(last.link_speed_bps, 0);
        // Idle samples do not count, nor do they lower the peak.
        let idle = r.sample(&id, rx, 0, u64::MAX, true, sec(MEASURED_AFTER as u64));
        assert_eq!((idle.down_bps, idle.max_seen_down_bps, idle.measured), (0, 8_000_000, false));
        assert_eq!(idle.link_speed_bps, 0, "u64::MAX means unknown");
        rx += 1_000_000;
        let m = r.sample(&id, rx, 0, 0, true, sec(MEASURED_AFTER as u64 + 1));
        assert!(m.measured);
        assert_eq!(m.max_seen_down_bps, 8_000_000);
        // A counter reset reads as no traffic, not a huge delta.
        let reset = r.sample(&id, 0, 0, 0, true, sec(MEASURED_AFTER as u64 + 2));
        assert_eq!(reset.down_bps, 0);
        assert!(reset.measured);
    }

    #[test]
    fn rate_tracker_peak_only_rises_until_the_link_changes() {
        let id = LinkId("{T}".into());
        let t0 = Instant::now();
        let mut r = RateTracker::new();
        let mut rx = 0;
        r.sample(&id, rx, 0, 0, false, t0);
        let t = steady_other(&mut r, &id, &mut rx, 500_000, t0, 1, 10);
        assert!(t.measured);
        // A bulk flow lifts a measured peak; idle seconds never lower it.
        let t = steady_other(&mut r, &id, &mut rx, 50_000_000, t0, 11, 1);
        assert_eq!(t.max_seen_down_bps, 50_000_000);
        let t = steady_other(&mut r, &id, &mut rx, 0, t0, 12, 5);
        assert_eq!((t.max_seen_down_bps, t.measured), (50_000_000, true));

        // An address change (or the link going down) starts over.
        let mk = |v4: [u8; 4], up: bool| Link {
            id: id.clone(),
            name: "T".into(),
            kind: LinkKind::Tether,
            if_index: 9,
            v4: Some(Ipv4Addr::from(v4)),
            v4_prefix: 0,
            v6: None,
            v6_other: Vec::new(),
            has_gateway: true,
            up,
            is_default: false,
        };
        let a = mk([172, 20, 10, 2], true);
        r.forget_changed(std::slice::from_ref(&a), std::slice::from_ref(&a));
        let t = steady_other(&mut r, &id, &mut rx, 0, t0, 17, 1);
        assert_eq!(t.max_seen_down_bps, 50_000_000, "unchanged link: kept");
        r.forget_changed(std::slice::from_ref(&a), &[mk([172, 20, 10, 3], true)]);
        let t = r.sample(&id, rx, 0, 0, false, t0 + Duration::from_secs(18));
        assert_eq!((t.max_seen_down_bps, t.measured), (0, false), "new address: forgotten");
        steady_other(&mut r, &id, &mut rx, 8_000_000, t0, 19, 1);
        r.forget_changed(std::slice::from_ref(&a), &[mk([172, 20, 10, 2], false)]);
        let t = r.sample(&id, rx, 0, 0, false, t0 + Duration::from_secs(21));
        assert_eq!(t.max_seen_down_bps, 0, "went down: forgotten");
        r.forget_changed(&[a], &[]);
    }

    #[test]
    fn rate_tracker_background_below_busy_never_measures_the_default_link() {
        let id = LinkId("{L}".into());
        let t0 = Instant::now();
        let mut r = RateTracker::new();
        let mut rx = 0;
        let mut t = r.sample(&id, rx, 0, 0, true, t0);
        for n in 1..60 {
            rx += 100_000; // 0.8 Mbit/s
            t = r.sample(&id, rx, 0, 0, true, t0 + Duration::from_secs(n));
        }
        assert!(!t.measured);
        assert_eq!(t.max_seen_down_bps, 800_000);
    }

    /// `n` one-second samples at a steady `bps` on a non-default link.
    fn steady_other(r: &mut RateTracker, id: &LinkId, rx: &mut u64, bps: u64, t0: Instant, from: u64, n: u64) -> Throughput {
        let mut t = Throughput::default();
        for s in from..from + n {
            *rx += bps / 8;
            t = r.sample(id, *rx, 0, 0, false, t0 + Duration::from_secs(s));
        }
        t
    }

    #[test]
    fn rate_tracker_measures_a_slow_non_default_link_at_its_plateau() {
        let id = LinkId("{T}".into());
        let t0 = Instant::now();
        let mut r = RateTracker::new();
        let mut rx = 0;
        r.sample(&id, rx, 0, 0, false, t0);
        let t = steady_other(&mut r, &id, &mut rx, 1_500_000, t0, 1, u64::from(MEASURED_AFTER) - 1);
        assert!(!t.measured);
        let t = steady_other(&mut r, &id, &mut rx, 1_500_000, t0, u64::from(MEASURED_AFTER), 1);
        assert!(t.measured, "{MEASURED_AFTER} samples at its ceiling");
        assert_eq!(t.max_seen_down_bps, 1_500_000);
    }

    #[test]
    fn rate_tracker_plateau_needs_samples_near_the_peak_and_above_the_floor() {
        let id = LinkId("{T}".into());
        let t0 = Instant::now();
        let mut r = RateTracker::new();
        let mut rx = 0;
        r.sample(&id, rx, 0, 0, false, t0);
        // One 1.6 Mbit/s spike, then 0.8 Mbit/s: half the peak, not a plateau.
        steady_other(&mut r, &id, &mut rx, 1_600_000, t0, 1, 1);
        let t = steady_other(&mut r, &id, &mut rx, 800_000, t0, 2, 20);
        assert!(!t.measured);
        // A trickle under the floor never measures, steady as it is.
        let mut r = RateTracker::new();
        let mut rx = 0;
        r.sample(&id, rx, 0, 0, false, t0);
        let t = steady_other(&mut r, &id, &mut rx, 80_000, t0, 1, 30);
        assert!(!t.measured);
    }

    #[test]
    fn link_addrs_and_has_addr_cover_every_address() {
        let l = Link {
            id: LinkId("{X}".into()),
            name: "x".into(),
            kind: LinkKind::Ethernet,
            if_index: 1,
            v4: Some(Ipv4Addr::new(10, 0, 0, 2)),
            v4_prefix: 0,
            v6: Some(a6("2001:db8::bbbb")),
            v6_other: vec![a6("2001:db8::1")],
            has_gateway: true,
            up: true,
            is_default: false,
        };
        let all: Vec<IpAddr> = l.addrs().collect();
        assert_eq!(all, vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), "2001:db8::bbbb".parse().unwrap(), "2001:db8::1".parse().unwrap()]);
        assert!(l.has_addr("2001:db8::1".parse().unwrap()));
        assert!(!l.has_addr("2001:db8::2".parse().unwrap()));
        assert_eq!(l.addr_for("::".parse().unwrap()), Some("2001:db8::bbbb".parse().unwrap()));
    }

    // Depend on the live machine: needs at least one connected adapter.
    #[test]
    fn enumerate_lists_adapters_with_at_most_one_default() {
        let links = enumerate(&HashSet::new()).expect("enumerate");
        for l in &links {
            println!("{l:?}");
        }
        // Offline (no route to the internet) there is no default link, so
        // only check what holds either way (review #13).
        assert!(links.iter().filter(|l| l.is_default).count() <= 1);
        assert!(links.iter().all(|l| !l.id.0.is_empty()));
    }

    #[test]
    fn monitor_sends_changed_first_and_stops_when_receiver_dropped() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let h = spawn_monitor(tx, PinnedV6::default());
        let first = rx.recv_timeout(Duration::from_secs(5)).expect("event");
        assert!(matches!(first, LinkEvent::Changed(_)));
        let tp = rx.recv_timeout(Duration::from_secs(5)).expect("throughput");
        assert!(matches!(tp, LinkEvent::Throughput(_)));
        drop(rx);
        h.join().expect("monitor exits");
    }
}
