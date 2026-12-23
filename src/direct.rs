//! Routing without the WinDivert driver, for Anti-cheat mode: with entries in
//! Windows' own routing table, as a VPN makes them.
//!
//! The main connection gets two routes that cover every address
//! ([`HALVES_V4`]) and win over Windows' default route. A server that only
//! programs of rules are connected to gets a route of its own through their
//! connection: the TCP table says who is connected to what ([`Direct::poll`]).
//! So a program's first connection to a server still uses the main one, and a
//! server that other programs use too stays there. UDP is never moved, as
//! Windows does not say whom a UDP socket talks to.
//!
//! An open connection keeps its adapter when a route comes or goes.
//!
//! Routes are not persistent: they end with a restart, and while their adapter
//! is down. What is made is first written to a file, so that the next start
//! can remove what a crash left ([`remove_leftovers`]).

use crate::config::{Config, Rule, Target};
use crate::links::{Link, LinkId};
use crate::{log_error, log_info, log_warn};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How often the TCP table is read.
pub const POLL_EVERY: Duration = Duration::from_millis(200);
/// A server keeps its route this long after the last connection to it.
const KEEP: Duration = Duration::from_secs(600);
/// A route that could not be made is tried again after this time.
const RETRY: Duration = Duration::from_secs(60);
const MAX_SERVERS: usize = 512;

const HALVES_V4: [IpAddr; 2] = [IpAddr::V4(Ipv4Addr::UNSPECIFIED), IpAddr::V4(Ipv4Addr::new(128, 0, 0, 0))];
const HALVES_V6: [IpAddr; 2] =
    [IpAddr::V6(Ipv6Addr::UNSPECIFIED), IpAddr::V6(Ipv6Addr::new(0x8000, 0, 0, 0, 0, 0, 0, 0))];

/// One entry of the routing table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Route {
    pub dest: IpAddr,
    pub prefix: u8,
    pub if_index: u32,
    pub gateway: IpAddr,
}

impl Route {
    fn covers(&self, ip: IpAddr) -> bool {
        match (self.dest, ip) {
            (IpAddr::V4(d), IpAddr::V4(a)) => same_start(u32::from(d).into(), u32::from(a).into(), 32, self.prefix),
            (IpAddr::V6(d), IpAddr::V6(a)) => same_start(u128::from(d), u128::from(a), 128, self.prefix),
            _ => false,
        }
    }

    /// One line of the file of routes made.
    fn to_line(self) -> String {
        format!("{} {} {} {}", self.if_index, self.dest, self.prefix, self.gateway)
    }

    /// Only such routes as this module makes.
    fn from_line(line: &str) -> Option<Route> {
        let mut parts = line.split_whitespace();
        let if_index = parts.next()?.parse().ok()?;
        let dest: IpAddr = parts.next()?.parse().ok()?;
        let prefix = parts.next()?.parse().ok()?;
        let gateway: IpAddr = parts.next()?.parse().ok()?;
        let ours = (prefix == 1 || prefix == whole(dest)) && dest.is_ipv4() == gateway.is_ipv4();
        (ours && parts.next().is_none()).then_some(Route { dest, prefix, if_index, gateway })
    }
}

/// Whether the first `prefix` of `bits` bits are the same.
fn same_start(a: u128, b: u128, bits: u32, prefix: u8) -> bool {
    let rest = bits.saturating_sub(prefix.into());
    rest >= 128 || a >> rest == b >> rest
}

/// The prefix length of a route for one address.
fn whole(ip: IpAddr) -> u8 {
    if ip.is_ipv4() { 32 } else { 128 }
}

/// A TCP connection that is open or being opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Conn {
    pub local: SocketAddr,
    pub remote: SocketAddr,
    pub pid: u32,
    pub open: bool,
}

/// What [`Direct`] needs of Windows; tests have their own.
pub trait Net {
    fn routes(&self) -> Result<Vec<Route>, String>;
    fn add(&mut self, route: &Route) -> Result<(), String>;
    /// Fine if there is no such route.
    fn remove(&mut self, route: &Route) -> Result<(), String>;
    fn connections(&self) -> Vec<Conn>;
    fn program(&mut self, pid: u32) -> Option<PathBuf>;
    /// Closes an IPv4 connection.
    fn close(&mut self, conn: &Conn) -> bool;
}

struct Server {
    link: LinkId,
    used: Instant,
}

pub struct Direct<N: Net> {
    net: N,
    /// Where the routes made are written to.
    file: PathBuf,
    rules: Config,
    links: Vec<Link>,
    /// The chosen main connection could not be set.
    main_failed: bool,
    /// The table's entries that are not ours, as last read.
    others: Vec<Route>,
    /// Servers that go out another connection than the main one.
    servers: HashMap<IpAddr, Server>,
    failed: HashMap<IpAddr, Instant>,
    made: HashSet<Route>,
    /// Connections already closed, or that could not be.
    closed: HashSet<Conn>,
}

impl<N: Net> Direct<N> {
    pub fn new(net: N, file: PathBuf) -> Direct<N> {
        Direct {
            net,
            file,
            rules: Config::default(),
            links: Vec::new(),
            main_failed: false,
            others: Vec::new(),
            servers: HashMap::new(),
            failed: HashMap::new(),
            made: HashSet::new(),
            closed: HashSet::new(),
        }
    }

    /// Takes in the settings and connections there are now. An error is for
    /// the user: the main connection could not be set.
    pub fn update(&mut self, config: &Config, links: &[Link], now: Instant) -> Result<(), String> {
        self.rules = config.clone();
        self.links = links.to_vec();
        self.servers.clear();
        self.failed.clear();
        self.closed.clear();
        self.main_failed = false;
        let result = self.read_table().and_then(|()| self.set_main());
        if result.is_err() {
            let halves: Vec<Route> = self.made.iter().filter(|r| r.prefix == 1).copied().collect();
            self.remove(&halves);
            self.main_failed = true;
        }
        // After the main connection: the rest is seen from there.
        self.poll(now);
        result
    }

    fn set_main(&mut self) -> Result<(), String> {
        let wanted = self.main_routes()?;
        let stale: Vec<Route> = self.made.iter().filter(|r| r.prefix == 1 && !wanted.contains(r)).copied().collect();
        self.remove(&stale);
        let missing: Vec<Route> = wanted.iter().filter(|r| !self.made.contains(r)).copied().collect();
        match self.make(&missing).into_iter().find_map(|(_, r)| r.err()) {
            Some(e) => Err(format!("Windows did not accept it ({e})")),
            None => Ok(()),
        }
    }

    /// The connection chosen for everything, if it can be used now.
    fn chosen(&self) -> Option<&Link> {
        let id = self.rules.main_link.as_ref()?;
        self.links.iter().find(|l| l.id == *id && l.usable() && !self.main_failed)
    }

    fn is_main(&self, link: &Link) -> bool {
        self.chosen().map_or(link.is_default, |main| main.id == link.id)
    }

    fn gateway(&self, if_index: u32, v4: bool) -> Option<IpAddr> {
        let default = |r: &&Route| r.prefix == 0 && r.if_index == if_index && r.dest.is_ipv4() == v4;
        self.others.iter().find(default).map(|r| r.gateway)
    }

    /// The routes that make the chosen connection the main one.
    fn main_routes(&self) -> Result<Vec<Route>, String> {
        let Some(link) = self.chosen() else { return Ok(Vec::new()) };
        if self.others.iter().any(|r| r.prefix == 1) {
            return Err("another program, such as a VPN, decides which connection is used".into());
        }
        let mut out = Vec::new();
        for halves in [HALVES_V4, HALVES_V6] {
            if let Some(gateway) = self.gateway(link.if_index, halves[0].is_ipv4()) {
                out.extend(halves.map(|dest| Route { dest, prefix: 1, if_index: link.if_index, gateway }));
            }
        }
        if out.is_empty() { Err(format!("{} has no way to the internet", link.name)) } else { Ok(out) }
    }

    /// Where the rule sends `server`: `None` for the main connection.
    fn target(&self, rule: &Rule, server: IpAddr) -> Option<LinkId> {
        let usable = |id: &&LinkId| self.links.iter().any(|l| l.id == **id && l.usable());
        let id = match &rule.target {
            Target::Link(id) => Some(id).filter(usable)?,
            // Always the same one for a server.
            Target::Combined { links, .. } => {
                let links: Vec<&LinkId> = links.iter().filter(usable).collect();
                let last = match server {
                    IpAddr::V4(a) => a.octets()[3],
                    IpAddr::V6(a) => a.octets()[15],
                };
                *links.get(usize::from(last).checked_rem(links.len())?)?
            }
        };
        let link = self.links.iter().find(|l| l.id == *id)?;
        // A server inside the provider's network: a phone has no way there.
        if matches!(server, IpAddr::V4(a) if a.is_private()) && crate::usage::is_phone(link) {
            return None;
        }
        (!self.is_main(link)).then(|| id.clone())
    }

    /// Reads who is connected to what, and moves servers to match.
    pub fn poll(&mut self, now: Instant) {
        let idle = self.servers.is_empty() && self.made.iter().all(|r| r.prefix == 1);
        if idle && self.rules.rules.iter().all(|r| r.paused) {
            return;
        }
        let conns: Vec<Conn> = self.net.connections().into_iter().filter(|c| is_server(c.remote.ip())).collect();
        // For each server the connection all its programs want, if they agree.
        let mut wants: HashMap<IpAddr, Option<LinkId>> = HashMap::new();
        for c in &conns {
            let server = c.remote.ip();
            let program = self.net.program(c.pid);
            let rule = program.as_deref().and_then(|p| self.rules.rule_for(p));
            let want = rule.and_then(|r| self.target(r, server));
            wants.entry(server).and_modify(|w| if *w != want { *w = None }).or_insert(want);
        }
        let mut new = false;
        for (server, want) in wants {
            match want {
                Some(link) => {
                    new |= self.servers.get(&server).is_none_or(|s| s.link != link);
                    self.servers.insert(server, Server { link, used: now });
                }
                None => drop(self.servers.remove(&server)),
            }
        }
        self.servers.retain(|_, s| now.saturating_duration_since(s.used) < KEEP);
        while self.servers.len() > MAX_SERVERS {
            let Some(oldest) = self.servers.iter().min_by_key(|(_, s)| s.used).map(|(ip, _)| *ip) else { break };
            self.servers.remove(&oldest);
        }
        self.failed.retain(|_, t| now.saturating_duration_since(*t) < RETRY);
        if new && let Err(e) = self.read_table() {
            log_warn!("direct: {e}");
            return;
        }
        self.sync(now);
        self.close_misplaced(&conns);
    }

    /// Makes the routes for `servers`, and removes those for others.
    fn sync(&mut self, now: Instant) {
        let mut wanted = HashSet::new();
        for (server, s) in &self.servers {
            // The home network or a VPN has its own way there.
            let has_its_own = self.others.iter().any(|r| r.prefix > 1 && r.covers(*server));
            if has_its_own || self.failed.contains_key(server) {
                continue;
            }
            let Some(link) = self.links.iter().find(|l| l.id == s.link) else { continue };
            if let Some(gateway) = self.gateway(link.if_index, server.is_ipv4()) {
                wanted.insert(Route { dest: *server, prefix: whole(*server), if_index: link.if_index, gateway });
            }
        }
        let stale: Vec<Route> = self.made.iter().filter(|r| r.prefix > 1 && !wanted.contains(r)).copied().collect();
        self.remove(&stale);
        let missing: Vec<Route> = wanted.into_iter().filter(|r| !self.made.contains(r)).collect();
        for (route, result) in self.make(&missing) {
            if let Err(e) = result {
                log_warn!("direct: no route for a server: {e}");
                self.failed.insert(route.dest, now);
            }
        }
    }

    /// A connection that began on the wrong connection would stay there for
    /// hours, so it is closed, once, and its program opens a new one, on the
    /// right connection: a rule applies to a program that already runs too.
    /// Only for servers moved for a rule, which other programs do not use.
    fn close_misplaced(&mut self, conns: &[Conn]) {
        self.closed.retain(|c| conns.contains(c));
        for c in conns {
            let Some(route) = self.made.iter().find(|r| r.prefix > 1 && r.dest == c.remote.ip()) else { continue };
            let link = self.links.iter().find(|l| l.if_index == route.if_index);
            let misplaced = c.open && c.remote.is_ipv4() && link.is_some_and(|l| !l.has_addr(c.local.ip()));
            if !misplaced || self.closed.contains(c) {
                continue;
            }
            let program = self.net.program(c.pid);
            if let Some(rule) = program.as_deref().and_then(|p| self.rules.rule_for(p)) {
                self.closed.insert(*c);
                let done = self.net.close(c);
                log_info!("direct: closed a connection of {} that was on the wrong connection: {done}", rule.label());
            }
        }
    }

    /// Reads the table; routes of ours that Windows dropped are forgotten.
    fn read_table(&mut self) -> Result<(), String> {
        let all = self.net.routes().map_err(|e| format!("Windows' routing table could not be read ({e})"))?;
        self.made.retain(|r| all.contains(r));
        self.others = all.into_iter().filter(|r| !self.made.contains(r)).collect();
        Ok(())
    }

    /// Makes `routes`, once they are written down.
    fn make(&mut self, routes: &[Route]) -> Vec<(Route, Result<(), String>)> {
        if routes.is_empty() {
            return Vec::new();
        }
        let all: Vec<Route> = self.made.iter().chain(routes).copied().collect();
        if let Err(e) = write_file(&self.file, &all) {
            let why = format!("could not write {}: {e}", self.file.display());
            return routes.iter().map(|r| (*r, Err(why.clone()))).collect();
        }
        let mut out = Vec::new();
        for r in routes {
            let result = self.net.add(r);
            if result.is_ok() {
                self.made.insert(*r);
            }
            out.push((*r, result));
        }
        log_info!("direct: {} route(s) made, {} in all", out.iter().filter(|o| o.1.is_ok()).count(), self.made.len());
        out
    }

    fn remove(&mut self, routes: &[Route]) {
        if routes.is_empty() {
            return;
        }
        for r in routes {
            match self.net.remove(r) {
                Ok(()) => drop(self.made.remove(r)),
                Err(e) => log_error!("direct: a route could not be removed: {e}"),
            }
        }
        let all: Vec<Route> = self.made.iter().copied().collect();
        if let Err(e) = write_file(&self.file, &all) {
            log_warn!("direct: could not write {}: {e}", self.file.display());
        }
        log_info!("direct: {} route(s) removed, {} left", routes.len(), self.made.len());
    }
}

impl<N: Net> Drop for Direct<N> {
    /// Gives Windows its own routing back.
    fn drop(&mut self) {
        let all: Vec<Route> = self.made.iter().copied().collect();
        self.remove(&all);
    }
}

/// Whether a route to `ip` can make sense.
fn is_server(ip: IpAddr) -> bool {
    let local = match ip {
        IpAddr::V4(a) => a.is_link_local() || a.is_broadcast(),
        IpAddr::V6(a) => a.is_unicast_link_local(),
    };
    !(local || ip.is_loopback() || ip.is_unspecified() || ip.is_multicast())
}

fn write_file(file: &Path, routes: &[Route]) -> std::io::Result<()> {
    if routes.is_empty() {
        return match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, routes.iter().map(|r| r.to_line() + "\n").collect::<String>())
}

/// Removes the routes that a LanControl that did not end properly left behind.
pub fn remove_leftovers(net: &mut impl Net, file: &Path) {
    let Ok(text) = std::fs::read_to_string(file) else { return };
    let left: Vec<Route> = text.lines().filter_map(Route::from_line).collect();
    log_info!("direct: removing {} route(s) left by the last run", left.len());
    let mut stuck = Vec::new();
    for r in left {
        if let Err(e) = net.remove(&r) {
            log_error!("direct: a route could not be removed: {e}");
            stuck.push(r);
        }
    }
    if let Err(e) = write_file(file, &stuck) {
        log_warn!("direct: could not write {}: {e}", file.display());
    }
}

/// Whether the WinDivert driver is in memory, loaded by LanControl or another
/// program. Only asks Windows for the name of its device.
pub fn driver_loaded() -> bool {
    use windows::Win32::Storage::FileSystem::QueryDosDeviceW;
    let mut target = [0u16; 260];
    // SAFETY: a static string, and a buffer with its size.
    unsafe { QueryDosDeviceW(windows::core::w!("WinDivert"), Some(&mut target)) != 0 }
}

pub use sys::{Windows, udp_sockets};

/// All raw Windows calls live here.
mod sys {
    use super::{Conn, Net, Route};
    use crate::procs::ExeCache;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::path::PathBuf;
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_NOT_FOUND, NO_ERROR, WIN32_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::*;
    use windows::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, MIB_IPPROTO_NETMGMT, SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_INET,
    };

    /// The PC's own routing table and connections.
    #[derive(Default)]
    pub struct Windows {
        programs: ExeCache,
    }

    fn check(rc: WIN32_ERROR) -> Result<(), String> {
        if rc == NO_ERROR { Ok(()) } else { Err(windows::core::Error::from(rc).message()) }
    }

    fn ip_of(a: &SOCKADDR_INET) -> Option<IpAddr> {
        // SAFETY: the family says which member of the union is set.
        unsafe {
            match a.si_family {
                AF_INET => Some(Ipv4Addr::from(a.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()).into()),
                AF_INET6 => Some(Ipv6Addr::from(a.Ipv6.sin6_addr.u.Byte).into()),
                _ => None,
            }
        }
    }

    fn address(ip: IpAddr) -> SOCKADDR_INET {
        let mut out = SOCKADDR_INET::default();
        match ip {
            IpAddr::V4(a) => {
                let mut v4 = SOCKADDR_IN { sin_family: AF_INET, ..Default::default() };
                v4.sin_addr.S_un.S_addr = u32::from_ne_bytes(a.octets());
                out.Ipv4 = v4;
            }
            IpAddr::V6(a) => {
                let mut v6 = SOCKADDR_IN6 { sin6_family: AF_INET6, ..Default::default() };
                v6.sin6_addr.u.Byte = a.octets();
                out.Ipv6 = v6;
            }
        }
        out
    }

    fn row(route: &Route) -> MIB_IPFORWARD_ROW2 {
        let mut row = MIB_IPFORWARD_ROW2::default();
        // SAFETY: plain call that fills the row with Windows' defaults.
        unsafe { InitializeIpForwardEntry(&mut row) };
        row.InterfaceIndex = route.if_index;
        row.DestinationPrefix.Prefix = address(route.dest);
        row.DestinationPrefix.PrefixLength = route.prefix;
        row.NextHop = address(route.gateway);
        row.Metric = 0;
        row.Protocol = MIB_IPPROTO_NETMGMT;
        row
    }

    /// One TCP table, as 4-byte aligned words.
    fn tcp_table(family: u32) -> Vec<u32> {
        let mut size = 0u32;
        for _ in 0..5 {
            // The table can grow between two calls.
            let mut buf = vec![0u32; size as usize / 4 + 1024];
            size = (buf.len() * 4) as u32;
            // SAFETY: the buffer has the size that goes with it.
            let rc = unsafe {
                GetExtendedTcpTable(Some(buf.as_mut_ptr().cast()), &mut size, false, family, TCP_TABLE_OWNER_PID_ALL, 0)
            };
            if rc == NO_ERROR.0 {
                return buf;
            }
            if rc != ERROR_INSUFFICIENT_BUFFER.0 {
                break;
            }
        }
        Vec::new()
    }

    /// The same for UDP.
    fn udp_table(family: u32) -> Vec<u32> {
        let mut size = 0u32;
        for _ in 0..5 {
            let mut buf = vec![0u32; size as usize / 4 + 1024];
            size = (buf.len() * 4) as u32;
            // SAFETY: the buffer has the size that goes with it.
            let rc = unsafe {
                GetExtendedUdpTable(Some(buf.as_mut_ptr().cast()), &mut size, false, family, UDP_TABLE_OWNER_PID, 0)
            };
            if rc == NO_ERROR.0 {
                return buf;
            }
            if rc != ERROR_INSUFFICIENT_BUFFER.0 {
                break;
            }
        }
        Vec::new()
    }

    /// The open UDP sockets: their local address, which can be unspecified,
    /// and process.
    pub fn udp_sockets() -> Vec<(SocketAddr, u32)> {
        let (v4, v6) = (udp_table(AF_INET.0.into()), udp_table(AF_INET6.0.into()));
        table_rows::<3>(&v4).map(udp_v4).chain(table_rows::<7>(&v6).map(udp_v6)).collect()
    }

    /// From a `MIB_UDPROW_OWNER_PID`.
    pub(super) fn udp_v4(r: &[u32; 3]) -> (SocketAddr, u32) {
        (SocketAddr::new(Ipv4Addr::from(r[0].to_ne_bytes()).into(), port(r[1])), r[2])
    }

    /// From a `MIB_UDP6ROW_OWNER_PID`.
    pub(super) fn udp_v6(r: &[u32; 7]) -> (SocketAddr, u32) {
        let mut bytes = [0u8; 16];
        for (to, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&r[..4]) {
            *to = word.to_ne_bytes();
        }
        (SocketAddr::new(IpAddr::from(bytes), port(r[5])), r[6])
    }

    /// `N` words for each row, after the word with their number.
    fn table_rows<const N: usize>(table: &[u32]) -> impl Iterator<Item = &[u32; N]> {
        let count = table.first().map_or(0, |n| *n as usize);
        table.get(1..).unwrap_or_default().as_chunks::<N>().0.iter().take(count)
    }

    fn port(word: u32) -> u16 {
        u16::from_be(word as u16)
    }

    const SYN_SENT: u32 = MIB_TCP_STATE_SYN_SENT.0 as u32;
    const ESTABLISHED: u32 = MIB_TCP_STATE_ESTAB.0 as u32;

    /// From a `MIB_TCPROW_OWNER_PID`.
    pub(super) fn conn_v4(r: &[u32; 6]) -> Option<Conn> {
        let at = |ip: u32, p: u32| SocketAddr::new(Ipv4Addr::from(ip.to_ne_bytes()).into(), port(p));
        let open = [SYN_SENT, ESTABLISHED].contains(&r[0]);
        open.then(|| Conn { local: at(r[1], r[2]), remote: at(r[3], r[4]), pid: r[5], open: r[0] == ESTABLISHED })
    }

    /// From a `MIB_TCP6ROW_OWNER_PID`.
    pub(super) fn conn_v6(r: &[u32; 14]) -> Option<Conn> {
        let at = |ip: &[u32], p: u32| {
            let mut bytes = [0u8; 16];
            for (to, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(ip) {
                *to = word.to_ne_bytes();
            }
            SocketAddr::new(IpAddr::from(bytes).to_canonical(), port(p))
        };
        let open = [SYN_SENT, ESTABLISHED].contains(&r[12]);
        open.then(|| Conn { local: at(&r[..4], r[5]), remote: at(&r[6..10], r[11]), pid: r[13], open: r[12] == ESTABLISHED })
    }

    impl Net for Windows {
        fn routes(&self) -> Result<Vec<Route>, String> {
            let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
            // SAFETY: on success the table has NumEntries rows until it is
            // freed, once, below.
            unsafe {
                check(GetIpForwardTable2(AF_UNSPEC, &mut table))?;
                let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
                let out = rows.iter().filter_map(|r| {
                    Some(Route {
                        dest: ip_of(&r.DestinationPrefix.Prefix)?,
                        prefix: r.DestinationPrefix.PrefixLength,
                        if_index: r.InterfaceIndex,
                        gateway: ip_of(&r.NextHop)?,
                    })
                });
                let out = out.collect();
                FreeMibTable(table.cast());
                Ok(out)
            }
        }

        fn add(&mut self, route: &Route) -> Result<(), String> {
            // SAFETY: a complete row.
            check(unsafe { CreateIpForwardEntry2(&row(route)) })
        }

        fn remove(&mut self, route: &Route) -> Result<(), String> {
            // SAFETY: a complete row.
            let rc = unsafe { DeleteIpForwardEntry2(&row(route)) };
            // Also not found: the adapter is gone.
            if rc == ERROR_NOT_FOUND || rc.0 == 2 { Ok(()) } else { check(rc) }
        }

        fn connections(&self) -> Vec<Conn> {
            let (v4, v6) = (tcp_table(AF_INET.0.into()), tcp_table(AF_INET6.0.into()));
            table_rows::<6>(&v4).filter_map(conn_v4).chain(table_rows::<14>(&v6).filter_map(conn_v6)).collect()
        }

        fn program(&mut self, pid: u32) -> Option<PathBuf> {
            if pid == 0 || pid == 4 { None } else { self.programs.get(pid) }
        }

        fn close(&mut self, conn: &Conn) -> bool {
            let (SocketAddr::V4(local), SocketAddr::V4(remote)) = (conn.local, conn.remote) else { return false };
            let word = |ip: &Ipv4Addr| u32::from_ne_bytes(ip.octets());
            let mut row = MIB_TCPROW_LH {
                dwLocalAddr: word(local.ip()),
                dwLocalPort: local.port().to_be().into(),
                dwRemoteAddr: word(remote.ip()),
                dwRemotePort: remote.port().to_be().into(),
                ..Default::default()
            };
            row.Anonymous.dwState = MIB_TCP_STATE_DELETE_TCB.0 as u32;
            // SAFETY: a complete row.
            unsafe { SetTcpEntry(&row) == NO_ERROR.0 }
        }
    }
}

#[cfg(test)]
#[path = "direct_tests.rs"]
mod tests;
